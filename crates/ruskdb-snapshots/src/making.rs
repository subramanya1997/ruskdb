//! Making a snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result, SynonymVersion};
use ruskdb_metastore::{
    Manifest, Metastore, Pin, SplitMeta, Streams, deletes_key, end_of_pin, holder_for_snapshot, now_ms,
    split_key, synonyms,
};
use ruskdb_split::{DeletedDocs, Versions};
use ruskdb_storage::{Contents, Storage};
use tokio::sync::{Notify, OnceCell, RwLock, watch};
use tokio::time::Instant;

use crate::catalogue::{Catalogue, Settled, State};
use crate::record::{File, Found, Kept, Plan, id_of, write};
use crate::repository::{AT_ONCE, Inner, alive_key, at_once, file_key, kept_key, plan_key, record_key};
use crate::{Failure, Id, IndexRecord, Progress, Record, Repository, Surroundings};

/// Indexes that are looked at at once. Their files share the transfers that a
/// repository may have.
const INDEXES_AT_ONCE: usize = 8;

/// A manifest must be pinned well before what it refers to may be removed.
const PINNED_WITHIN: Duration = Duration::from_secs(60);

/// How often the sets of synonyms may change while they are being copied.
/// What is replaced is not kept for anybody, but it stays for some minutes.
const TRIES: usize = 5;

/// What is to be in a snapshot.
pub struct Order {
    pub indexes: Vec<String>,
    /// Goes on without indexes that cannot be copied.
    pub partial: bool,
    /// With the sets of synonyms of the cluster.
    pub synonyms: bool,
    pub around: Surroundings,
}

/// Files by their ids.
type Sizes = HashMap<Id, u64>;

/// Somebody is making this snapshot.
pub struct Attempt {
    repository: Repository,
    pub id: Id,
    pub name: String,
    pub started_at_ms: u64,
    /// Snapshots whose files it may refer to, newest first.
    bases: Vec<Id>,
    /// The files that earlier attempts have copied and that are there, with
    /// their sizes. Each is looked at once.
    there: Mutex<HashMap<Id, Arc<OnceCell<Sizes>>>>,
    stop: watch::Receiver<Option<String>>,
}

/// What is to be copied: the file, where it is, and what it is.
struct Source<'a> {
    id: Id,
    from: String,
    what: What<'a>,
}

#[derive(Clone, Copy)]
enum What<'a> {
    Split(&'a SplitMeta),
    List(List),
}

/// What is small and has no checksum written down, so that it shows only when
/// it is read whether it is whole.
#[derive(Clone, Copy)]
enum List {
    /// So many documents that were deleted.
    Deletes(u64),
    Versions,
    /// So many rules of synonyms.
    Rules(u64),
}

impl<'a> Source<'a> {
    fn new(id: &str, from: String, what: What<'a>) -> Result<Self> {
        let id = Id::read(id).ok_or_else(|| Error::internal(format!("[{id}] is not an id")))?;
        Ok(Self { id, from, what })
    }

    fn split(&self) -> Option<&'a SplitMeta> {
        match self.what {
            What::Split(split) => Some(split),
            What::List(_) => None,
        }
    }
}

impl List {
    fn check(self, from: &str, bytes: &[u8]) -> Result<()> {
        let checked = match self {
            Self::Deletes(count) => DeletedDocs::read(bytes, count).map(|_| ()),
            Self::Versions => Versions::from_bytes(bytes).map(|_| ()),
            Self::Rules(count) => synonyms::read_rules(from, bytes).and_then(|rules| {
                let found = rules.len() as u64;
                match found == count {
                    true => Ok(()),
                    false => Err(Error::internal(format!("{found} rules in place of {count}"))),
                }
            }),
        };
        checked.map_err(|why| Error::Storage(format!("[{from}] is damaged: {why}")))
    }
}

/// A version of an index, and until when it is held.
type Hold = (u64, u64);

