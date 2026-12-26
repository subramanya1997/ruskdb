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
use ruskdb_storage::{Contents, ObjectInfo, Pace, Storage};
use tokio::sync::{OnceCell, Semaphore, watch};

use crate::catalogue::Catalogue;
use crate::neighbours::Place;
use crate::record::{File, Found, IndexRecord, Kept, Plan, Record, Written, damaged, read};
use crate::{Id, Progress};

/// Requests that one node has going for a repository at once, and files that
/// it reads or copies as a whole.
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
    place: Place,
    pub terms: Terms,
    catalogue: Registry,
    is_verified: OnceCell<()>,
    records: moka::sync::Cache<Id, Arc<Record>>,
    /// What this node is making, and how to end that.
    pub making: Mutex<HashMap<Id, watch::Sender<Option<String>>>>,
    requests: Semaphore,
    /// Of files only, as those may take long: nobody who asks for something
    /// small is to wait for them.
    pub transfers: Semaphore,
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

/// What an attempt has written, by its key. Whatever has any other key is not
/// of a repository, and stays as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Key {
    Record(Id),
    Kept {
        index: Id,
        by: Id,
    },
    File {
        from: Id,
        file: Id,
    },
    Plan(Id),
    Alive(Id),
    /// From [trying](Repository::verify) the store.
    Tried(Id),
}

impl Key {
    /// Where they are.
    pub const FOLDERS: [&str; 6] = ["snapshots", "indexes", "files", "plans", "alive", "verify"];

    pub fn read(key: &str) -> Option<Self> {
        let id = |text: &str| Id::read(text).filter(Id::is_of_attempt);
        let named = |text: &str| id(text.strip_suffix(".json")?);
        let parts: Vec<&str> = key.splitn(4, '/').collect();
        match parts[..] {
            ["snapshots", by] => named(by).map(Self::Record),
            ["indexes", index, by] => {
                let index = Id::read(index).filter(Id::is_of_index)?;
                Some(Self::Kept { index, by: named(by)? })
            }
            ["files", from, file] => Some(Self::File { from: id(from)?, file: Id::read(file)? }),
            ["plans", by] => named(by).map(Self::Plan),
            ["alive", by] => id(by).map(Self::Alive),
            ["verify", by, "one" | "many"] => id(by).map(Self::Tried),
            _ => None,
        }
    }

    /// The attempt that has written it.
    pub fn by(&self) -> &Id {
        match self {
            Self::Record(by) | Self::Plan(by) | Self::Alive(by) | Self::Tried(by) => by,
            Self::Kept { by, .. } | Self::File { from: by, .. } => by,
        }
    }
}

pub(crate) type AtOnce<F> = BufferUnordered<Iter<std::vec::IntoIter<F>>>;

/// Runs so many of these at a time. They are listed first: the compiler does
/// not see that a task may hold on to whatever makes them.
pub(crate) fn at_once<F: Future>(items: impl IntoIterator<Item = F>, most: usize) -> AtOnce<F> {
    futures::stream::iter(items.into_iter().collect::<Vec<F>>()).buffer_unordered(most)
}

