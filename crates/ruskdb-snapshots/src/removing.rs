//! Deleting snapshots, and what attempts that came to nothing have left.
//!
//! When a file may be deleted is said in the [`catalogue`](crate::catalogue).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use ruskdb_common::{Error, Result};
use ruskdb_storage::ObjectInfo;

use crate::catalogue::{Catalogue, State};
use crate::record::{Found, Written, damaged};
use crate::repository::{AT_ONCE, Key, alive_key, at_once, file_key, kept_key, plan_key, record_key};
use crate::{Id, Kept, Record, Repository};

/// How often what is needed may change while it is being looked at.
const TRIES: usize = 10;

/// What was removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cleared {
    pub files: usize,
    pub bytes: u64,
}

/// By where they are: the attempt that has copied them, and their own id.
type Files = HashMap<(Id, Id), Unneeded>;

/// A file that may be deleted if nobody needs it.
struct Unneeded {
    size: u64,
    /// That it is of, if it is known.
    index: Option<Id>,
}

/// Each by its snapshot and its index.
type Lists = BTreeSet<(Id, Id)>;

/// An attempt that others have to end.
const SILENT: &str = "whoever was making this snapshot has given no sign any more";

impl Repository {
    /// Deletes snapshots, in whatever state they are. They are gone when
    /// this returns; their files may stay until snapshots that are being
    /// made have been completed.
    pub async fn delete(&self, ids: &[Id]) -> Result<()> {
        self.check_writable("delete snapshot from")?;
        self.verify_once().await?;
        self.purge_catalogue().await;
        self.bury().await?;
        let mut running = Vec::new();
        self.change(|catalogue| {
            running = catalogue.running().map(|(id, _)| id).filter(|id| ids.contains(id)).cloned().collect();
            ids.iter().try_for_each(|id| catalogue.remove(id))
        })
        .await?;
        // Whoever is making it stops, and clears up after itself. Files that
        // it writes later would stay.
        for id in &running {
            self.stop(id, "was deleted while it was being made");
        }
        let patience = self.terms().patience;
        let mut waited = Duration::ZERO;
        while !running.is_empty() && waited < 2 * patience.beat {
            let step = (patience.beat / 100).max(Duration::from_millis(5));
            tokio::time::sleep(step).await;
            waited += step;
            let catalogue = self.catalogue(Duration::ZERO).await?;
            running.retain(|id| catalogue.line(id).is_some());
        }
        self.sweep(ids).await
    }

    /// Gives up whatever has been silent for too long: attempts to make a
    /// snapshot, and to restore one.
    pub async fn bury(&self) -> Result<()> {
        let catalogue = self.catalogue(Duration::ZERO).await?;
        let started = catalogue.running().map(|(id, line)| (id, line.started_at_ms));
        let started = started.chain(catalogue.reading().map(|(id, reading)| (id, reading.started_at_ms)));
        let started: BTreeMap<Id, u64> = started.map(|(id, at)| (id.clone(), at)).collect();
        if started.is_empty() {
            return Ok(());
        }
        let (now, signs) = (self.storage().now().await?, self.signs().await?);
        let dead_after = self.terms().patience.dead_after.as_millis() as u64;
        let is_dead = |(id, at): &(&Id, &u64)| {
            let last = signs.get(*id).copied().unwrap_or(0).max(**at);
            now.saturating_sub(last) >= dead_after
        };
        let dead: Vec<Id> = started.iter().filter(is_dead).map(|(id, _)| id.clone()).collect();
        if dead.is_empty() {
            return Ok(());
        }
        self.change(|catalogue| {
            for id in &dead {
                catalogue.fail(id, SILENT, now);
                catalogue.read_no_more(id);
            }
            Ok(())
        })
        .await?;
        for id in &dead {
            self.clear_up_after(id).await?;
        }
        Ok(())
    }

