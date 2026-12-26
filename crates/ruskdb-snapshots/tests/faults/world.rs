//! Buckets that stop, lose answers or are slow, and nodes that use them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use parking_lot::Mutex;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use ruskdb_common::{IndexConfig, SynonymRules};
use ruskdb_metastore::synonyms::Change;
use ruskdb_metastore::{DeletesMeta, Manifest, Metastore, SplitMeta, split_key};
use ruskdb_snapshots::{Id, Order, Patience, Repository, State, Surroundings, Terms};
use ruskdb_split::DeletedDocs;
use ruskdb_storage::{Contents, Storage, StorageOptions};
use tokio::sync::Notify;

/// What a store does with one of the requests it gets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fault {
    None,
    /// It and all that follow fail, and nothing is done.
    Stop,
    /// It is done, but the answer does not arrive, nor any later one.
    StopAfter,
    /// Only this one fails.
    Fail,
    /// Only this one is done without an answer.
    Lose,
    /// This one waits until it is told to [go on](Faults::go_on).
    Wait,
    /// Only this one is done without an answer, and the next one waits.
    LoseAndWait,
}

/// Counts requests, for as many stores as share it.
#[derive(Debug)]
pub struct Faults {
    fault: Fault,
    at: usize,
    seen: AtomicUsize,
    /// Longest wait before a request is carried out, and after.
    slowness: Duration,
    seed: AtomicU64,
    /// How long signs of life, pins and records take, which nobody can take
    /// back.
    lateness: Duration,
    waits: Notify,
    goes_on: Notify,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            fault: Fault::None,
            at: 0,
            seen: AtomicUsize::new(0),
            slowness: Duration::ZERO,
            seed: AtomicU64::new(0),
            lateness: Duration::ZERO,
            waits: Notify::new(),
            goes_on: Notify::new(),
        }
    }
}

impl Faults {
    pub fn new(fault: Fault, at: usize) -> Arc<Self> {
        Arc::new(Self { fault, at, ..Self::default() })
    }

    pub fn slow(slowness: Duration, seed: u64) -> Arc<Self> {
        Arc::new(Self { slowness, seed: AtomicU64::new(seed), ..Self::default() })
    }

    pub fn late(lateness: Duration) -> Arc<Self> {
        Arc::new(Self { lateness, ..Self::default() })
    }

    /// How many requests there were.
    pub fn count(&self) -> usize {
        self.seen.load(Relaxed)
    }

    pub fn was_reached(&self) -> bool {
        self.count() > self.at
    }

    /// Until the request that is to wait has come.
    pub async fn is_waiting(&self) {
        self.waits.notified().await;
    }

    pub fn go_on(&self) {
        self.goes_on.notify_one();
    }

    async fn dawdle(&self) {
        if !self.slowness.is_zero() {
            let seed = self.seed.fetch_add(0x9E37_79B9_7F4A_7C15, Relaxed);
            let share = StdRng::seed_from_u64(seed).random_range(0.0..1.0_f64);
            // Most are fast and some very slow.
            tokio::time::sleep(self.slowness.mul_f64(share.powi(4))).await;
        }
    }

    async fn pass<T>(&self, done: impl Future<Output = object_store::Result<T>>) -> object_store::Result<T> {
        let number = self.seen.fetch_add(1, Relaxed);
        let lost = || object_store::Error::Generic { store: "test", source: "lost".into() };
        let (is_done, is_told) = match self.fault {
            Fault::Stop => (number < self.at, number < self.at),
            Fault::StopAfter => (number <= self.at, number < self.at),
            Fault::Fail => (number != self.at, number != self.at),
            Fault::Lose | Fault::LoseAndWait => (true, number != self.at),
            Fault::None | Fault::Wait => (true, true),
        };
        let waiting = match self.fault {
            Fault::Wait => Some(self.at),
            Fault::LoseAndWait => Some(self.at + 1),
            _ => None,
        };
        if waiting == Some(number) {
            self.waits.notify_one();
            self.goes_on.notified().await;
        }
        if !is_done {
            return Err(lost());
        }
        self.dawdle().await;
        let done = done.await;
        self.dawdle().await;
        if is_told { done } else { Err(lost()) }
    }
}