impl Repository {
    pub fn new(name: &str, place: impl Into<Place>, terms: Terms) -> Self {
        let place = place.into();
        let storage = place.storage.clone();
        let weight = |_: &Id, record: &Arc<Record>| {
            u32::try_from(1000 + 300 * (record.indexes.len() + record.around.streams.len()))
                .unwrap_or(u32::MAX)
        };
        Self(Arc::new(Inner {
            name: name.to_string(),
            catalogue: Registry::watchful(storage.clone()),
            storage,
            place,
            terms,
            is_verified: OnceCell::new(),
            records: moka::sync::Cache::builder().max_capacity(REMEMBERED).weigher(weight).build(),
            making: Mutex::default(),
            requests: Semaphore::new(AT_ONCE),
            transfers: Semaphore::new(AT_ONCE),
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

    /// Finds out whether snapshots can be kept here. Nothing else may be here
    /// that this repository and somebody else would take for theirs, and a
    /// store that overwrites what it was asked not to overwrite could lose
    /// any snapshot.
    pub async fn verify(&self) -> Result<()> {
        self.try_out(false).await
    }

    async fn try_out(&self, may_be_within: bool) -> Result<()> {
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
        match self.0.place.check(may_be_within).await {
            Err(Error::InvalidRequest(why)) => return Err(unusable(&why)),
            checked => checked.map_err(|e| unusable(&e.to_string()))?,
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

    /// Whether anybody has ever written a catalogue here.
    pub(crate) async fn has_catalogue(&self) -> Result<bool> {
        Ok(self.0.catalogue.version(Duration::ZERO).await? > 0)
    }

    /// Has to come before anything is written or deleted: the repository may
    /// have been registered without asking for it, or by an older version.
    pub(crate) async fn verify_once(&self) -> Result<()> {
        self.0.is_verified.get_or_try_init(|| self.try_out(true)).await.map(|_| ())
    }

    pub(crate) async fn change<T>(&self, edit: impl FnMut(&mut Catalogue) -> Result<T>) -> Result<T> {
        self.check_writable("write to")?;
        self.verify_once().await?;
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

    async fn read<T: Written>(&self, key: &str) -> Result<Found<T>> {
        let _turn = self.0.requests.acquire().await.map_err(Error::internal)?;
        self.storage().get(key).await?.map_or(Ok(Found::Missing), |bytes| read(&bytes))
    }

    pub(crate) async fn find_record(&self, id: &Id) -> Result<Found<Arc<Record>>> {
        if let Some(record) = self.0.records.get(id) {
            return Ok(Found::There(record));
        }
        let record = match self.read::<Record>(&record_key(id)).await? {
            Found::There(record) => Arc::new(record),
            Found::Missing => return Ok(Found::Missing),
            Found::Damaged(why) => return Ok(Found::Damaged(why)),
        };
        self.0.records.insert(id.clone(), record.clone());
        Ok(Found::There(record))
    }

    /// The record of a snapshot that is complete.
    pub async fn record(&self, id: &Id) -> Result<Arc<Record>> {
        self.find_record(id).await?.whole()?.ok_or_else(|| damaged(Record::WHAT, "it is not there"))
    }

    pub(crate) async fn find_kept(&self, index: &Id, id: &Id) -> Result<Found<Kept>> {
        self.read(&kept_key(index, id)).await
    }

    /// An index as it was, and where its files are.
    pub async fn kept(&self, index: &IndexRecord, id: &Id) -> Result<Kept> {
        let missing =
            || damaged(&format!("the files of index [{}]", index.name), "nothing says where they are");
        self.find_kept(&index.id, id).await?.whole()?.ok_or_else(missing)
    }

    /// Reads all of a file, to see what is in it. `None` if it is not there.
    pub async fn contents(&self, file: &File) -> Result<Option<Contents>> {
        let _turn = self.0.transfers.acquire().await.map_err(Error::internal)?;
        self.storage().contents(&file_key(&file.from, &file.id), &self.terms().reading).await
    }

    /// What an attempt that is running, or that has failed, was to take in.
    pub async fn plan(&self, id: &Id) -> Result<Option<Plan>> {
        self.read(&plan_key(id)).await?.whole()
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
        Ok(found.iter().filter_map(|object| Some(Key::read(&object.path)?.by().clone())).collect())
    }

    /// The files that an attempt has copied and that are there, with their
    /// sizes.
    pub(crate) async fn files_of(&self, from: &Id) -> Result<HashMap<Id, u64>> {
        let _turn = self.0.requests.acquire().await.map_err(Error::internal)?;
        let found = self.storage().list(&format!("files/{from}"), None).await?;
        let file = |object: ObjectInfo| match Key::read(&object.path)? {
            Key::File { file, .. } => Some((file, object.size)),
            _ => None,
        };
        Ok(found.into_iter().filter_map(file).collect())
    }

    /// When each of those who work on something last gave a sign.
    pub(crate) async fn signs(&self) -> Result<BTreeMap<Id, u64>> {
        let found = self.storage().list("alive", None).await?;
        Ok(found.iter().filter_map(|o| Some((Key::read(&o.path)?.by().clone(), o.modified_at_ms))).collect())
    }

    /// Does something for each of many, a few at a time.
    pub(crate) fn for_each<T, F>(items: impl IntoIterator<Item = F>) -> TryCollect<AtOnce<F>, Vec<T>>
    where
        F: Future<Output = Result<T>>,
    {
        at_once(items, AT_ONCE).try_collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_attempts_write_is_theirs() {
        let (s, index) = (Id::new(), Id::read("AZTZ3mLeHTyeYqOyAgT-_w").unwrap());
        let own = [
            record_key(&s),
            kept_key(&index, &s),
            kept_key(&Id::of_synonyms(), &s),
            file_key(&s, &index),
            plan_key(&s),
            alive_key(&s),
            format!("verify/{s}/one"),
        ];
        for key in &own {
            assert_eq!(Key::read(key).unwrap().by(), &s, "{key}");
            // Nor are those of a repository or a cluster further down.
            for folder in Key::FOLDERS.iter().map(|folder| folder.to_string()).chain(own.clone()) {
                assert_eq!(Key::read(&format!("{folder}/{key}")), None, "{folder}/{key}");
            }
        }
        for key in [
            "snapshots/2026/db-dump",
            "snapshots/2026-12-01.json",
            "snapshots/dump.sql",
            &format!("snapshots/{s}"),
            &format!("snapshots/{s}.json.bak"),
            &format!("snapshots/{}.json", s.as_str().to_uppercase()),
            &format!("alive/{s}.json"),
            &format!("files/{s}"),
            &format!("files/2026/{s}"),
            &format!("verify/{s}/three"),
            "indexes/logs/manifest/00000000000000000001.json",
            &format!("indexes/logs/{s}.json"),
            "system/registry/00000000000000000001.json",
            "clock",
            "",
        ] {
            assert_eq!(Key::read(key), None, "{key}");
        }
    }
}