    /// Removes what somebody has left who has just been given up. An attempt
    /// that has a record stays as it is until somebody deletes it: that is
    /// written last of all, so it may have been complete, and there may be
    /// others that refer to its files.
    async fn clear_up_after(&self, id: &Id) -> Result<()> {
        let catalogue = self.catalogue(Duration::ZERO).await?;
        match catalogue.line(id).map(|line| &line.state) {
            Some(State::Failed { .. }) if self.storage().get(&record_key(id)).await?.is_none() => {
                self.delete_files_of(id, false).await
            }
            // It was a restore, or somebody else has dealt with it since.
            None => self.storage().delete(&alive_key(id)).await,
            _ => Ok(()),
        }
    }

    /// Whether an attempt that is running has been silent for too long, for
    /// whoever may only look.
    pub async fn seems_dead(&self, id: &Id) -> Result<bool> {
        let catalogue = self.catalogue(Duration::ZERO).await?;
        let Some(line) = catalogue.line(id).filter(|line| line.state == State::Running) else {
            return Ok(false);
        };
        // The clock of the store cannot be asked without writing to it. That
        // of the node will do for something that is only shown.
        let last = self.signs().await?.get(id).copied().unwrap_or(0).max(line.started_at_ms);
        let silent = ruskdb_metastore::now_ms().saturating_sub(last);
        Ok(silent >= self.terms().patience.dead_after.as_millis() as u64)
    }

    /// Removes what an attempt has left, for whoever was making it and knows
    /// that it will not be completed any more. All the same it may have been
    /// for a while, if the answer to that got lost, and others may refer to its
    /// files.
    pub(crate) async fn clear_up(&self, id: &Id) -> Result<()> {
        let catalogue = self.catalogue(Duration::ZERO).await?;
        match catalogue.line(id).map(|line| &line.state) {
            Some(State::Running | State::Complete { .. } | State::Removed { was_complete: true, .. }) => {
                return Ok(());
            }
            None | Some(State::Failed { .. } | State::Removed { .. }) => {}
        }
        // Or it would be taken for whole.
        self.storage().delete(&record_key(id)).await?;
        self.delete_files_of(id, false).await
    }

    /// Goes on with all that has been removed and that nobody waits for.
    /// Returns what went wrong with those that somebody has just named; the
    /// others are tried again the next time.
    pub(crate) async fn sweep(&self, named: &[Id]) -> Result<()> {
        let due = self.catalogue(Duration::ZERO).await?.to_delete();
        let mut outcome = Ok(());
        for id in due {
            let cleared = async {
                let catalogue = self.catalogue(Duration::ZERO).await?;
                match catalogue.line(&id).map(|line| &line.state) {
                    Some(State::Removed { was_complete, .. }) => {
                        self.delete_files_of(&id, *was_complete).await?;
                    }
                    // Somebody else was faster.
                    _ => return Ok(()),
                }
                self.change(|catalogue| {
                    catalogue.forget(&id);
                    Ok(())
                })
                .await
            };
            match cleared.await {
                Err(error) if named.contains(&id) => outcome = outcome.and(Err(error)),
                Err(error) => {
                    let repository = &self.0.name;
                    tracing::warn!(repository, snapshot = %id, %error, "files of a deleted snapshot are left");
                }
                Ok(()) => {}
            }
        }
        outcome
    }