#[derive(Debug)]
struct Shaky {
    store: Arc<InMemory>,
    faults: Arc<Faults>,
}

impl std::fmt::Display for Shaky {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shaky")
    }
}

#[async_trait]
impl ObjectStore for Shaky {
    async fn put_opts(
        &self,
        path: &Path,
        data: PutPayload,
        options: PutOptions,
    ) -> object_store::Result<PutResult> {
        let is_late =
            ["/alive/", "/pins/", "/snapshots/"].iter().any(|folder| path.as_ref().contains(folder));
        if is_late && !self.faults.lateness.is_zero() {
            // Not a point at which a request can be given up.
            std::thread::sleep(self.faults.lateness);
        }
        self.faults.pass(self.store.put_opts(path, data, options)).await
    }

    async fn put_multipart_opts(
        &self,
        path: &Path,
        options: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.faults.pass(self.store.put_multipart_opts(path, options)).await
    }

    async fn get_opts(&self, path: &Path, options: GetOptions) -> object_store::Result<GetResult> {
        self.faults.pass(self.store.get_opts(path, options)).await
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let (store, faults) = (self.store.clone(), self.faults.clone());
        let delete = move |path: object_store::Result<Path>| {
            let (store, faults) = (store.clone(), faults.clone());
            async move {
                let path = path?;
                faults.pass(async { object_store::ObjectStoreExt::delete(&*store, &path).await }).await?;
                Ok(path)
            }
        };
        paths.then(delete).boxed()
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let (store, faults, prefix) = (self.store.clone(), self.faults.clone(), prefix.cloned());
        let listed = async move {
            let all = store.list(prefix.as_ref()).collect::<Vec<_>>();
            match faults.pass(async { Ok(all.await) }).await {
                Ok(found) => futures::stream::iter(found),
                Err(error) => futures::stream::iter(vec![Err(error)]),
            }
        };
        futures::stream::once(listed).flatten().boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.faults.pass(self.store.list_with_delimiter(prefix)).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> object_store::Result<()> {
        self.faults.pass(self.store.copy_opts(from, to, options)).await
    }
}

/// The buckets of a cluster and of a repository, or one for both.
#[derive(Clone)]
pub struct World {
    pub cluster: Arc<InMemory>,
    pub repository: Arc<InMemory>,
}

/// What one node has of it.
pub struct Node {
    pub cluster: Storage,
    pub metastore: Metastore,
    /// Where the repository is.
    pub place: Storage,
    pub repository: Repository,
}

pub fn terms(patience: Patience) -> Terms {
    Terms { most: 1000, patience, ..Terms::default() }
}

const LIVELY: Duration = Duration::from_millis(5);

impl World {
    pub fn new(is_beside: bool) -> Self {
        let cluster = Arc::new(InMemory::new());
        let repository = if is_beside { cluster.clone() } else { Arc::default() };
        Self { cluster, repository }
    }

    /// `dead_after` is how long the node waits for a sign of others.
    pub fn node(&self, faults: &Arc<Faults>, dead_after: Duration) -> Node {
        let options = || StorageOptions { cache_bytes: 0, ..StorageOptions::default() };
        let open = |store: &Arc<InMemory>, prefix| {
            let store = Shaky { store: store.clone(), faults: faults.clone() };
            Storage::new(Arc::new(store), prefix, options())
        };
        let cluster = open(&self.cluster, "c");
        let place = match Arc::ptr_eq(&self.cluster, &self.repository) {
            true => cluster.beside("r", options()),
            false => open(&self.repository, "r"),
        };
        let patience = Patience { beat: LIVELY, dead_after };
        Node {
            metastore: Metastore::new(cluster.clone()),
            cluster,
            repository: Repository::new("repo", place.clone(), terms(patience)),
            place,
        }
    }

    pub fn healthy(&self) -> Node {
        self.node(&Faults::new(Fault::None, 0), Duration::from_secs(600))
    }

