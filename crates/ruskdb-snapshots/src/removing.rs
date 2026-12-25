//! Deleting snapshots, and what attempts that came to nothing have left.
//!
//! When a file may be deleted is said in the [`catalogue`](crate::catalogue).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use ruskdb_common::Result;
use ruskdb_storage::ObjectInfo;

use crate::catalogue::{Catalogue, State};
use crate::record::{Plan, damaged};
use crate::repository::{alive_key, at_once, file_key, id_in, kept_key, plan_key, record_key};
use crate::{Id, Repository};

/// How often what is needed may change while it is being looked at.
const TRIES: usize = 10;

/// What was removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cleared {
    pub files: usize,
    pub bytes: u64,
}

/// By where they are: the attempt that has copied them, and their own id.
type Files = HashMap<(Id, Id), u64>;

/// An attempt that others have to end.
const SILENT: &str = "whoever was making this snapshot has given no sign any more";

impl Repository {
    /// Deletes snapshots, in whatever state they are. They are gone when
    /// this returns; their files may stay until snapshots that are being
    /// made have been completed.
    pub async fn delete(&self, ids: &[Id]) -> Result<()> {
        self.check_writable("delete snapshot from")?;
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
        self.sweep().await
    }

    /// Gives up whatever has been silent for too long: attempts to make a
    /// snapshot, and to restore one.
    pub(crate) async fn bury(&self) -> Result<()> {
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
            self.clear_up(id).await?;
        }
        Ok(())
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

    /// Removes what an attempt has left that can never be completed. Others
    /// refer only to files of snapshots that were.
    pub(crate) async fn clear_up(&self, id: &Id) -> Result<()> {
        let catalogue = self.catalogue(Duration::ZERO).await?;
        match catalogue.line(id).map(|line| &line.state) {
            Some(State::Running | State::Complete { .. } | State::Removed { was_complete: true, .. }) => {
                return Ok(());
            }
            None | Some(State::Failed { .. } | State::Removed { .. }) => {}
        }
        let mut keys: Vec<String> = match self.plan(id).await {
            Ok(plan) => plan.into_iter().flat_map(Plan::into_ids).map(|index| kept_key(&index, id)).collect(),
            Err(_) => Vec::new(),
        };
        let files = self.storage().list(&format!("files/{id}"), None).await?;
        keys.extend(files.into_iter().map(|file| file.path));
        self.storage().delete_all(keys).await?;
        self.storage().delete_all(vec![record_key(id), plan_key(id), alive_key(id)]).await
    }

    /// Goes on with all that has been removed and that nobody waits for.
    pub(crate) async fn sweep(&self) -> Result<()> {
        let due = self.catalogue(Duration::ZERO).await?.to_delete();
        let mut outcome = Ok(());
        for id in due {
            let cleared = async {
                let catalogue = self.catalogue(Duration::ZERO).await?;
                match catalogue.line(&id).map(|line| &line.state) {
                    Some(State::Removed { was_complete: true, .. }) => self.delete_files_of(&id).await?,
                    Some(State::Removed { .. }) => self.clear_up(&id).await?,
                    // Somebody else was faster.
                    _ => return Ok(()),
                }
                self.change(|catalogue| {
                    catalogue.forget(&id);
                    Ok(())
                })
                .await
            };
            // One that is damaged does not keep the others.
            outcome = outcome.and(cleared.await);
        }
        outcome
    }

    /// Deletes the files of a snapshot that was removed, except for those
    /// that others need, and what says that it was there.
    async fn delete_files_of(&self, id: &Id) -> Result<()> {
        // It goes last, so all else has been done if it is not there.
        let Some(record) = self.find_record(id).await? else {
            return self.storage().delete_all(vec![plan_key(id), alive_key(id)]).await;
        };
        let indexes: BTreeSet<Id> = record.ids().cloned().collect();
        let mut files = self.copied_by(Some(id)).await?;
        let own = indexes.iter().map(|index| self.find_kept(index, id));
        for kept in Self::for_each(own).await?.into_iter().flatten() {
            files.extend(kept.files.into_iter().map(|file| ((file.from, file.id), file.size)));
        }
        self.leave_needed(&mut files, Some(&indexes)).await?;
        self.storage().delete_all(files.keys().map(|(from, file)| file_key(from, file)).collect()).await?;
        self.storage().delete_all(indexes.iter().map(|index| kept_key(index, id)).collect()).await?;
        self.storage().delete_all(vec![plan_key(id), alive_key(id), record_key(id)]).await
    }