    /// Deletes the files of a snapshot that is no longer there, or never was,
    /// except for those that others need, and what says that it was there.
    async fn delete_files_of(&self, id: &Id, was_complete: bool) -> Result<()> {
        let own = self.files_of(id).await?;
        let (indexes, is_known) = match self.find_record(id).await? {
            Found::There(record) => (record.ids().cloned().collect::<BTreeSet<Id>>(), true),
            // It goes last, so all else has been done if it is not there.
            Found::Missing if was_complete => {
                return self.storage().delete_all(vec![plan_key(id), alive_key(id)]).await;
            }
            Found::Missing => match self.plan(id).await {
                Ok(Some(plan)) => (plan.into_ids().collect(), true),
                // It comes before all else that is written.
                Ok(None) if own.is_empty() => (BTreeSet::new(), true),
                Ok(None) | Err(_) => (self.indexes_with(id).await?, false),
            },
            // What it had shows in the lists that there are.
            Found::Damaged(why) => {
                tracing::warn!(repository = self.0.name, snapshot = %id, %why, "deleting a damaged snapshot");
                (self.indexes_with(id).await?, false)
            }
        };
        let own = own.into_iter().map(|(file, size)| ((id.clone(), file), Unneeded { size, index: None }));
        let mut files: Files = own.collect();
        let lists = indexes.iter().map(|index| async move { Ok((index, self.find_kept(index, id).await?)) });
        for (index, kept) in Self::for_each(lists).await? {
            match kept {
                Found::There(kept) => {
                    // Whatever somebody may have written into it.
                    let of_attempts = kept.files.into_iter().filter(|file| file.from.is_of_attempt());
                    files.extend(of_attempts.map(|file| {
                        let unneeded = Unneeded { size: file.size, index: Some(index.clone()) };
                        ((file.from, file.id), unneeded)
                    }));
                }
                Found::Missing => {}
                // Files that it shares with nobody but snapshots that were
                // deleted before are left to be cleaned up.
                Found::Damaged(why) => {
                    tracing::warn!(repository = self.0.name, snapshot = %id, %why, "files may be left");
                }
            }
        }
        if !files.is_empty() {
            self.leave_needed(&mut files, is_known.then_some(&indexes)).await?;
        }
        let unfinished = self.storage().unfinished(&format!("files/{id}")).await?;
        self.storage().remove_unfinished(unfinished).await?;
        self.storage().delete_all(files.keys().map(|(from, file)| file_key(from, file)).collect()).await?;
        self.storage().delete_all(indexes.iter().map(|index| kept_key(index, id)).collect()).await?;
        self.storage().delete_all(vec![plan_key(id), alive_key(id), record_key(id)]).await
    }

    /// All indexes that a snapshot has a list for, whatever its record says.
    async fn indexes_with(&self, id: &Id) -> Result<BTreeSet<Id>> {
        let listed = self.storage().list("indexes", None).await?;
        let index = |object: ObjectInfo| match Key::read(&object.path)? {
            Key::Kept { index, by } if by == *id => Some(index),
            _ => None,
        };
        Ok(listed.into_iter().filter_map(index).collect())
    }

    /// Takes out what somebody may need of the files, which are of these
    /// indexes if that is known. Returns what this goes by.
    async fn leave_needed(&self, files: &mut Files, indexes: Option<&BTreeSet<Id>>) -> Result<Needs> {
        for _ in 0..TRIES {
            let needs = self.needs().await?;
            let looked_at = match indexes {
                Some(indexes) => indexes.clone(),
                None => {
                    let there = self.storage().list_dirs("indexes").await?;
                    there.iter().filter_map(|index| Id::read(index)).filter(Id::is_of_index).collect()
                }
            };
            let mut doubts = Doubts::default();
            let listed = self.leave_listed(files, &looked_at, &needs, &mut doubts).await?;
            self.compare_with_records(&listed, indexes, &needs, &mut doubts).await?;
            if self.catalogue(Duration::ZERO).await?.still_needs(&needs.complete) {
                files.retain(|(from, _), _| !needs.unknown.contains(from));
                doubts.leave(files, &self.0.name);
                return Ok(needs);
            }
        }
        Err(self.problem(
            "repository_exception",
            503,
            "snapshots are being deleted all the time, so that nobody can tell what is needed: try again later",
        ))
    }