    /// What somebody does in the repository without RuskDB. Returns what was
    /// there before.
    pub async fn overwrite(&self, key: &str, bytes: Option<Bytes>) -> Option<Bytes> {
        let path = Path::from(format!("r/{key}"));
        let before = match self.repository.get(&path).await {
            Ok(found) => Some(found.bytes().await.unwrap()),
            Err(_) => None,
        };
        match bytes {
            Some(bytes) => drop(self.repository.put(&path, bytes.into()).await.unwrap()),
            None => self.repository.delete(&path).await.unwrap(),
        }
        before
    }

    /// Removes all that is in the repository, its catalogue as well.
    pub async fn empty(&self) {
        for object in self.repository.list(Some(&Path::from("r"))).collect::<Vec<_>>().await {
            self.repository.delete(&object.unwrap().location).await.unwrap();
        }
    }

    /// Cuts something short, and returns what it was.
    pub async fn truncate(&self, key: &str) -> Bytes {
        let whole = self.overwrite(key, Some(Bytes::new())).await.unwrap();
        self.overwrite(key, Some(whole.slice(..whole.len() / 2))).await;
        whole
    }

    /// The keys in the repository, and nothing about those that are looked
    /// at by the registry alone.
    pub async fn keys(&self) -> BTreeSet<String> {
        let all: Vec<_> = self.repository.list(Some(&Path::from("r"))).collect().await;
        let keys = all.into_iter().map(|object| object.unwrap().location.to_string());
        let keys = keys.map(|key| key.strip_prefix("r/").unwrap().to_string());
        keys.filter(|key| !key.starts_with("system/") && key != "clock").collect()
    }
}

/// What a split or a list consists of can be told from its id.
pub fn content(id: &str) -> Bytes {
    Bytes::from(format!("content of {id} ").repeat(3))
}

pub fn split(id: &str, is_known: bool) -> SplitMeta {
    let content = Contents::of(&content(id));
    SplitMeta {
        id: id.into(),
        num_docs: 10,
        size_bytes: content.size,
        footer_offset: 5,
        time_range: None,
        multi_valued_fields: None,
        created_at_ms: 0,
        deletes: None,
        first_seq_no: 0,
        versions: None,
        vectors: BTreeMap::new(),
        crc32: is_known.then_some(content.crc32),
        suggested_bytes: Default::default(),
    }
}

impl Node {
    pub async fn add_split(&self, index: &str, id: &str, is_known: bool) {
        self.cluster.put(&split_key(index, id), content(id)).await.unwrap();
        let add = |m: &mut Manifest| {
            m.splits.push(split(id, is_known));
            Ok(())
        };
        self.metastore.commit(index, add).await.unwrap();
    }

    pub async fn create(&self, index: &str, splits: &[&str]) {
        let config = IndexConfig { name: index.into(), ..IndexConfig::default() };
        self.metastore.create_index(config).await.unwrap();
        for id in splits {
            self.add_split(index, id, id.len() % 2 == 0).await;
        }
    }

    pub async fn delete_from(&self, index: &str, count: u64) {
        let mut deleted = DeletedDocs::default();
        for doc in 0..count {
            deleted.insert("segment", doc as u32);
        }
        let list = deleted.to_bytes().into();
        let DeletesMeta { id, .. } = self.metastore.write_deletes(index, count, list).await.unwrap();
        let change = |m: &mut Manifest| {
            m.splits[0].deletes = Some(DeletesMeta { id: id.clone(), count });
            Ok(())
        };
        self.metastore.commit(index, change).await.unwrap();
    }

    /// Makes a set of synonyms with these rules, or gives it these.
    pub async fn put_synonyms(&self, set: &str, rules: &[&str]) {
        let rules: SynonymRules = rules.iter().map(|rule| (rule.to_string(), rule.to_string())).collect();
        let how = Change { reads: false, due: false };
        self.metastore.change_synonyms(set, how, move |_| Ok((Some(rules.clone()), ()))).await.unwrap();
    }

    pub async fn make(&self, name: &str, indexes: &[&str]) -> ruskdb_common::Result<()> {
        let attempt = self.repository.begin(name).await?;
        let indexes = indexes.iter().map(|index| index.to_string()).collect();
        let order = Order { indexes, partial: false, synonyms: true, around: Surroundings::default() };
        let progress = Mutex::default();
        attempt.make(&self.cluster, &self.metastore, order, &progress).await.map(|_| ())
    }