/// Versions of indexes that nothing may be removed from.
struct Held {
    metastore: Metastore,
    holder: String,
    lasting: Duration,
    /// By index, all pins that there may be, and whether they are known to be
    /// there.
    pins: Arc<Mutex<BTreeMap<String, BTreeMap<Hold, bool>>>>,
    /// Shared by all who are writing one.
    writing: Arc<RwLock<()>>,
}

impl Held {
    fn new(metastore: &Metastore, holder: String, lasting: Duration) -> Self {
        let (pins, writing) = Default::default();
        Self { metastore: metastore.clone(), holder, lasting, pins, writing }
    }

    fn end(&self) -> u64 {
        end_of_pin(now_ms(), now_ms() + self.lasting.as_millis() as u64)
    }

    async fn hold(&self, index: &str, version: u64) -> Result<()> {
        let pin = (version, self.end());
        self.pins.lock().entry(index.to_string()).or_default().insert(pin, false);
        self.write(index, pin).await
    }

    /// Writes a pin that is among those there may be. This is seen through
    /// even if nobody waits for it any more: a request that is on its way
    /// cannot be taken back, and the pin would stay.
    async fn write(&self, index: &str, pin: Hold) -> Result<()> {
        let turn = self.writing.clone().read_owned().await;
        let (metastore, holder, pins) = (self.metastore.clone(), self.holder.clone(), self.pins.clone());
        let index = index.to_string();
        let writing = tokio::spawn(async move {
            let _turn = turn;
            let (version, until) = pin;
            let written = Pin { version, until, holder: &holder };
            metastore.pin(&index, &written).await?;
            // It may have been let go of while this was on its way.
            let is_held = match pins.lock().get_mut(&index).and_then(|held| held.get_mut(&pin)) {
                Some(is_there) => {
                    *is_there = true;
                    true
                }
                None => false,
            };
            if is_held { Ok(()) } else { metastore.unpin(&index, &written).await }
        });
        writing.await.map_err(Error::internal)?
    }

    async fn let_go(&self, index: &str, (version, until): Hold) -> Result<()> {
        self.metastore.unpin(index, &Pin { version, until, holder: &self.holder }).await
    }

    /// Has one last on that is still held.
    async fn hold_on(&self, index: &str) -> Result<()> {
        let (before, after) = {
            let mut pins = self.pins.lock();
            let Some(held) = pins.get_mut(index) else { return Ok(()) };
            let Some((version, _)) = held.keys().last().copied() else { return Ok(()) };
            let after = (version, self.end());
            let before: Vec<Hold> = held.keys().filter(|pin| **pin != after).copied().collect();
            held.entry(after).or_insert(false);
            (before, after)
        };
        self.write(index, after).await?;
        for pin in before {
            self.let_go(index, pin).await?;
            if let Some(held) = self.pins.lock().get_mut(index) {
                held.remove(&pin);
            }
        }
        Ok(())
    }

    /// Has them last on. What could not be written is tried again the next
    /// time.
    async fn renew(&self) -> Result<()> {
        let soon = now_ms() + (self.lasting / 2).as_millis() as u64;
        let is_ending = |held: &BTreeMap<Hold, bool>| {
            let last = held.iter().rfind(|(_, is_there)| **is_there);
            last.is_some_and(|((_, until), _)| *until < soon)
        };
        let ending = |(index, held): (&String, &_)| is_ending(held).then(|| index.clone());
        let ending: Vec<String> = self.pins.lock().iter().filter_map(ending).collect();
        let renewing = ending.iter().map(|index| self.hold_on(index));
        Repository::for_each(renewing).await.map(|_: Vec<()>| ())
    }

    /// A pin that stays because of an error ends by itself.
    async fn release(&self, index: &str) {
        let held = self.pins.lock().remove(index);
        for pin in held.into_iter().flat_map(BTreeMap::into_keys) {
            if let Err(error) = self.let_go(index, pin).await {
                tracing::debug!(index, %error, "a pin was not removed and will end by itself");
            }
        }
    }