    /// Takes out what the lists of these indexes mention. Returns the lists
    /// that are there.
    async fn leave_listed(
        &self,
        files: &mut Files,
        indexes: &BTreeSet<Id>,
        needs: &Needs,
        doubts: &mut Doubts,
    ) -> Result<Lists> {
        let reading = indexes.iter().map(|index| async move {
            let with = self.attempts_with(index).await?;
            let lists = with
                .into_iter()
                .filter(|id| needs.has(id))
                .map(|id| async move { Ok((self.find_kept(index, &id).await?, id)) });
            let lists: Vec<(Found<Kept>, Id)> = Self::for_each(lists).await?;
            Ok::<_, Error>((index, lists))
        });
        // A few at a time, as there may be many and long ones.
        let mut reading = at_once(reading, 4);
        let mut listed = Lists::new();
        while let Some(read) = reading.next().await {
            let (index, lists) = read?;
            for (kept, id) in lists {
                match kept {
                    Found::There(kept) => {
                        for file in kept.files {
                            files.remove(&(file.from, file.id));
                        }
                    }
                    Found::Missing => continue,
                    Found::Damaged(why) => doubts.add(Some(index), &id, &why),
                }
                listed.insert((id, index.clone()));
            }
        }
        Ok(listed)
    }

    /// Finds out whether lists are missing. A snapshot that has one for each
    /// of a few indexes need not be asked.
    async fn compare_with_records(
        &self,
        listed: &Lists,
        indexes: Option<&BTreeSet<Id>>,
        needs: &Needs,
        doubts: &mut Doubts,
    ) -> Result<()> {
        let is_listed = |id: &Id, index: &Id| listed.contains(&(id.clone(), index.clone()));
        let has_all = |id: &Id| indexes.is_some_and(|all| all.iter().all(|index| is_listed(id, index)));
        let reading = needs.complete.iter().filter(|id| !has_all(id));
        let reading = reading.map(|id| async move { Ok::<_, Error>((id, self.find_record(id).await?)) });
        let mut reading = at_once(reading, AT_ONCE);
        while let Some(read) = reading.next().await {
            let (id, record) = read?;
            match record {
                Found::There(record) => {
                    let all = record.indexes.iter().chain(&record.synonyms).map(|index| &index.id);
                    let looked_at = all.filter(|index| indexes.is_none_or(|all| all.contains(index)));
                    for index in looked_at.filter(|index| !is_listed(id, index)) {
                        doubts.add(Some(index), id, &damaged(Kept::WHAT, "it is not there"));
                    }
                }
                Found::Missing => doubts.add(None, id, &damaged(Record::WHAT, "it is not there")),
                Found::Damaged(why) => doubts.add(None, id, &why),
            }
        }
        Ok(())
    }

    /// Which snapshots may need files now.
    async fn needs(&self) -> Result<Needs> {
        let records = self.storage().list("snapshots", None).await?;
        let catalogue = self.catalogue(Duration::ZERO).await?;
        let is_unknown =
            |id: &Id| matches!(catalogue.line(id).map(|line| &line.state), None | Some(State::Failed { .. }));
        let unknown = |object: ObjectInfo| match Key::read(&object.path)? {
            Key::Record(id) => is_unknown(&id).then_some(id),
            _ => None,
        };
        let unknown: BTreeSet<Id> = records.into_iter().filter_map(unknown).collect();
        if !unknown.is_empty() {
            tracing::warn!(
                repository = self.0.name,
                snapshots = ?unknown.iter().map(Id::as_str).collect::<Vec<_>>(),
                "there are snapshots that may be whole although the catalogue does not say so: they are left \
                 as they are"
            );
        }
        Ok(Needs { complete: catalogue.needed(), unknown, catalogue })
    }