    /// Files that were copied, by one attempt or by all.
    async fn copied_by(&self, id: Option<&Id>) -> Result<Files> {
        let folder = id.map_or("files".to_string(), |id| format!("files/{id}"));
        let found = self.storage().list(&folder, None).await?;
        let read = |object: ObjectInfo| {
            let mut parts = object.path.split('/');
            let (Some("files"), Some(from), Some(file), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return None;
            };
            Some(((Id::read(from)?, Id::read(file)?), object.size))
        };
        Ok(found.into_iter().filter_map(read).collect())
    }

    /// Takes out what somebody may need of the files of these indexes, or of
    /// all. Returns the catalogue that this goes by.
    async fn leave_needed(
        &self,
        files: &mut Files,
        indexes: Option<&BTreeSet<Id>>,
    ) -> Result<Arc<Catalogue>> {
        for _ in 0..TRIES {
            let catalogue = self.catalogue(Duration::ZERO).await?;
            let needed = catalogue.needed();
            let indexes = match indexes {
                Some(indexes) => indexes.clone(),
                None => self.all_indexes(&needed).await?,
            };
            let reading = indexes.into_iter().map(|index| {
                let needed = &needed;
                async move {
                    let with = self.attempts_with(&index).await?;
                    let lists =
                        with.iter().filter(|id| needed.contains(id)).map(|id| self.find_kept(&index, id));
                    Self::for_each(lists).await
                }
            });
            // A few at a time, as there may be many and long ones.
            let mut reading = at_once(reading, 4);
            while let Some(lists) = reading.next().await {
                for file in lists?.into_iter().flatten().flat_map(|kept| kept.files) {
                    files.remove(&(file.from, file.id));
                }
            }
            drop(reading);
            if self.catalogue(Duration::ZERO).await?.still_needs(&needed) {
                return Ok(catalogue);
            }
        }
        Err(self.problem(
            "repository_exception",
            503,
            "snapshots are being deleted all the time, so that nobody can tell what is needed: try again later",
        ))
    }

    /// The indexes that these snapshots have.
    async fn all_indexes(&self, needed: &BTreeSet<Id>) -> Result<BTreeSet<Id>> {
        let records = Self::for_each(needed.iter().map(|id| self.find_record(id))).await?;
        if records.iter().any(Option::is_none) && self.catalogue(Duration::ZERO).await?.still_needs(needed) {
            return Err(damaged("the record of a snapshot", "it is not there, so nothing can be cleaned up"));
        }
        Ok(records.iter().flatten().flat_map(|record| record.ids()).cloned().collect())
    }

    /// Removes whatever belongs to no snapshot. There is something only if a
    /// node stopped in the middle, or went on after others had given it up.
    pub async fn clean_up(&self) -> Result<Cleared> {
        self.check_writable("clean up")?;
        self.purge_catalogue().await;
        // Whatever these find would have been found later.
        self.bury().await?;
        self.sweep().await?;
        // Listed before the catalogue is read: whoever has written any of it
        // has a line there by then, unless they were given up.
        let mut files = self.copied_by(None).await?;
        let mut others = Vec::new();
        for folder in ["snapshots", "indexes", "plans", "alive"] {
            others.extend(self.storage().list(folder, None).await?);
        }
        // From trying the store. Somebody may be doing that right now.
        let mut tried = self.storage().list("verify", None).await?;
        if !tried.is_empty() {
            let since = self
                .storage()
                .now()
                .await?
                .saturating_sub(self.terms().patience.dead_after.as_millis() as u64);
            tried.retain(|object| object.modified_at_ms <= since);
        }
        let catalogue = self.leave_needed(&mut files, None).await?;
        let is_at_work = |id: &Id| {
            catalogue.line(id).is_some_and(|line| line.state == State::Running)
                || catalogue.reading().any(|(reader, _)| reader == id)
        };
        files.retain(|(from, _), _| !is_at_work(from));
        let needed = catalogue.needed();
        let is_passing = |path: &str| path.starts_with("plans/") || path.starts_with("alive/");
        others.retain(|object| match id_in(&object.path) {
            Some(id) => !is_at_work(&id) && (is_passing(&object.path) || !needed.contains(&id)),
            // Not from here.
            None => false,
        });
        others.extend(tried);
        let cleared = Cleared {
            files: files.len() + others.len(),
            bytes: files.values().sum::<u64>() + others.iter().map(|object| object.size).sum::<u64>(),
        };
        let keys = files.keys().map(|(from, file)| file_key(from, file));
        self.storage().delete_all(keys.chain(others.into_iter().map(|object| object.path)).collect()).await?;
        Ok(cleared)
    }
}
