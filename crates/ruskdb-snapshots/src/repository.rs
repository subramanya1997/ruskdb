//! A repository: a storage of its own, laid out like this.
//!
//! ```text
//! system/registry/{version}.json   the catalogue
//! snapshots/{S}.json               the record of a snapshot
//! indexes/{index}/{S}.json         an index as it was, and where its files are
//! files/{S}/{id}                   splits and lists that S has copied
//! plans/{S}.json, alive/{S}        while S is being made
//! ```
//!
//! S is the id of one attempt to make a snapshot. All but the last two are
//! written once, by that attempt.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::stream::{BufferUnordered, Iter, TryCollect};
use futures::{StreamExt, TryStreamExt};
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::Registry;
use ruskdb_storage::{Contents, Pace, Storage};
use tokio::sync::{OnceCell, Semaphore, watch};

use crate::catalogue::Catalogue;
use crate::record::{File, IndexRecord, Kept, Plan, Record, Written, damaged, read};
use crate::{Id, Progress};

/// Requests that one node has going for a repository at once.
pub(crate) const AT_ONCE: usize = 16;

/// Records that are kept in memory, in bytes.
const REMEMBERED: u64 = 32 << 20;

/// How long old versions of the catalogue are kept. Must be longer than a
/// node goes by one that it has seen.
const CATALOGUE_GRACE: Duration = Duration::from_secs(300);

/// How somebody who works on something in a repository shows that they still
/// do. All by the clock of the store.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    pub beat: Duration,
    /// After so long without a sign others clear up.
    pub dead_after: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self { beat: Duration::from_secs(30), dead_after: Duration::from_secs(600) }
    }
}

/// What applies to a repository, apart from where it is.
#[derive(Debug, Default)]
pub struct Terms {
    pub readonly: bool,
    /// Snapshots that there may be.
    pub most: usize,
    /// For what passes through this node on the way there, and back.
    pub writing: Arc<Pace>,
    pub reading: Arc<Pace>,
    pub patience: Patience,
}

pub(crate) struct Inner {
    /// What users call it, for messages.
    pub name: String,
    pub storage: Storage,
    pub terms: Terms,
    catalogue: Registry,
    is_verified: OnceCell<()>,
    records: moka::sync::Cache<Id, Arc<Record>>,
    /// What this node is making, and how to end that.
    pub making: Mutex<HashMap<Id, watch::Sender<Option<String>>>>,
    pub requests: Semaphore,
}

/// See the [module](self). Cheap to clone.
#[derive(Clone)]
pub struct Repository(pub(crate) Arc<Inner>);

pub(crate) fn record_key(id: &Id) -> String {
    format!("snapshots/{id}.json")
}

pub(crate) fn kept_key(index: &Id, id: &Id) -> String {
    format!("indexes/{index}/{id}.json")
}

pub(crate) fn file_key(from: &Id, file: &Id) -> String {
    format!("files/{from}/{file}")
}

pub(crate) fn plan_key(id: &Id) -> String {
    format!("plans/{id}.json")
}

pub(crate) fn alive_key(id: &Id) -> String {
    format!("alive/{id}")
}

/// The id at the end of a key.
pub(crate) fn id_in(key: &str) -> Option<Id> {
    let last = key.rsplit('/').next()?;
    Id::read(last.strip_suffix(".json").unwrap_or(last))
}

pub(crate) type AtOnce<F> = BufferUnordered<Iter<std::vec::IntoIter<F>>>;

/// Runs so many of these at a time. They are listed first: the compiler does
/// not see that a task may hold on to whatever makes them.
pub(crate) fn at_once<F: Future>(items: impl IntoIterator<Item = F>, most: usize) -> AtOnce<F> {
    futures::stream::iter(items.into_iter().collect::<Vec<F>>()).buffer_unordered(most)
}

impl Repository {
    pub fn new(name: &str, storage: Storage, terms: Terms) -> Self {
        let weight = |_: &Id, record: &Arc<Record>| {
            u32::try_from(1000 + 300 * (record.indexes.len() + record.around.streams.len()))
                .unwrap_or(u32::MAX)
        };
        Self(Arc::new(Inner {
            name: name.to_string(),
            catalogue: Registry::new(storage.clone()),
            storage,
            terms,
            is_verified: OnceCell::new(),
            records: moka::sync::Cache::builder().max_capacity(REMEMBERED).weigher(weight).build(),
            making: Mutex::default(),
            requests: Semaphore::new(AT_ONCE),
        }))
    }

    pub fn terms(&self) -> &Terms {
        &self.0.terms
    }

    pub(crate) fn storage(&self) -> &Storage {
        &self.0.storage
    }

    pub(crate) fn problem(&self, kind: &'static str, status: u16, why: &str) -> Error {
        Problem::new(status, kind, format!("[{}] {why}", self.0.name)).into()
    }