    /// Lets go of all, once those that are on their way have arrived.
    async fn release_all(&self) {
        let _nobody_writes = self.writing.write().await;
        let all: Vec<String> = self.pins.lock().keys().cloned().collect();
        futures::stream::iter(all)
            .for_each_concurrent(INDEXES_AT_ONCE, |index| async move { self.release(&index).await })
            .await;
    }
}

impl Repository {
    /// Begins a snapshot of this name, which nobody else can take then. It
    /// has to be [made](Attempt::make) right away: an attempt that gives no
    /// sign is given up by others.
    pub async fn begin(&self, name: &str) -> Result<Attempt> {
        self.check_writable("create snapshot in")?;
        self.verify_once().await?;
        self.purge_catalogue().await;
        self.bury().await?;
        let id = Id::new();
        let started_at_ms = self.storage().now().await?;
        let most = self.terms().most;
        let called = |error| match error {
            Error::Problem(mut why) => {
                why.reason = format!("[{}:{name}] {}", self.0.name, why.reason);
                Error::Problem(why)
            }
            error => error,
        };
        let begin =
            |catalogue: &mut Catalogue| catalogue.begin(&id, name, started_at_ms, most).map_err(called);
        let begun = self.change(begin).await;
        if begun.as_ref().is_err_and(|error| !matches!(error, Error::Problem(_))) {
            // The answer may have got lost, and the name would be taken for
            // a while.
            let withdraw = |catalogue: &mut Catalogue| {
                catalogue.remove(&id)?;
                catalogue.forget(&id);
                Ok(())
            };
            let _ = self.change(withdraw).await;
        }
        let bases = begun?;
        let (ending, stop) = watch::channel(None);
        self.0.making.lock().insert(id.clone(), ending);
        Ok(Attempt {
            repository: self.clone(),
            id,
            name: name.to_string(),
            started_at_ms,
            bases,
            there: Mutex::default(),
            stop,
        })
    }

    /// Has an attempt end early, if this node is making it.
    pub fn stop(&self, id: &Id, why: &str) -> bool {
        let making = self.0.making.lock();
        making.get(id).is_some_and(|ending| ending.send(Some(why.to_string())).is_ok())
    }
}

/// Takes out what belongs to indexes that have been deleted since a snapshot
/// was ordered. A stream that has been deleted as well is left out with all its
/// indexes, which are added to those that are gone: some may be there only until
/// it is their turn.
fn leave_out(gone: &mut BTreeSet<String>, around: &mut Surroundings, now: &Streams) {
    around.streams.retain(|name, stream| {
        if !stream.all().any(|backing| gone.contains(&backing.index)) {
            return true;
        }
        let all: Vec<String> = stream.all().map(|backing| backing.index.clone()).collect();
        for row in [&mut stream.indexes, &mut stream.failures.indexes] {
            row.retain(|backing| !gone.contains(&backing.index));
        }
        let is_there = now.get(name).is_some_and(|now| now.id == stream.id);
        if is_there && !stream.indexes.is_empty() {
            return true;
        }
        gone.extend(all);
        around.aliases.remove(name);
        false
    });
    around.aliases.retain(|owner, _| !gone.contains(owner));
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.repository.0.making.lock().remove(&self.id);
    }
}

impl Attempt {
    fn storage(&self) -> &Storage {
        &self.repository.0.storage
    }

