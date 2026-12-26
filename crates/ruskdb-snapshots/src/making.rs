//! Making a snapshot.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::{
    Manifest, Metastore, Pin, SplitMeta, deletes_key, end_of_pin, holder_for_snapshot, now_ms, split_key,
    synonyms,
};
use ruskdb_storage::{Contents, Storage};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::catalogue::{Catalogue, Settled, State};
use crate::record::{File, Kept, Plan, id_of, write};
use crate::repository::{AT_ONCE, Inner, alive_key, at_once, file_key, kept_key, plan_key, record_key};
use crate::{Failure, Id, IndexRecord, Progress, Record, Repository, Surroundings};

/// Indexes that are looked at at once. Their files share the requests that a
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

/// Somebody is making this snapshot.
pub struct Attempt {
    repository: Repository,
    pub id: Id,
    pub name: String,
    pub started_at_ms: u64,
    /// Snapshots whose files it may refer to, newest first.
    bases: Vec<Id>,
    stop: watch::Receiver<Option<String>>,
}

/// What is to be copied: the file, where it is, and what is known about it if
/// it is a split.
struct Source<'a> {
    id: Id,
    from: String,
    split: Option<&'a SplitMeta>,
}

impl<'a> Source<'a> {
    fn new(id: &str, from: String, split: Option<&'a SplitMeta>) -> Result<Self> {
        let id = Id::read(id).ok_or_else(|| Error::internal(format!("[{id}] is not an id")))?;
        Ok(Self { id, from, split })
    }
}

/// Versions of indexes that nothing may be removed from.
struct Held<'a> {
    metastore: &'a Metastore,
    holder: String,
    lasting: Duration,
    /// By index: the version, and until when.
    pins: Mutex<BTreeMap<String, (u64, u64)>>,
}