    /// Finds out whether snapshots can be kept here. A store that overwrites
    /// what it was asked not to overwrite could lose any of them.
    pub async fn verify(&self) -> Result<()> {
        let unusable = |why: &str| {
            self.problem("repository_verification_exception", 500, &format!("cannot be used: {why}"))
        };
        let storage = self.storage();
        if self.terms().readonly {
            return storage
                .list("system/registry", None)
                .await
                .map(|_| ())
                .map_err(|e| unusable(&e.to_string()));
        }
        let folder = format!("verify/{}", Id::new());
        let (one, many) = (format!("{folder}/one"), format!("{folder}/many"));
        let tried = async {
            storage.put_if_absent(&one, Bytes::from_static(b"first")).await?;
            let overwrites = storage.put_if_absent(&one, Bytes::from_static(b"second")).await?;
            let racing = (0..4).map(|n| storage.put_if_absent(&many, Bytes::from(vec![n])));
            let winners = futures::future::try_join_all(racing).await?.into_iter().filter(|won| *won).count();
            let found = storage.get(&one).await?;
            let listed = storage.list(&folder, None).await?;
            Ok((overwrites || winners > 1, found, listed.len()))
        };
        let outcome: Result<_> = tried.await;
        let cleared = storage.delete_all(vec![one, many]).await;
        let (overwrites, found, listed) = outcome.map_err(|e| unusable(&e.to_string()))?;
        if overwrites {
            return Err(unusable(
                "the store writes over an object that is there although it was asked not to (If-None-Match), and \
                 snapshots are not safe without that",
            ));
        }
        if found.as_deref() != Some(b"first") || listed != 2 {
            return Err(unusable("what was written there is not found again"));
        }
        cleared.map_err(|e| unusable(&e.to_string()))
    }

    pub(crate) fn check_writable(&self, to: &str) -> Result<()> {
        match self.terms().readonly {
            false => Ok(()),
            true => {
                Err(self.problem("repository_exception", 500, &format!("cannot {to} a readonly repository")))
            }
        }
    }

    /// Which snapshots there are, as of at most `max_staleness` ago.
    pub async fn catalogue(&self, max_staleness: Duration) -> Result<Arc<Catalogue>> {
        self.0.catalogue.read(max_staleness).await
    }

    pub(crate) async fn change<T>(&self, edit: impl FnMut(&mut Catalogue) -> Result<T>) -> Result<T> {
        self.check_writable("write to")?;
        // It may have been registered without asking for that.
        self.0.is_verified.get_or_try_init(|| self.verify()).await?;
        self.0.catalogue.update(edit).await
    }

    /// Removes versions of the catalogue that nobody goes by any more.
    pub(crate) async fn purge_catalogue(&self) {
        if let Err(error) = self.0.catalogue.purge(CATALOGUE_GRACE).await {
            tracing::warn!(repository = self.0.name, %error, "old versions of the catalogue were not removed");
        }
    }

    /// Tells this repository from others, by whatever name. `None` until
    /// there has been a snapshot in it.
    pub async fn uuid(&self, max_staleness: Duration) -> Result<Option<String>> {
        self.0.catalogue.cluster_uuid(max_staleness).await
    }

    async fn read<T: Written>(&self, key: &str) -> Result<Option<T>> {
        let _turn = self.0.requests.acquire().await.map_err(Error::internal)?;
        self.storage().get(key).await?.map(|bytes| read(&bytes)).transpose()
    }

    pub(crate) async fn find_record(&self, id: &Id) -> Result<Option<Arc<Record>>> {
        if let Some(record) = self.0.records.get(id) {
            return Ok(Some(record));
        }
        let Some(record) = self.read::<Record>(&record_key(id)).await? else { return Ok(None) };
        let record = Arc::new(record);
        self.0.records.insert(id.clone(), record.clone());
        Ok(Some(record))
    }

    /// The record of a snapshot that is complete.
    pub async fn record(&self, id: &Id) -> Result<Arc<Record>> {
        self.find_record(id).await?.ok_or_else(|| damaged(Record::WHAT, "it is not there"))
    }

    pub(crate) async fn find_kept(&self, index: &Id, id: &Id) -> Result<Option<Kept>> {
        self.read(&kept_key(index, id)).await
    }

    /// An index as it was, and where its files are.
    pub async fn kept(&self, index: &IndexRecord, id: &Id) -> Result<Kept> {
        let missing =
            || damaged(&format!("the files of index [{}]", index.name), "nothing says where they are");
        self.find_kept(&index.id, id).await?.ok_or_else(missing)
    }

    /// Reads all of a file, to see what is in it. `None` if it is not there.
    pub async fn contents(&self, file: &File) -> Result<Option<Contents>> {
        let _turn = self.0.requests.acquire().await.map_err(Error::internal)?;
        self.storage().contents(&file_key(&file.from, &file.id), &self.terms().reading).await
    }

    /// What an attempt that is running, or that has failed, was to take in.
    pub async fn plan(&self, id: &Id) -> Result<Option<Plan>> {
        self.read(&plan_key(id)).await
    }

    /// How far an attempt has come, as it last said.
    pub async fn progress(&self, id: &Id) -> Result<Progress> {
        let said = self.storage().get(&alive_key(id)).await?;
        Ok(said.and_then(|said| serde_json::from_slice(&said).ok()).unwrap_or_default())
    }

    /// The attempts that have files of an index.
    pub(crate) async fn attempts_with(&self, index: &Id) -> Result<Vec<Id>> {
        let _turn = self.0.requests.acquire().await.map_err(Error::internal)?;
        let found = self.storage().list(&format!("indexes/{index}"), None).await?;
        Ok(found.iter().filter_map(|object| id_in(&object.path)).collect())
    }

    /// When each of those who work on something last gave a sign.
    pub(crate) async fn signs(&self) -> Result<BTreeMap<Id, u64>> {
        let found = self.storage().list("alive", None).await?;
        Ok(found.iter().filter_map(|o| Some((id_in(&o.path)?, o.modified_at_ms))).collect())
    }

    /// Does something for each of many, a few at a time.
    pub(crate) fn for_each<T, F>(items: impl IntoIterator<Item = F>) -> TryCollect<AtOnce<F>, Vec<T>>
    where
        F: Future<Output = Result<T>>,
    {
        at_once(items, AT_ONCE).try_collect()
    }
}