    pub async fn delete(&self, name: &str) -> ruskdb_common::Result<()> {
        let catalogue = self.repository.catalogue(Duration::ZERO).await?;
        match catalogue.find(name).map(|(id, _)| id.clone()) {
            Some(id) => self.repository.delete(&[id]).await,
            None => Ok(()),
        }
    }

    pub async fn id_of(&self, name: &str) -> Id {
        let catalogue = self.repository.catalogue(Duration::ZERO).await.unwrap();
        catalogue.find(name).unwrap().0.clone()
    }

    pub async fn names(&self) -> Vec<String> {
        let catalogue = self.repository.catalogue(Duration::ZERO).await.unwrap();
        let complete = catalogue.snapshots().filter(|(_, line)| matches!(line.state, State::Complete { .. }));
        complete.map(|(_, line)| line.name.clone()).collect()
    }

    /// Reads all of every snapshot that is complete, and returns the keys
    /// that belong to them.
    pub async fn check(&self, about: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        for id in self.repository.catalogue(Duration::ZERO).await.unwrap().complete() {
            match self.check_one(&id).await {
                Ok(found) => keys.extend(found),
                // Deleted meanwhile, perhaps.
                Err(why) => {
                    let now = self.repository.catalogue(Duration::ZERO).await.unwrap();
                    assert!(!now.complete().contains(&id), "{about}: snapshot {id}: {why}");
                }
            }
        }
        keys
    }

    /// The keys that have to stay: those of all that are complete, and of
    /// those that somebody has given up who may have been complete all the
    /// same.
    pub async fn needed(&self, about: &str) -> BTreeSet<String> {
        let mut keys = self.check(about).await;
        let catalogue = self.repository.catalogue(Duration::ZERO).await.unwrap();
        for (id, line) in catalogue.snapshots() {
            let is_written = self.place.get(&format!("snapshots/{id}.json")).await.unwrap().is_some();
            if is_written && matches!(line.state, State::Failed { .. }) {
                let found = self.check_one(id).await;
                keys.extend(found.unwrap_or_else(|why| panic!("{about}: snapshot {id}: {why}")));
            }
        }
        keys
    }

    /// Deletes all snapshots, in whatever state they are.
    pub async fn delete_all(&self) {
        let catalogue = self.repository.catalogue(Duration::ZERO).await.unwrap();
        let all: Vec<Id> = catalogue.snapshots().map(|(id, _)| id.clone()).collect();
        self.repository.delete(&all).await.unwrap();
    }

    pub async fn check_one(&self, id: &Id) -> Result<BTreeSet<String>, String> {
        let mut keys = BTreeSet::from([format!("snapshots/{id}.json")]);
        let record = self.repository.record(id).await.map_err(|e| e.to_string())?;
        for index in record.indexes.iter().chain(&record.synonyms) {
            keys.insert(format!("indexes/{}/{id}.json", index.id));
            let kept = self.repository.kept(index, id).await.map_err(|e| e.to_string())?;
            let (docs, splits) = if record.synonyms.as_ref() == Some(index) {
                (kept.synonyms().map_err(|e| e.to_string())?.sets.len() as u64, 0)
            } else {
                let manifest = kept.manifest(&index.name).map_err(|e| e.to_string())?;
                (manifest.num_docs(), manifest.splits.len())
            };
            if docs != index.docs || splits != index.splits || kept.files.len() + 1 != index.files {
                return Err(format!("{index:?} is not what was kept"));
            }
            for file in &kept.files {
                let key = format!("files/{}/{}", file.from, file.id);
                let found = self.repository.contents(file).await.map_err(|e| format!("{key}: {e}"))?;
                let found = found.ok_or_else(|| format!("{key} is not there"))?;
                if !file.is(found) || found.size == 0 {
                    return Err(format!("{key} is {found:?} instead of {file:?}"));
                }
                keys.insert(key);
            }
        }
        Ok(keys)
    }
}