    /// Removes whatever belongs to no snapshot. There is something only if a
    /// node stopped in the middle, or went on after others had given it up.
    ///
    /// Only what has a key like those that are written here is touched, and
    /// only once nobody has done so for long. Files stay as long as there is
    /// a snapshot of which it cannot be read what it needs, and so does a
    /// snapshot that has a record although the catalogue does not know it, or
    /// says that it failed.
    pub async fn clean_up(&self) -> Result<Cleared> {
        self.check_writable("clean up")?;
        self.verify_once().await?;
        self.purge_catalogue().await;
        // Whatever these find would have been found later.
        self.bury().await?;
        self.sweep(&[]).await?;
        let dead_after = self.terms().patience.dead_after.as_millis() as u64;
        let since = self.storage().now().await?.saturating_sub(dead_after);
        // Listed before the catalogue is read: whoever has written any of it
        // has a line there by then, unless they were given up.
        let (mut files, mut others, mut unfinished) = (Files::new(), Vec::new(), Vec::new());
        for folder in Key::FOLDERS {
            for object in self.storage().list(folder, None).await? {
                match Key::read(&object.path) {
                    _ if object.modified_at_ms > since => {}
                    Some(Key::File { from, file }) => {
                        files.insert((from, file), Unneeded { size: object.size, index: None });
                    }
                    Some(key) => others.push((key, object)),
                    // Not from here.
                    None => {}
                }
            }
            let found = self.storage().unfinished(folder).await?;
            unfinished.extend(found.into_iter().filter(|file| file.modified_at_ms <= since));
        }
        let is_of_snapshot = |(key, _): &(Key, ObjectInfo)| !matches!(key, Key::Tried(_));
        let has_some = !files.is_empty() || others.iter().any(is_of_snapshot);
        if has_some && !self.has_catalogue().await? {
            let why =
                "has files of snapshots, but nothing says which of them are complete: nothing was deleted";
            return Err(self.problem("repository_exception", 500, why));
        }
        let needs = self.leave_needed(&mut files, None).await?;
        files.retain(|(from, _), _| !needs.is_at_work(from));
        others.retain(|(key, _)| match key {
            Key::Record(by) | Key::Kept { by, .. } => !needs.is_at_work(by) && !needs.has(by),
            key => !needs.is_at_work(key.by()),
        });
        unfinished.retain(|file| Key::read(&file.name).is_some_and(|key| !needs.is_at_work(key.by())));
        let sizes = files.values().map(|file| file.size);
        let sizes = sizes.chain(others.iter().map(|(_, object)| object.size));
        let cleared = Cleared {
            files: files.len() + others.len() + unfinished.len(),
            bytes: sizes.chain(unfinished.iter().map(|file| file.size)).sum(),
        };
        let keys = files.keys().map(|(from, file)| file_key(from, file));
        let keys = keys.chain(others.into_iter().map(|(_, object)| object.path));
        self.storage().delete_all(keys.collect()).await?;
        self.storage().remove_unfinished(unfinished).await?;
        Ok(cleared)
    }
}

/// Those who may need files, by one version of the catalogue.
struct Needs {
    catalogue: Arc<Catalogue>,
    /// Whoever may restore them needs them, or an attempt that may refer to
    /// them.
    complete: BTreeSet<Id>,
    /// They have a record, which comes last of all, but no line, or one that
    /// says they failed. The catalogue may have been written over by one from
    /// before, or by that of a node that knew nothing of them: they can be
    /// whole.
    unknown: BTreeSet<Id>,
}

impl Needs {
    fn has(&self, id: &Id) -> bool {
        self.complete.contains(id) || self.unknown.contains(id)
    }

    fn is_at_work(&self, id: &Id) -> bool {
        self.catalogue.line(id).is_some_and(|line| line.state == State::Running)
            || self.catalogue.reading().any(|(reader, _)| reader == id)
    }
}

/// Snapshots of which nobody can read what they need, although they are there.
#[derive(Default)]
struct Doubts {
    /// Of these indexes.
    indexes: BTreeSet<Id>,
    /// Of any.
    of_any: bool,
}

impl Doubts {
    fn add(&mut self, index: Option<&Id>, snapshot: &Id, why: &Error) {
        tracing::warn!(%snapshot, %why, "what a snapshot needs cannot be read");
        match index {
            Some(index) => drop(self.indexes.insert(index.clone())),
            None => self.of_any = true,
        }
    }

    /// Takes out all that one of them could need.
    fn leave(&self, files: &mut Files, repository: &str) {
        let before = files.len();
        let is_unneeded = |index: &Id| !self.of_any && !self.indexes.contains(index);
        if self.of_any || !self.indexes.is_empty() {
            files.retain(|_, file| file.index.as_ref().is_some_and(is_unneeded));
        }
        if files.len() < before {
            let left = before - files.len();
            tracing::warn!(repository, left, "files are left as long as there are damaged snapshots");
        }
    }
}