    /// Copies what is ordered from the storage of a cluster. The snapshot is
    /// there, with all that the record says, or it is not there at all.
    pub async fn make(
        self,
        cluster: &Storage,
        metastore: &Metastore,
        order: Order,
        progress: &Mutex<Progress>,
    ) -> Result<Arc<Record>> {
        let patience = self.repository.terms().patience;
        let lasting = patience.dead_after + patience.dead_after / 2;
        let held = Held::new(metastore, holder_for_snapshot(self.id.as_str()), lasting);
        let mut stop = self.stop.clone();
        let copied = Notify::new();
        let copying = async {
            let made = self.copy_all(cluster, &held, order, progress).await;
            copied.notify_one();
            Ok(made)
        };
        // A sign of life that is on its way has to arrive before its file is
        // removed, so that is waited for.
        let making = async { tokio::try_join!(copying, self.stay_alive(&held, progress, &copied)) };
        let made = tokio::select! {
            made = making => made.and_then(|(made, ())| made),
            why = async { stop.wait_for(Option::is_some).await.map(|why| why.clone()) } => {
                let why = why.ok().flatten().unwrap_or_default();
                Err(self.problem(&why))
            }
        };
        held.release_all().await;
        self.settle(made).await
    }

    fn problem(&self, why: &str) -> Error {
        let reason = format!("[{}:{}/{}] {why}", self.repository.0.name, self.name, self.id);
        Problem::new(500, "snapshot_exception", reason).into()
    }

    /// Says how it has ended, and leaves nothing behind that is not needed.
    ///
    /// The record is written here, where nobody can stop it any more: a request
    /// that is on its way cannot be taken back, and a record that comes after
    /// all else has been cleared up would stay for good.
    async fn settle(&self, made: Result<Record>) -> Result<Arc<Record>> {
        let repository = self.repository.clone();
        let id = &self.id;
        let recorded = async {
            let record = made?;
            self.storage().put(&record_key(id), write(&record)?).await?;
            Ok(record)
        };
        let outcome = match recorded.await {
            Ok(record) => {
                let (partial, now) = (record.is_partial(), record.ended_at_ms);
                match repository.change(|c| Ok(c.completed(id, partial, now))).await {
                    Ok(Settled::Now | Settled::Complete) => Ok(record),
                    Ok(Settled::Gone) => {
                        Err((self.problem("was deleted, or given up by another node"), None))
                    }
                    // It may be complete all the same.
                    Err(error) => Err((error, Some(record))),
                }
            }
            Err(error) => Err((error, None)),
        };
        let (error, record) = match outcome {
            Ok(record) => return Ok(self.finish(record).await),
            Err(failed) => failed,
        };
        tracing::warn!(repository = repository.0.name, snapshot = self.name, %error, "no snapshot was made");
        let (reason, now) = (error.to_string(), self.storage().now().await);
        let now = now.unwrap_or_else(|_| now_ms());
        match (repository.change(|c| Ok(c.fail(id, &reason, now))).await, record) {
            (Ok(Settled::Complete), Some(record)) => return Ok(self.finish(record).await),
            // Nobody can complete it now.
            (Ok(_), _) => repository.clear_up(id).await,
            // Others find out, and do that.
            (Err(_), _) => return Err(error),
        }
        .unwrap_or_else(|error| {
            tracing::warn!(repository = repository.0.name, %error, "files of a snapshot that failed are left");
        });
        // Somebody may wait for this one to end.
        let _ = repository.sweep(&[]).await;
        Err(error)
    }

    async fn finish(&self, record: Record) -> Arc<Record> {
        let repository = &self.repository;
        let passing = vec![plan_key(&self.id), alive_key(&self.id)];
        let cleared = async {
            self.storage().delete_all(passing).await?;
            repository.sweep(&[]).await
        };
        if let Err(error) = cleared.await {
            tracing::warn!(repository = repository.0.name, %error, "what is no longer needed was not all removed");
        }
        Arc::new(record)
    }