impl Held<'_> {
    fn end(&self) -> u64 {
        end_of_pin(now_ms(), now_ms() + self.lasting.as_millis() as u64)
    }

    async fn hold(&self, index: &str, version: u64) -> Result<()> {
        let until = self.end();
        self.pins.lock().insert(index.to_string(), (version, until));
        self.metastore.pin(index, &Pin { version, until, holder: &self.holder }).await
    }

    async fn let_go(&self, index: &str, (version, until): (u64, u64)) -> Result<()> {
        self.metastore.unpin(index, &Pin { version, until, holder: &self.holder }).await
    }

    /// Has one last on that is still held.
    async fn hold_on(&self, index: &str) -> Result<()> {
        let (before, after) = {
            let mut pins = self.pins.lock();
            let Some(pin) = pins.get_mut(index) else { return Ok(()) };
            let before = std::mem::replace(pin, (pin.0, self.end()));
            (before, *pin)
        };
        let (version, until) = after;
        self.metastore.pin(index, &Pin { version, until, holder: &self.holder }).await?;
        if before != after {
            self.let_go(index, before).await?;
        }
        // It may have been released while the new one was on its way.
        let is_held = self.pins.lock().contains_key(index);
        if is_held { Ok(()) } else { self.let_go(index, after).await }
    }

    /// Has them last on.
    async fn renew(&self) -> Result<()> {
        let soon = now_ms() + (self.lasting / 2).as_millis() as u64;
        let ending = |(index, pin): (&String, &(u64, u64))| (pin.1 < soon).then(|| index.clone());
        let ending: Vec<String> = self.pins.lock().iter().filter_map(ending).collect();
        let renewing = ending.iter().map(|index| self.hold_on(index));
        Repository::for_each(renewing).await.map(|_: Vec<()>| ())
    }

    /// A pin that stays because of an error ends by itself.
    async fn release(&self, index: &str) {
        let pin = self.pins.lock().remove(index);
        if let Some(pin) = pin
            && let Err(error) = self.let_go(index, pin).await
        {
            tracing::debug!(index, %error, "a pin was not removed and will end by itself");
        }
    }

    async fn release_all(&self) {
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
        Ok(Attempt { repository: self.clone(), id, name: name.to_string(), started_at_ms, bases, stop })
    }

    /// Has an attempt end early, if this node is making it.
    pub fn stop(&self, id: &Id, why: &str) -> bool {
        let making = self.0.making.lock();
        making.get(id).is_some_and(|ending| ending.send(Some(why.to_string())).is_ok())
    }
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
        let held = Held {
            metastore,
            holder: holder_for_snapshot(self.id.as_str()),
            lasting: patience.dead_after + patience.dead_after / 2,
            pins: Mutex::default(),
        };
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
    async fn settle(&self, made: Result<Record>) -> Result<Arc<Record>> {
        let repository = self.repository.clone();
        let id = &self.id;
        let outcome = match made {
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
            // Nobody can complete it now, so nobody will refer to its files.
            (Ok(_), _) => repository.clear_up(id).await,
            // Others find out, and do that.
            (Err(_), _) => return Err(error),
        }
        .unwrap_or_else(|error| {
            tracing::warn!(repository = repository.0.name, %error, "files of a snapshot that failed are left");
        });
        // Somebody may wait for this one to end.
        let _ = repository.sweep().await;
        Err(error)
    }

    async fn finish(&self, record: Record) -> Arc<Record> {
        let repository = &self.repository;
        let passing = vec![plan_key(&self.id), alive_key(&self.id)];
        let cleared = async {
            self.storage().delete_all(passing).await?;
            repository.sweep().await
        };
        if let Err(error) = cleared.await {
            tracing::warn!(repository = repository.0.name, %error, "what is no longer needed was not all removed");
        }
        Arc::new(record)
    }

    /// Shows others that it goes on, until all has been copied. Returns why
    /// it may not go on.
    async fn stay_alive(&self, held: &Held<'_>, progress: &Mutex<Progress>, copied: &Notify) -> Result<()> {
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
    async fn beat(&self, held: &Held<'_>, progress: Progress) -> Result<bool> {
        let said = Bytes::from(serde_json::to_vec(&progress).map_err(Error::internal)?);
        self.storage().put(&alive_key(&self.id), said).await?;
        held.renew().await?;
        let catalogue = self.repository.catalogue(Duration::ZERO).await?;
        Ok(catalogue.line(&self.id).is_some_and(|line| line.state == State::Running))
    }

    async fn copy_all(
        &self,
        cluster: &Storage,
        held: &Held<'_>,
        order: Order,
        progress: &Mutex<Progress>,
    ) -> Result<Record> {
        let mut record = Record::new(&self.name, self.started_at_ms, order.around);
        let read = order.indexes.iter().map(|index| self.read_index(held, index));
        // All of them at first, for them to be from about the same moment.
        let read = at_once(read, AT_ONCE);
        let mut found = Vec::new();
        for (index, read) in read.collect::<Vec<_>>().await {
            match read {
                Ok(Some(manifest)) => found.push((id_of(&manifest), manifest)),
                Ok(None) => {}
                Err(error) => self.without(&mut record, &index, None, error, order.partial)?,
            }
        }
        // They are pinned now. Of one that is being deleted for its age nobody
        // looks at the pins any more.
        let expired = held.metastore.expired(Duration::ZERO).await?;
        let is_going = |it: &Manifest| expired.of(&it.config.name, &it.uuid).is_some_and(|it| it.sealed);
        for (_, manifest) in found.extract_if(.., |(_, manifest)| is_going(manifest)) {
            held.release(&manifest.config.name).await;
        }
        found.sort_by(|(_, a), (_, b)| a.config.name.cmp(&b.config.name));
        let plan = found.iter().map(|(id, manifest)| (manifest.config.name.clone(), id.clone())).collect();
        self.storage().put(&plan_key(&self.id), write(&Plan::new(plan, order.synonyms))?).await?;
        progress.lock().indexes = found.len();
        let said = *progress.lock();
        self.beat(held, said).await?;

        if order.synonyms {
            record.synonyms = self.copy_synonyms(cluster, held.metastore, progress).await?;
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
        self.storage().put(&record_key(&self.id), write(&record)?).await?;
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
    async fn read_index(&self, held: &Held<'_>, index: &str) -> (String, Result<Option<Arc<Manifest>>>) {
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

    /// The files of an index in the newest snapshot that has some.
    async fn earlier_files(&self, index: &Id) -> Result<HashMap<Id, File>> {
        if self.bases.is_empty() {
            return Ok(HashMap::new());
        }
        let with = self.repository.attempts_with(index).await?;
        let Some(base) = self.bases.iter().find(|base| with.contains(base)) else {
            return Ok(HashMap::new());
        };
        let kept = self.repository.find_kept(index, base).await?;
        let files = kept.map(|kept| kept.files).unwrap_or_default();
        Ok(files.into_iter().map(|file| (file.id.clone(), file)).collect())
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
            sources.push(Source::new(&split.id, split_key(name, &split.id), Some(split))?);
            for list in split.lists() {
                sources.push(Source::new(list, deletes_key(name, list), None)?);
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
                let object = &set.newest.object;
                Source::new(object, synonyms::rules_key(object), None)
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
        let earlier = self.earlier_files(id).await?;
        let (mut files, mut wanted) = (Vec::new(), Vec::new());
        for source in sources {
            match earlier.get(&source.id) {
                Some(known) => files.push(known.clone()),
                None => wanted.push(source),
            }
        }
        let known_bytes: u64 = files.iter().map(|file| file.size).sum();
        let new_bytes: u64 =
            wanted.iter().filter_map(|source| source.split).map(|split| split.size_bytes).sum();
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

    /// Copies a file. One that is not a split is small and nothing is written
    /// down about it, so it is always looked at.
    async fn copy_file(
        &self,
        cluster: &Storage,
        Source { id, from, split }: Source<'_>,
        progress: &Mutex<Progress>,
    ) -> Result<File> {
        let Inner { requests, terms, storage, .. } = &*self.repository.0;
        let _turn = requests.acquire().await.map_err(Error::internal)?;
        let to = file_key(&self.id, &id);
        let file = |size, crc32| File { id: id.clone(), from: self.id.clone(), size, crc32 };
        let file = match split {
            Some(split) => {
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
            None => {
                let Contents { size, crc32 } =
                    storage.carry_from(cluster, &from, &to, &terms.writing).await?;
                file(size, Some(crc32))
            }
        };
        let mut progress = progress.lock();
        progress.copied_files += 1;
        progress.copied_bytes += file.size;
        Ok(file)
    }
}