    /// Shows others that it goes on, until all has been copied. Returns why
    /// it may not go on.
    async fn stay_alive(&self, held: &Held, progress: &Mutex<Progress>, copied: &Notify) -> Result<()> {
        let patience = self.repository.terms().patience;
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                () = copied.notified() => return Ok(()),
                () = tokio::time::sleep(patience.beat) => {}
            }
            let said = *progress.lock();
            match self.beat(held, said).await {
                Ok(true) => heard = Instant::now(),
                Ok(false) => return Err(self.problem("was deleted, or given up by another node")),
                // Others will take it for dead soon.
                Err(error) if heard.elapsed() > patience.dead_after / 2 => return Err(error),
                Err(error) => {
                    tracing::warn!(snapshot = self.name, %error, "a snapshot cannot say that it goes on")
                }
            }
        }
    }

    /// Gives a sign. `false` if others have given it up, or deleted it.
    async fn beat(&self, held: &Held, progress: Progress) -> Result<bool> {
        let said = Bytes::from(serde_json::to_vec(&progress).map_err(Error::internal)?);
        self.storage().put(&alive_key(&self.id), said).await?;
        held.renew().await?;
        let catalogue = self.repository.catalogue(Duration::ZERO).await?;
        Ok(catalogue.line(&self.id).is_some_and(|line| line.state == State::Running))
    }

    async fn copy_all(
        &self,
        cluster: &Storage,
        held: &Held,
        order: Order,
        progress: &Mutex<Progress>,
    ) -> Result<Record> {
        let mut record = Record::new(&self.name, self.started_at_ms, order.around);
        let read = order.indexes.iter().map(|index| self.read_index(held, index));
        // All of them at first, for them to be from about the same moment.
        let read = at_once(read, AT_ONCE);
        let (mut found, mut gone) = (Vec::new(), BTreeSet::new());
        for (index, read) in read.collect::<Vec<_>>().await {
            match read {
                Ok(Some(manifest)) => found.push((id_of(&manifest), manifest)),
                Ok(None) => drop(gone.insert(index)),
                Err(error) => self.without(&mut record, &index, None, error, order.partial)?,
            }
        }
        // They are pinned now, and whoever deletes one from now on sees that.
        // Those that somebody was deleting at that moment are gone.
        let looks = found.iter().map(|(_, manifest)| async move {
            let name = &manifest.config.name;
            let is_there = match held.metastore.manifest(name, Duration::ZERO).await {
                Ok(newest) => Ok(newest.uuid == manifest.uuid),
                Err(Error::NotFound(_)) => Ok(false),
                Err(error) => Err(error),
            };
            (name.clone(), is_there)
        });
        for (index, is_there) in at_once(looks, AT_ONCE).collect::<Vec<_>>().await {
            match is_there {
                Ok(true) => {}
                Ok(false) => drop(gone.insert(index)),
                Err(error) => {
                    self.without(&mut record, &index, None, error, order.partial)?;
                    found.retain(|(_, manifest)| manifest.config.name != index);
                    held.release(&index).await;
                }
            }
        }
        // Of one that is being deleted for its age nobody looks at the pins
        // any more.
        let expired = held.metastore.expired(Duration::ZERO).await?;
        let is_going = |it: &Manifest| expired.of(&it.config.name, &it.uuid).is_some_and(|it| it.sealed);
        let going = found.iter().filter(|(_, manifest)| is_going(manifest));
        gone.extend(going.map(|(_, manifest)| manifest.config.name.clone()));
        if !gone.is_empty() {
            leave_out(&mut gone, &mut record.around, &*held.metastore.streams(Duration::ZERO).await?);
            for (_, manifest) in found.extract_if(.., |(_, manifest)| gone.contains(&manifest.config.name)) {
                held.release(&manifest.config.name).await;
            }
        }
        found.sort_by(|(_, a), (_, b)| a.config.name.cmp(&b.config.name));
        let plan = found.iter().map(|(id, manifest)| (manifest.config.name.clone(), id.clone())).collect();
        self.storage().put(&plan_key(&self.id), write(&Plan::new(plan, order.synonyms))?).await?;
        progress.lock().indexes = found.len();
        let said = *progress.lock();
        self.beat(held, said).await?;

        if order.synonyms {
            let (what, id) = ("synonyms", Id::of_synonyms());
            match self.copy_synonyms(cluster, &held.metastore, progress).await {
                Ok(copied) => record.synonyms = copied,
                Err(error) if order.partial => self.without(&mut record, what, Some(&id), error, true)?,
                Err(error) => return Err(error),
            }
        }
        let copying = found.iter().map(|(id, manifest)| async move {
            let index = &manifest.config.name;
            let copied = self.copy_index(cluster, id, manifest, progress).await;
            held.release(index).await;
            progress.lock().indexes_done += 1;
            (index, id, copied)
        });
        let mut copying = at_once(copying, INDEXES_AT_ONCE);
        while let Some((index, id, copied)) = copying.next().await {
            match copied {
                Ok(index) => record.indexes.push(index),
                Err(error) => self.without(&mut record, index, Some(id), error, order.partial)?,
            }
        }
        record.indexes.sort_by(|a, b| a.name.cmp(&b.name));
        record.failures.sort_by(|a, b| a.index.cmp(&b.index));
        record.ended_at_ms = self.storage().now().await?.max(record.started_at_ms);
        Ok(record)
    }

    fn without(
        &self,
        record: &mut Record,
        index: &str,
        id: Option<&Id>,
        error: Error,
        partial: bool,
    ) -> Result<()> {
        if !partial {
            return Err(self.problem(&format!("index [{index}] cannot be copied: {error}")));
        }
        let failure = Failure { index: index.to_string(), id: id.cloned(), reason: error.to_string() };
        record.failures.push(failure);
        Ok(())
    }

    /// An index as it is now, which it is kept at. `None` if it has been
    /// deleted since the snapshot was ordered.
    async fn read_index(&self, held: &Held, index: &str) -> (String, Result<Option<Arc<Manifest>>>) {
        let read = async {
            let began = Instant::now();
            let manifest = match held.metastore.manifest(index, Duration::ZERO).await {
                Ok(manifest) => manifest,
                Err(Error::NotFound(_)) => return Ok(None),
                Err(error) => return Err(error),
            };
            held.hold(index, manifest.version).await?;
            if began.elapsed() > PINNED_WITHIN {
                return Err(Error::Unavailable("the storage answers too slowly".into()));
            }
            Ok(Some(manifest))
        };
        (index.to_string(), read.await)
    }

    /// The files of an index in the newest snapshot that has some, and that
    /// says which.
    async fn earlier_files(&self, index: &Id) -> Result<HashMap<Id, File>> {
        if self.bases.is_empty() {
            return Ok(HashMap::new());
        }
        let with = self.repository.attempts_with(index).await?;
        for base in self.bases.iter().filter(|base| with.contains(base)) {
            match self.repository.find_kept(index, base).await? {
                Found::There(kept) => {
                    return Ok(kept.files.into_iter().map(|file| (file.id.clone(), file)).collect());
                }
                Found::Missing => {}
                Found::Damaged(why) => {
                    let repository = &self.repository.0.name;
                    tracing::warn!(repository, snapshot = %base, %why, "going without an earlier snapshot");
                }
            }
        }
        Ok(HashMap::new())
    }

    /// Those of the files that are still there as they were written down. One
    /// that has got lost must not be missing in all snapshots from then on.
    async fn still_there(&self, files: Vec<File>) -> Result<HashMap<Id, File>> {
        let from: BTreeSet<Id> = files.iter().map(|file| file.from.clone()).collect();
        let looks = from.into_iter().map(|from| async move {
            let look = self.there.lock().entry(from.clone()).or_default().clone();
            look.get_or_try_init(|| self.repository.files_of(&from)).await?;
            Ok((from, look))
        });
        let there: HashMap<Id, _> = Repository::for_each(looks).await?.into_iter().collect();
        let size = |file: &File| there.get(&file.from)?.get()?.get(&file.id).copied();
        let (there, lost): (Vec<File>, Vec<File>) =
            files.into_iter().partition(|file| size(file) == Some(file.size));
        for File { id, from, .. } in &lost {
            let repository = &self.repository.0.name;
            tracing::warn!(repository, snapshot = %from, file = %id, "a file is missing or cut short: copying it again");
        }
        Ok(there.into_iter().map(|file| (file.id.clone(), file)).collect())
    }

    async fn copy_index(
        &self,
        cluster: &Storage,
        id: &Id,
        manifest: &Manifest,
        progress: &Mutex<Progress>,
    ) -> Result<IndexRecord> {
        let started_at_ms = now_ms();
        let name = &manifest.config.name;
        let mut sources = Vec::new();
        for split in &manifest.splits {
            sources.push(Source::new(&split.id, split_key(name, &split.id), What::Split(split))?);
            for id in split.lists() {
                let deletes = split.deletes.as_ref().filter(|deletes| deletes.id == *id);
                let list = deletes.map_or(List::Versions, |deletes| List::Deletes(deletes.count));
                sources.push(Source::new(id, deletes_key(name, id), What::List(list))?);
            }
        }
        let kept = |files| Kept::new(manifest, files);
        let copied = self.copy_files(cluster, id, sources, kept, progress).await?;
        Ok(IndexRecord {
            name: name.clone(),
            docs: manifest.num_docs(),
            splits: manifest.splits.len(),
            started_at_ms,
            ended_at_ms: now_ms().max(started_at_ms),
            ..copied
        })
    }

    /// The sets of synonyms as they are now, if there are any. An index does
    /// not keep those that it searches with: once it is restored it uses what
    /// the cluster has then, like one that is opened.
    async fn copy_synonyms(
        &self,
        cluster: &Storage,
        metastore: &Metastore,
        progress: &Mutex<Progress>,
    ) -> Result<Option<IndexRecord>> {
        let started_at_ms = now_ms();
        let mut sets = metastore.synonym_sets(Duration::ZERO).await?;
        for _ in 0..TRIES {
            if sets.sets.is_empty() {
                return Ok(None);
            }
            let sources = sets.sets.values().map(|set| {
                let SynonymVersion { object, rules, .. } = &set.newest;
                Source::new(object, synonyms::rules_key(object), What::List(List::Rules(*rules)))
            });
            let sources = sources.collect::<Result<_>>()?;
            let kept = |files| Kept::of_synonyms(&sets, files);
            let copied = self.copy_files(cluster, &Id::of_synonyms(), sources, kept, progress).await;
            match copied {
                Ok(copied) => {
                    return Ok(Some(IndexRecord {
                        name: "synonyms".to_string(),
                        docs: sets.sets.len() as u64,
                        started_at_ms,
                        ended_at_ms: now_ms().max(started_at_ms),
                        ..copied
                    }));
                }
                Err(error) => {
                    // What has been replaced for a while is gone.
                    let now = metastore.synonym_sets(Duration::ZERO).await?;
                    if now == sets {
                        return Err(self.problem(&format!("the sets of synonyms cannot be copied: {error}")));
                    }
                    sets = now;
                }
            }
        }
        Err(self.problem("the sets of synonyms are changing too fast to be copied"))
    }

    /// Copies what no earlier snapshot has under this id, and writes down
    /// where all of it is.
    async fn copy_files(
        &self,
        cluster: &Storage,
        id: &Id,
        sources: Vec<Source<'_>>,
        kept: impl FnOnce(Vec<File>) -> Result<Kept>,
        progress: &Mutex<Progress>,
    ) -> Result<IndexRecord> {
        let mut earlier = self.earlier_files(id).await?;
        let known = sources.iter().filter_map(|source| earlier.remove(&source.id)).collect();
        let mut earlier = self.still_there(known).await?;
        let (mut files, mut wanted) = (Vec::new(), Vec::new());
        for source in sources {
            match earlier.remove(&source.id) {
                Some(known) => files.push(known),
                None => wanted.push(source),
            }
        }
        let known_bytes: u64 = files.iter().map(|file| file.size).sum();
        let new_bytes: u64 = wanted.iter().filter_map(Source::split).map(|split| split.size_bytes).sum();
        {
            let mut progress = progress.lock();
            progress.files += files.len() + wanted.len();
            progress.bytes += known_bytes + new_bytes;
            progress.new_files += wanted.len();
            progress.new_bytes += new_bytes;
        }
        let new_files = wanted.len();
        let copies = wanted.into_iter().map(|source| self.copy_file(cluster, source, progress));
        let copied = Repository::for_each(copies).await?;
        let new_bytes = copied.iter().map(|file| file.size).sum::<u64>();
        files.extend(copied);
        files.sort_by(|a, b| a.id.cmp(&b.id));
        // Where the files are is one more, which is always new.
        let (count, bytes) = (files.len(), files.iter().map(|file| file.size).sum::<u64>());
        let kept = write(&kept(files)?)?;
        let own = kept.len() as u64;
        self.storage().put(&kept_key(id, &self.id), kept).await?;
        Ok(IndexRecord {
            id: id.clone(),
            files: count + 1,
            bytes: bytes + own,
            new_files: new_files + 1,
            new_bytes: new_bytes + own,
            ..IndexRecord::default()
        })
    }

    /// Copies a file. A list is looked at on the way: whoever restores it could
    /// not use one that is damaged, nor could later snapshots tell.
    async fn copy_file(
        &self,
        cluster: &Storage,
        Source { id, from, what }: Source<'_>,
        progress: &Mutex<Progress>,
    ) -> Result<File> {
        let Inner { transfers, terms, storage, .. } = &*self.repository.0;
        let _turn = transfers.acquire().await.map_err(Error::internal)?;
        let to = file_key(&self.id, &id);
        let file = |size, crc32| File { id: id.clone(), from: self.id.clone(), size, crc32 };
        let file = match what {
            What::Split(split) => {
                let seen = storage.copy_from(cluster, &from, &to, split.size_bytes, &terms.writing).await?;
                let expected = file(split.size_bytes, split.crc32);
                match seen {
                    Some(seen) if !expected.is(seen) => {
                        return Err(Error::Storage(format!(
                            "[{from}] is damaged: it is not what was written"
                        )));
                    }
                    Some(Contents { size, crc32 }) => file(size, Some(crc32)),
                    None => expected,
                }
            }
            What::List(list) => {
                let missing = || Error::Storage(format!("[{from}] is not there"));
                let bytes = cluster.get(&from).await?.ok_or_else(missing)?;
                let (looked_at, name) = (bytes.clone(), from.clone());
                let check = move || list.check(&name, &looked_at);
                tokio::task::spawn_blocking(check).await.map_err(Error::internal)??;
                let Contents { size, crc32 } = Contents::of(&bytes);
                terms.writing.take(size).await;
                storage.put(&to, bytes).await?;
                file(size, Some(crc32))
            }
        };
        let mut progress = progress.lock();
        progress.copied_files += 1;
        progress.copied_bytes += file.size;
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_storage::StorageOptions;

    use super::*;

    /// Or what is being copied could be removed before its time.
    #[tokio::test]
    async fn a_pin_that_was_not_written_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::from_uri(dir.path().to_str().unwrap(), StorageOptions::default()).unwrap();
        let mut held = Held::new(&Metastore::new(storage.clone()), "0a".into(), Duration::from_secs(1));
        held.hold("a", 1).await.unwrap();
        let first = storage.list("", None).await.unwrap().remove(0).path;
        held.lasting = Duration::from_secs(7200);
        let (pins, away) = (dir.path().join("indexes/a/pins"), dir.path().join("away"));
        std::fs::rename(&pins, &away).unwrap();
        std::fs::write(&pins, "").unwrap();
        assert!(held.renew().await.is_err());
        std::fs::remove_file(&pins).unwrap();
        std::fs::rename(&away, &pins).unwrap();
        held.renew().await.unwrap();
        let there = storage.list("", None).await.unwrap();
        assert!(there.len() == 1 && there[0].path > first, "{there:?}");
        held.release_all().await;
        assert!(storage.list("", None).await.unwrap().is_empty());
    }
}
