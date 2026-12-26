//! The manifest: which splits make up each index.
//!
//! Each version is a new object written with put-if-absent, so concurrent
//! writers cannot both commit the same version. There is no other metadata
//! store: the highest-numbered manifest object is the truth.
//!
//! Deleting an index is a version too: a manifest marked `deleted`. Creating
//! an index of that name again continues from there under a new `uuid`. So a
//! name and version always mean the same data, and a writer or another node
//! still working with the old index loses the race for the next version
//! instead of writing into the new one.
//!
//! A manifest whose splits have deleted documents is written in a form that
//! versions of RuskDB from before there were any cannot read. They would
//! otherwise search those documents and, on their next write, bring them
//! back for good.
//!
//! What belongs to no single index is in the [`registry`], such as their
//! [`aliases`]. [`names`] finds out which indexes a request means.

pub mod aliases;
mod blocks;
mod clone;
pub mod names;
mod pins;
pub mod registry;
pub mod streams;
pub mod synonyms;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use bytes::Bytes;
use futures::StreamExt;
use parking_lot::RwLock;
use ruskdb_common::{Error, IndexConfig, Result, index_folder, index_in_folder, validate_index_name};
use ruskdb_storage::{ObjectInfo, Storage};
use serde::{Deserialize, Serialize};

pub use aliases::{Alias, Aliases};
pub use blocks::Access;
pub use names::{Expand, Target};
pub use pins::{Pin, SKEW_MS, end_of_pin, holder_for_snapshot};
pub use registry::{Registry, Section};
pub use streams::{
    Backing, Expired, Expiry, FailureOptions, Failures, Lifecycle, Own, Round, Row, Stream, Streams,
};
pub use synonyms::{SynonymSet, SynonymSets};

pub const MAX_COMMIT_ATTEMPTS: usize = 32;

/// Refreshing normally asks only whether the next version exists, and
/// committing builds on the version last seen. After this long without
/// looking neither is safe: the index may have been deleted and the versions
/// up to that point purged, so it is looked up afresh instead. Must be shorter
/// than the grace period given to [`Metastore::purge`].
const KNOWN_FOR: Duration = Duration::from_secs(120);

/// What becomes of an index that is to be deleted while a snapshot is being
/// made of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhileCopied {
    /// It stays, and whoever wants to delete it is told why.
    Refuse,
    /// It is gone at once, and its files as soon as the snapshot is done: for
    /// whoever cannot take back any more what depends on that.
    GoOn,
}

/// How often a look is taken whether a snapshot of a deleted index is done, so
/// that its files can be removed, and for how long. After that the next
/// [`Metastore::purge`] has to do it.
const COPIES_LOOKED_AT: Duration = Duration::from_secs(5);
const COPIED_WITHIN: Duration = Duration::from_secs(3600);

/// The newest manifest format, see [`encode`].
const FORMAT: u32 = 2;

/// How long "there is no such index" is believed.
const ABSENCE_TRUSTED_FOR: Duration = Duration::from_secs(1);

/// Documents of a split that are no longer part of the index, because a
/// newer document with the same `_id` replaced them. The split object itself
/// never changes; the list is an object of its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeletesMeta {
    /// Names the object: a split gets a new list whenever more is deleted.
    pub id: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitMeta {
    pub id: String,
    /// Documents that are part of the index: those in the split less the
    /// deleted ones.
    pub num_docs: u64,
    pub size_bytes: u64,
    /// Where the footer (file table and hotcache) starts, so a searcher can
    /// fetch exactly that tail in one request.
    pub footer_offset: u64,
    /// Min and max of the index's timestamp field, in microseconds.
    #[serde(default)]
    pub time_range: Option<(i64, i64)>,
    /// Fields that hold more than one value in some document of this split.
    /// `None` means not recorded (splits written before this was tracked),
    /// which has to be treated as "any field might".
    #[serde(default)]
    pub multi_valued_fields: Option<Vec<String>>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletes: Option<DeletesMeta>,
    /// The sequence number of the first operation of the commit that wrote
    /// this split. For a merged one the split itself has them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub first_seq_no: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions: Option<VersionsMeta>,
    /// How many of its documents, deleted ones included, have a vector in
    /// each field that is for vectors.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vectors: BTreeMap<String, u64>,
    /// Of the whole file. Splits from before this was recorded have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crc32: Option<u32>,
    /// Bytes of each field of suggestions, which are part of the size.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub suggested_bytes: BTreeMap<String, u64>,
}

/// Which documents of a split have another version than 1, by their place
/// among the operations of the commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionsMeta {
    /// Runs of neighbours with the same: (first, how many, version).
    Few(Vec<(u64, u64, u64)>),
    /// The same in an object of its own, kept with the lists of deleted
    /// documents.
    Listed(String),
}

/// Remembers that a document was deleted, so that one written soon after,
/// under the same `_id`, continues its versions, and so that a write which
/// comes late is recognised by the lower version it has.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tombstone {
    pub id: String,
    /// Of the deletion.
    pub version: u64,
    pub at_ms: u64,
}

/// How long a deletion is remembered.
const REMEMBERED_FOR: Duration = Duration::from_secs(60);

/// Room for remembered deletions in a manifest, which is written anew with
/// every commit. When it is used up the oldest are forgotten early.
const TOMBSTONE_BYTES: usize = 32 << 10;

impl SplitMeta {
    /// Whether every document in this split is known to hold at most one
    /// value of `field`.
    pub fn is_single_valued(&self, field: &str) -> bool {
        self.multi_valued_fields.as_ref().is_some_and(|multi| !multi.iter().any(|f| f == field))
    }

    /// Identifies what a reader of this split sees: the split, and which of
    /// its documents are deleted.
    pub fn view(&self) -> String {
        match &self.deletes {
            None => self.id.clone(),
            Some(deletes) => format!("{}@{}", self.id, deletes.id),
        }
    }

    /// The objects kept beside this split: which of its documents are
    /// deleted, and which versions they have.
    pub fn lists(&self) -> impl Iterator<Item = &String> {
        let versions = self.versions.as_ref().and_then(|versions| match versions {
            VersionsMeta::Listed(id) => Some(id),
            VersionsMeta::Few(_) => None,
        });
        self.deletes.iter().map(|deletes| &deletes.id).chain(versions)
    }
}

/// A split removed from the live set (merged away) whose object still exists.
/// Searches that started before the removal may still be reading it, so the
/// object is only deleted after a grace period.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetiredSplit {
    pub id: String,
    pub retired_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u64,
    pub config: IndexConfig,
    #[serde(alias = "live_splits")]
    pub splits: Vec<SplitMeta>,
    #[serde(default)]
    pub retired: Vec<RetiredSplit>,
    /// Lists of deleted documents that have been superseded, kept for the
    /// same reason. Ids are as in [`DeletesMeta`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_deletes: Vec<RetiredSplit>,
    /// Different each time an index of this name is created. Empty for
    /// indexes older than this field.
    #[serde(default)]
    pub uuid: String,
    /// The index no longer exists as of this version.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deleted_at_ms: u64,
    /// The sequence number of the next operation.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub next_seq_no: u64,
    /// The latest deletions, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tombstones: Vec<Tombstone>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Format 1 is what every version reads, and is used as long as it loses
/// nothing. In format 2, needed once a split has deleted documents, the
/// splits go by another name. That is what makes older versions, which do
/// not look at `format`, refuse it.
///
/// No two results are the same: see [`Metastore::write`].
fn encode(manifest: &Manifest) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Written<'a> {
        #[serde(flatten)]
        manifest: &'a Manifest,
        written: String,
    }
    let written = Written { manifest, written: ulid::Ulid::new().to_string().to_lowercase() };
    if manifest.splits.iter().all(|s| s.deletes.is_none()) {
        return serde_json::to_vec(&written).map_err(Error::internal);
    }
    let mut value = serde_json::to_value(&written).map_err(Error::internal)?;
    if let Some(fields) = value.as_object_mut()
        && let Some(splits) = fields.remove("splits")
    {
        fields.insert("live_splits".into(), splits);
        fields.insert("format".into(), FORMAT.into());
    }
    serde_json::to_vec(&value).map_err(Error::internal)
}

/// Refuses a configuration that could be written, but not be read again:
/// JSON is only read as long as it is not nested too deeply. An index whose
/// manifest nobody can read is lost.
fn check_readable(config: &IndexConfig) -> Result<()> {
    #[derive(Deserialize)]
    struct Read {
        #[allow(dead_code)]
        config: IndexConfig,
    }
    let written = serde_json::to_vec(&serde_json::json!({ "config": config })).map_err(Error::internal)?;
    match serde_json::from_slice::<Read>(&written) {
        Ok(_) => Ok(()),
        Err(why) => Err(Error::invalid(format!("the mapping or the settings cannot be stored: {why}"))),
    }
}

fn decode(index: &str, path: &str, bytes: &[u8]) -> Result<Manifest> {
    #[derive(Deserialize)]
    struct Header {
        #[serde(default)]
        format: u32,
    }
    let corrupt = |e: serde_json::Error| Error::Internal(format!("corrupt manifest {path}: {e}"));
    let Header { format } = serde_json::from_slice(bytes).map_err(corrupt)?;
    if format > FORMAT {
        return Err(Error::Internal(format!(
            "index [{index}] was written by a newer version of RuskDB (manifest format {format}; \
             this version reads up to {FORMAT})"
        )));
    }
    let mut manifest: Manifest = serde_json::from_slice(bytes).map_err(corrupt)?;
    // Where a manifest lies decides what it is, not what it says: the two
    // differ when an index is copied by copying its folder, or a damaged
    // manifest is replaced with an earlier one.
    manifest.config.name = index.to_string();
    manifest.version = version_of(path).unwrap_or(manifest.version);
    Ok(manifest)
}

/// The version in the name of a manifest. Anything else in the folder, such as
/// a copy somebody put aside, is no manifest.
fn version_of(path: &str) -> Option<u64> {
    let version = path.rsplit('/').next()?.strip_suffix(".json")?;
    (version.len() == 20 && version.bytes().all(|b| b.is_ascii_digit())).then(|| version.parse().ok())?
}

/// The newest manifest among the objects of a folder, sorted by name.
fn newest_of(listed: &[ObjectInfo]) -> Option<(u64, &str)> {
    listed.iter().rev().find_map(|object| Some((version_of(&object.path)?, object.path.as_str())))
}

impl Manifest {
    /// What records that there is no index of this name any more.
    fn of_deleted(index: &str, version: u64) -> Self {
        Self {
            version,
            config: IndexConfig { name: index.to_string(), ..IndexConfig::default() },
            splits: Vec::new(),
            retired: Vec::new(),
            retired_deletes: Vec::new(),
            uuid: String::new(),
            deleted: true,
            deleted_at_ms: now_ms(),
            next_seq_no: 0,
            tombstones: Vec::new(),
        }
    }

    /// As it is kept in the bucket, for keeping it elsewhere.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        encode(self)
    }

    /// Reads what [`to_json`](Self::to_json) made, here or in another
    /// version of RuskDB, as the manifest of an index of this name.
    pub fn from_json(index: &str, bytes: &[u8]) -> Result<Self> {
        decode(index, "of a copy", bytes)
    }

    /// Whether an object of this id, a split or a list of deleted documents,
    /// is in use or waiting to be removed.
    pub fn refers_to(&self, id: &str) -> bool {
        self.splits.iter().any(|s| s.id == id || s.lists().any(|list| list == id))
            || self.retired.iter().chain(&self.retired_deletes).any(|r| r.id == id)
    }

    /// Has `count` operations take the next sequence numbers. Returns the
    /// first of them.
    pub fn take_seq_nos(&mut self, count: u64) -> u64 {
        // Documents from before there were numbers count as having 0.
        let first = if self.splits.is_empty() { self.next_seq_no } else { self.next_seq_no.max(1) };
        self.next_seq_no = first + count;
        first
    }

    /// The version of the deletion of a document that is remembered.
    pub fn deleted_version(&self, id: &str) -> Option<u64> {
        let since = now_ms().saturating_sub(REMEMBERED_FOR.as_millis() as u64);
        self.tombstones.iter().rev().find(|t| t.id == id && t.at_ms >= since).map(|t| t.version)
    }

    /// Remembers deletions, given with their versions, and forgets those of
    /// documents that have been `written` again and those too long ago.
    pub fn remember_deleted(&mut self, deleted: Vec<(String, u64)>, written: impl Fn(&str) -> bool) {
        if self.tombstones.is_empty() && deleted.is_empty() {
            return;
        }
        let at_ms = now_ms();
        let since = at_ms.saturating_sub(REMEMBERED_FOR.as_millis() as u64);
        let again: HashSet<&str> = deleted.iter().map(|(id, _)| id.as_str()).collect();
        self.tombstones.retain(|t| t.at_ms >= since && !again.contains(&*t.id) && !written(&t.id));
        self.tombstones.extend(deleted.into_iter().map(|(id, version)| Tombstone { id, version, at_ms }));
        let mut room = TOMBSTONE_BYTES;
        let fits = |t: &&Tombstone| {
            // With the names of its members and two numbers.
            let left = room.checked_sub(t.id.len() + 72);
            room = left.unwrap_or(0);
            left.is_some()
        };
        let kept = self.tombstones.iter().rev().take_while(fits).count();
        self.tombstones.drain(..self.tombstones.len() - kept);
    }

    /// Documents still stored in splits although they have been deleted.
    pub fn num_deleted(&self) -> u64 {
        self.splits.iter().filter_map(|s| s.deletes.as_ref()).map(|d| d.count).sum()
    }

    pub fn num_docs(&self) -> u64 {
        self.splits.iter().map(|s| s.num_docs).sum()
    }
    pub fn size_bytes(&self) -> u64 {
        self.splits.iter().map(|s| s.size_bytes).sum()
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn split_key(index: &str, split_id: &str) -> String {
    format!("indexes/{}/splits/{split_id}.split", index_folder(index))
}

pub fn deletes_key(index: &str, deletes_id: &str) -> String {
    format!("indexes/{}/deletes/{deletes_id}.del", index_folder(index))
}

/// The error for losing to other writers every time.
pub fn outrun(index: &str) -> Error {
    Error::Unavailable(format!("index [{index}]: lost {MAX_COMMIT_ATTEMPTS} commit races in a row"))
}

fn missing(index: &str) -> Error {
    Error::NotFound(format!("index [{index}]"))
}

/// The id of a new index: 22 letters, digits, `-` and `_`.
fn new_uuid() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(ulid::Ulid::new().to_bytes())
}

/// A name that could not have been created names no index. Checked on every
/// path that turns a name into object keys: `/` would otherwise address
/// every index at once, and `a/manifest` a part of one.
fn known_name(index: &str) -> Result<()> {
    validate_index_name(index).map_err(|_| missing(index))
}

fn manifest_prefix(index: &str) -> String {
    format!("indexes/{}/manifest", index_folder(index))
}

fn manifest_key(index: &str, version: u64) -> String {
    format!("indexes/{}/manifest/{version:020}.json", index_folder(index))
}

struct Cached {
    manifest: Arc<Manifest>,
    checked_at: Instant,
}

#[derive(Clone)]
pub struct Metastore {
    storage: Storage,
    cache: Arc<RwLock<HashMap<String, Cached>>>,
    /// Lists of deleted documents, by id.
    deletes: moka::sync::Cache<String, Bytes>,
    /// Manifests of earlier versions, by key.
    earlier: moka::sync::Cache<String, (u32, Arc<Manifest>)>,
    /// What the nodes of a cluster know and nobody else.
    secret: Arc<tokio::sync::OnceCell<[u8; 32]>>,
    registry: Registry,
    listing: Arc<names::Listing>,
    synonyms: Arc<synonyms::Shared>,
}

/// Memory for lists of deleted documents.
const DELETES_CACHE_BYTES: u64 = 64 << 20;

/// Memory for manifests of earlier versions that searches are still at.
const EARLIER_CACHE_BYTES: u64 = 64 << 20;

impl Metastore {
    pub fn new(storage: Storage) -> Self {
        let deletes = moka::sync::Cache::builder()
            .weigher(|_, list: &Bytes| (list.len() + 64).min(u32::MAX as usize) as u32)
            .max_capacity(DELETES_CACHE_BYTES)
            .build();
        let registry = Registry::new(storage.clone());
        let earlier = moka::sync::Cache::builder()
            .weigher(|_, (weight, _): &(u32, Arc<Manifest>)| *weight)
            .max_capacity(EARLIER_CACHE_BYTES)
            .build();
        Self {
            storage,
            cache: Arc::default(),
            deletes,
            earlier,
            secret: Arc::default(),
            registry,
            listing: Arc::default(),
            synonyms: Arc::default(),
        }
    }

    /// What belongs to the whole cluster.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub async fn create_index(&self, mut config: IndexConfig) -> Result<Arc<Manifest>> {
        config.validate()?;
        config.check_shape(&config.mapping)?;
        config.settle();
        config.created_at_ms = now_ms();
        let name = config.name.clone();
        let exists = || Error::AlreadyExists(format!("index [{name}]"));
        let mut leftovers = Vec::new();
        let version = match self.newest(&name, None).await? {
            Some(manifest) if !manifest.deleted => return Err(exists()),
            Some(tombstone) => {
                // What the deletion did not get to. Nothing can tell it from
                // the new index's files later, but there are none of those
                // before the new index exists.
                leftovers = self.data_objects(&name).await?;
                tombstone.version + 1
            }
            None => 1,
        };
        let manifest = Manifest {
            version,
            config,
            splits: Vec::new(),
            retired: Vec::new(),
            retired_deletes: Vec::new(),
            uuid: new_uuid(),
            deleted: false,
            deleted_at_ms: 0,
            next_seq_no: 0,
            tombstones: Vec::new(),
        };
        check_readable(&manifest.config)?;
        // Losing the race for this version means someone else created it.
        if !self.write(&manifest).await? {
            return Err(exists());
        }
        self.clear_away(&name, version - 1, leftovers);
        // What this node knew was an earlier index. Its versions may have
        // reached higher if its folder was removed by other means.
        let mut cache = self.cache.write();
        if cache.get(&name).is_some_and(|c| c.manifest.uuid != manifest.uuid) {
            cache.remove(&name);
        }
        drop(cache);
        let manifest = self.remember(manifest);
        self.names_changed();
        Ok(manifest)
    }

    /// Removes files that nobody refers to, or that an index did which had this
    /// name up to a version. Nobody has to wait for it, but it waits for
    /// snapshots that are being made of that index.
    fn clear_away(&self, index: &str, until: u64, files: Vec<String>) {
        if files.is_empty() {
            return;
        }
        let (this, index) = (self.clone(), index.to_string());
        tokio::spawn(async move {
            let began = Instant::now();
            // If it cannot be told, somebody may still copy them.
            while this.is_copied(&index, until).await.unwrap_or(true) {
                if began.elapsed() > COPIED_WITHIN {
                    tracing::warn!(index, "files of a deleted index are left, as a snapshot is made of them");
                    return;
                }
                tokio::time::sleep(COPIES_LOOKED_AT).await;
            }
            if let Err(error) = this.storage.delete_all(files).await {
                tracing::warn!(index, %error, "could not remove files that belong to no index");
            }
        });
    }

    /// The manifest, at most `max_staleness` old. A node always sees its own
    /// commits immediately because committing updates the cache.
    pub async fn manifest(&self, index: &str, max_staleness: Duration) -> Result<Arc<Manifest>> {
        let cached = self.cache.read().get(index).and_then(|c| {
            let trusted =
                if c.manifest.deleted { max_staleness.min(ABSENCE_TRUSTED_FOR) } else { max_staleness };
            (c.checked_at.elapsed() <= trusted).then(|| c.manifest.clone())
        });
        let manifest = match cached {
            Some(manifest) => manifest,
            None => self.latest(index).await?,
        };
        if manifest.deleted { Err(missing(index)) } else { Ok(manifest) }
    }

    /// Reads the latest manifest from the bucket.
    pub async fn refresh(&self, index: &str) -> Result<Arc<Manifest>> {
        self.manifest(index, Duration::ZERO).await
    }

    /// What this node last saw of an index, without asking the bucket. A
    /// deleted index is returned with `deleted` set.
    pub fn cached(&self, index: &str) -> Option<Arc<Manifest>> {
        self.cache.read().get(index).map(|c| c.manifest.clone())
    }

    /// The newest manifest after version `after`, whatever it says.
    async fn newest(&self, index: &str, after: Option<u64>) -> Result<Option<Manifest>> {
        known_name(index)?;
        let after = after.map(|version| manifest_key(index, version));
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            let listed = self.storage.list(&manifest_prefix(index), after.as_deref()).await?;
            let Some((_, newest)) = newest_of(&listed) else { return Ok(None) };
            // Purged between the two requests: look again.
            let Some(bytes) = self.storage.get(newest).await? else { continue };
            return decode(index, newest, &bytes).map(Some);
        }
        Err(Error::Storage(format!("manifests of index [{index}] are listed but cannot be found")))
    }

    /// Asks the bucket for the latest manifest, which may be a deletion.
    async fn latest(&self, index: &str) -> Result<Arc<Manifest>> {
        known_name(index)?;
        let known = self.cache.read().get(index).map(|c| (c.manifest.clone(), c.checked_at.elapsed()));
        let checked = |manifest: Arc<Manifest>| {
            if let Some(c) = self.cache.write().get_mut(index) {
                c.checked_at = Instant::now();
            }
            manifest
        };
        // Fast path: probe for the next version with a GET. A miss means we
        // are current. LIST costs 12x a GET on R2, so it is kept for cold
        // starts and for catching up after falling behind.
        if let Some((manifest, age)) = &known
            && *age < KNOWN_FOR
        {
            if self.storage.get(&manifest_key(index, manifest.version + 1)).await?.is_none() {
                return Ok(checked(manifest.clone()));
            }
            // Only ask for versions newer than the one we hold.
            if let Some(newer) = self.newest(index, Some(manifest.version)).await? {
                return Ok(self.remember(newer));
            }
        }
        let newest = self.newest(index, None).await?;
        // What was known may be an index long gone, with a higher version
        // than the one there now. If it changed meanwhile, it is current.
        if let Some((known, _)) = &known {
            let mut cache = self.cache.write();
            if cache.get(index).is_some_and(|c| Arc::ptr_eq(&c.manifest, known)) {
                cache.remove(index);
            }
        }
        newest.map(|manifest| self.remember(manifest)).ok_or_else(|| missing(index))
    }

    /// Publishes `next` as the version after `base`. `None` if another
    /// writer took that version first: build on the latest and try again.
    pub async fn try_commit(&self, base: &Manifest, mut next: Manifest) -> Result<Option<Arc<Manifest>>> {
        next.version = base.version + 1;
        if next.config != base.config {
            check_readable(&next.config)?;
        }
        Ok(self.write(&next).await?.then(|| self.remember(next)))
    }

    /// Applies `edit` to the latest manifest and publishes the result as the
    /// next version, retrying from a fresh read when another writer wins.
    pub async fn commit<F>(&self, index: &str, mut edit: F) -> Result<Arc<Manifest>>
    where
        F: FnMut(&mut Manifest) -> Result<()>,
    {
        let mut base = self.manifest(index, KNOWN_FOR).await?;
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            let mut next = (*base).clone();
            edit(&mut next)?;
            if let Some(committed) = self.try_commit(&base, next).await? {
                return Ok(committed);
            }
            base = self.refresh(index).await?;
        }
        Err(outrun(index))
    }

    /// Stores a list of deleted documents, for a split about to refer to it.
    pub async fn write_deletes(&self, index: &str, count: u64, list: Bytes) -> Result<DeletesMeta> {
        self.write_list(index, list).await.map(|id| DeletesMeta { id, count })
    }

    /// Stores what a split about to refer to it is to be read with. Returns
    /// the id it has been given.
    pub async fn write_list(&self, index: &str, list: Bytes) -> Result<String> {
        known_name(index)?;
        let id = ulid::Ulid::new().to_string().to_lowercase();
        self.storage.put(&deletes_key(index, &id), list.clone()).await?;
        self.deletes.insert(id.clone(), list);
        Ok(id)
    }

    /// Reads a list of deleted documents. Ingest, search and compaction of a
    /// node each need every list about once, so recent ones are kept, but not
    /// one that `parse` refuses: it may be damaged, and repaired later.
    pub async fn read_deletes<T>(
        &self,
        index: &str,
        meta: &DeletesMeta,
        parse: impl FnOnce(&[u8], u64) -> Result<T>,
    ) -> Result<T> {
        self.read_list(index, &meta.id, |list| parse(list, meta.count)).await
    }

    /// The same for any object stored with [`write_list`](Self::write_list).
    pub async fn read_list<T>(
        &self,
        index: &str,
        id: &str,
        parse: impl FnOnce(&[u8]) -> Result<T>,
    ) -> Result<T> {
        if let Some(list) = self.deletes.get(id) {
            return parse(&list);
        }
        let key = deletes_key(index, id);
        // Not `NotFound`, which is for an index that does not exist.
        let missing = || Error::Storage(format!("object {key} is missing"));
        let list = self.storage.get(&key).await?.ok_or_else(missing)?;
        let parsed = parse(&list)?;
        self.deletes.insert(id.to_string(), list);
        Ok(parsed)
    }

    /// The splits, lists of deleted documents and pins in an index's folder.
    async fn data_objects(&self, index: &str) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        for kind in ["splits", "deletes", "pins"] {
            let objects = self.storage.list(&format!("indexes/{}/{kind}", index_folder(index)), None).await?;
            keys.extend(objects.into_iter().map(|object| object.path));
        }
        Ok(keys)
    }

    /// The time in milliseconds by the clock of the bucket.
    pub async fn bucket_time(&self) -> Result<u64> {
        self.storage.now().await
    }

    /// When an index was last written to or changed, by the clock of the
    /// bucket.
    pub async fn last_change(&self, index: &str) -> Result<u64> {
        known_name(index)?;
        let listed = self.storage.list(&manifest_prefix(index), None).await?;
        let last = listed.iter().map(|object| object.modified_at_ms).max();
        last.ok_or_else(|| Error::NotFound(format!("index [{index}]")))
    }

    /// Deletes an index. It is gone the moment the deletion is recorded,
    /// for every node and in the face of a crash; its data is removed after,
    /// here or, should that fail, by [`purge`](Self::purge).
    pub async fn delete_index(&self, index: &str) -> Result<()> {
        self.delete_exactly(index, None, WhileCopied::Refuse).await
    }

    /// The same, but not for another index that has taken the name since, nor
    /// if somebody has blocked it, in whatever way.
    pub async fn delete_exactly(
        &self,
        index: &str,
        uuid: Option<&str>,
        while_copied: WhileCopied,
    ) -> Result<()> {
        // Listed first, so nothing of an index created under the name later
        // can be among them.
        known_name(index)?;
        if uuid.is_some() {
            // Somebody may have lifted a block meanwhile.
            self.refresh(index).await?;
        }
        let mut objects: std::collections::BTreeSet<String> =
            self.data_objects(index).await?.into_iter().collect();
        if while_copied == WhileCopied::Refuse {
            self.check_files_not_copied(index, &objects).await?;
        }
        // What was live when the deletion took effect.
        let mut last: Option<Manifest> = None;
        let recorded = self.commit(index, |m| {
            if uuid.is_some_and(|uuid| uuid != m.uuid) {
                return Err(Error::NotFound(format!("index [{index}]")));
            }
            if uuid.is_some() {
                m.check_unblocked()?;
            }
            last = Some(m.clone());
            m.splits.clear();
            m.retired.clear();
            m.retired_deletes.clear();
            m.tombstones.clear();
            m.deleted = true;
            m.deleted_at_ms = now_ms();
            Ok(())
        });
        let deleted_at = match recorded.await {
            Ok(tombstone) => tombstone.version,
            // Being unreadable must not keep an index from being deleted.
            Err(Error::Internal(reason)) if uuid.is_none() => self.delete_unreadable(index, reason).await?,
            Err(e) => return Err(e),
        };
        self.names_changed();
        // Written since the listing.
        if let Some(last) = last {
            let splits = last.splits.iter().map(|s| &s.id).chain(last.retired.iter().map(|r| &r.id));
            objects.extend(splits.map(|id| split_key(index, id)));
            let deletes = last.splits.iter().flat_map(SplitMeta::lists);
            let deletes = deletes.chain(last.retired_deletes.iter().map(|r| &r.id));
            objects.extend(deletes.map(|id| deletes_key(index, id)));
        }
        let objects: Vec<String> = objects.into_iter().collect();
        // Somebody may have begun to copy it after its pins were listed. Who
        // pins it from now on finds out that it is gone.
        if self.is_copied(index, deleted_at).await.unwrap_or(true) {
            self.clear_away(index, deleted_at, objects);
        } else if let Err(error) = self.storage.delete_all(objects).await {
            tracing::warn!(index, %error, "deleted, but not all of its files could be removed yet");
        }
        Ok(())
    }

    /// Records the deletion of an index whose latest manifest is damaged, or
    /// from a newer version of RuskDB.
    async fn delete_unreadable(&self, index: &str, reason: String) -> Result<u64> {
        let listed = self.storage.list(&manifest_prefix(index), None).await?;
        let Some((newest, _)) = newest_of(&listed) else {
            return Err(Error::Internal(reason));
        };
        let tombstone = Manifest::of_deleted(index, newest + 1);
        if !self.write(&tombstone).await? {
            return Err(outrun(index));
        }
        tracing::warn!(index, reason, "deleted an index that could not be read");
        Ok(self.remember(tombstone).version)
    }

    /// Removes everything a deleted index has left in the bucket: older
    /// manifests, and files of writes and merges the deletion interrupted.
    /// Does nothing unless the index has been deleted for `grace`. Returns
    /// how many objects were removed.
    ///
    /// The record of the deletion stays for good. It is small, and the versions
    /// of the next index of this name continue from it. So neither a deletion
    /// request that is repeated late nor a second creation at the same time can
    /// hit a version that means something else by then.
    pub async fn purge(&self, index: &str, grace: Duration) -> Result<usize> {
        known_name(index)?;
        // Listed before looking at the manifest: if the index is still
        // deleted after the listing, nothing in it can belong to a new one.
        let objects = self.storage.list(&format!("indexes/{}", index_folder(index)), None).await?;
        let Some(newest) = self.newest(index, None).await? else { return Ok(0) };
        let deleted_for = Duration::from_millis(now_ms().saturating_sub(newest.deleted_at_ms));
        if !newest.deleted || deleted_for < grace {
            return Ok(0);
        }
        // Whoever pins it from now on finds out that it is gone.
        let paths = objects.iter().map(|object| object.path.as_str());
        if self.are_copied(index, newest.version, paths).await? {
            return Ok(0);
        }
        let recorded = manifest_key(index, newest.version);
        let others: Vec<String> = objects.into_iter().map(|o| o.path).filter(|p| *p != recorded).collect();
        let removed = others.len();
        self.storage.delete_all(others).await?;
        Ok(removed)
    }

    /// Live indexes this node has looked at, as far as it knows.
    pub fn known_live(&self) -> Vec<String> {
        let cache = self.cache.read();
        cache.iter().filter(|(_, c)| !c.manifest.deleted).map(|(name, _)| name.clone()).collect()
    }

    /// Names that have, or have had, an index.
    pub async fn list_names(&self) -> Result<Vec<String>> {
        let folders = self.storage.list_dirs("indexes").await?;
        let mut names: Vec<String> = folders.iter().filter_map(|folder| index_in_folder(folder)).collect();
        names.sort();
        Ok(names)
    }

    /// The indexes there are. One that cannot be read is among them: the
    /// others are none the worse for it, and whoever asks for it by name or
    /// pattern should hear about it.
    pub async fn list_indexes(&self) -> Result<Vec<String>> {
        let names = self.list_names().await?;
        let looked_up = futures::stream::iter(names)
            .map(|name| async move {
                let found = self.manifest(&name, Duration::from_secs(30)).await;
                (name, found)
            })
            .buffered(128);
        let mut live = Vec::new();
        let mut looked_up = std::pin::pin!(looked_up);
        while let Some((name, found)) = looked_up.next().await {
            match found {
                Ok(_) => live.push(name),
                // Deleted, or files without an index.
                Err(Error::NotFound(_)) => {}
                Err(Error::Internal(error)) => {
                    tracing::warn!(index = name, error, "cannot read this index");
                    live.push(name);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(live)
    }

    /// Whether `manifest` is now the one of its version.
    async fn write(&self, manifest: &Manifest) -> Result<bool> {
        let key = manifest_key(&manifest.config.name, manifest.version);
        self.write_as(&key, encode(manifest)?.into()).await
    }

    async fn write_as(&self, key: &str, body: Bytes) -> Result<bool> {
        if self.storage.put_if_absent(key, body.clone()).await? {
            return Ok(true);
        }
        // When the reply to a write is lost the request is repeated, and
        // then finds the object there: its own. That of another writer always
        // differs, even if it says the same.
        Ok(self.storage.get(key).await? == Some(body))
    }

    fn remember(&self, manifest: Manifest) -> Arc<Manifest> {
        let manifest = Arc::new(manifest);
        let mut cache = self.cache.write();
        match cache.get_mut(&manifest.config.name) {
            // Never let a slow reader replace a newer cached version.
            Some(c) if c.manifest.version > manifest.version => c.manifest.clone(),
            _ => {
                cache.insert(
                    manifest.config.name.clone(),
                    Cached { manifest: manifest.clone(), checked_at: Instant::now() },
                );
                manifest
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruskdb_storage::StorageOptions;

    fn config(name: &str) -> IndexConfig {
        IndexConfig { name: name.into(), ..IndexConfig::default() }
    }

    fn split(id: &str) -> SplitMeta {
        SplitMeta {
            id: id.into(),
            num_docs: 1,
            size_bytes: 10,
            footer_offset: 5,
            time_range: None,
            multi_valued_fields: None,
            created_at_ms: 0,
            deletes: None,
            first_seq_no: 0,
            versions: None,
            vectors: BTreeMap::new(),
            crc32: None,
            suggested_bytes: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn create_commit_reload() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let a = Metastore::new(storage.clone());
        a.create_index(config("logs")).await.unwrap();
        assert!(matches!(a.create_index(config("logs")).await, Err(Error::AlreadyExists(_))));

        a.commit("logs", |m| {
            m.splits.push(split("s1"));
            Ok(())
        })
        .await
        .unwrap();

        // A second node with a cold cache sees the same state.
        let b = Metastore::new(storage);
        let m = b.manifest("logs", Duration::ZERO).await.unwrap();
        assert_eq!((m.version, m.splits.len()), (2, 1));
        assert_eq!(b.list_indexes().await.unwrap(), ["logs"]);
        assert!(matches!(b.refresh("nope").await, Err(Error::NotFound(_))));
    }

    #[tokio::test]
    async fn concurrent_writers_never_lose_a_split() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        Metastore::new(storage.clone()).create_index(config("logs")).await.unwrap();

        // Eight independent nodes (separate caches) each add 5 splits.
        let mut tasks = Vec::new();
        for node in 0..8 {
            let store = Metastore::new(storage.clone());
            tasks.push(tokio::spawn(async move {
                for i in 0..5 {
                    let id = format!("n{node}-{i}");
                    store
                        .commit("logs", |m| {
                            m.splits.push(split(&id));
                            Ok(())
                        })
                        .await
                        .unwrap();
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let m = Metastore::new(storage).refresh("logs").await.unwrap();
        assert_eq!(m.splits.len(), 40);
        assert_eq!(m.version, 41);
    }

    #[tokio::test]
    async fn deleted_indexes_are_gone_and_come_back_as_new_ones() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let (a, b) = (Metastore::new(storage.clone()), Metastore::new(storage.clone()));
        let first = a.create_index(config("logs")).await.unwrap();
        a.commit("logs", |m| {
            m.splits.push(split("s1"));
            Ok(())
        })
        .await
        .unwrap();
        storage.put(&split_key("logs", "s1"), Bytes::from_static(b"split")).await.unwrap();
        b.refresh("logs").await.unwrap();

        a.delete_index("logs").await.unwrap();
        assert!(storage.get(&split_key("logs", "s1")).await.unwrap().is_none());
        for store in [&a, &b] {
            assert!(matches!(store.manifest("logs", Duration::ZERO).await, Err(Error::NotFound(_))));
            assert!(store.list_indexes().await.unwrap().is_empty());
        }
        assert!(matches!(a.delete_index("logs").await, Err(Error::NotFound(_))));

        // Same name, different index: the version moves on, the uuid changes.
        let second = b.create_index(config("logs")).await.unwrap();
        assert_ne!(first.uuid, second.uuid);
        assert_eq!((second.version, second.splits.len()), (4, 0));
        assert_eq!(a.refresh("logs").await.unwrap().uuid, second.uuid);
        assert_eq!(a.list_indexes().await.unwrap(), ["logs"]);
    }

    #[tokio::test]
    async fn a_writer_that_missed_the_deletion_cannot_write_into_the_new_index() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let (a, late) = (Metastore::new(storage.clone()), Metastore::new(storage));
        a.create_index(config("logs")).await.unwrap();
        let base = late.refresh("logs").await.unwrap();
        a.delete_index("logs").await.unwrap();
        a.create_index(config("logs")).await.unwrap();
        let mut next = (*base).clone();
        next.splits.push(split("late"));
        assert!(late.try_commit(&base, next).await.unwrap().is_none());
        assert!(a.refresh("logs").await.unwrap().splits.is_empty());
    }

    #[tokio::test]
    async fn purging_removes_what_a_deletion_left_and_nothing_else() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        for name in ["logs", "logs2"] {
            store.create_index(config(name)).await.unwrap();
            storage.put(&split_key(name, "stray"), Bytes::from_static(b"split")).await.unwrap();
        }
        assert_eq!(store.purge("logs", Duration::ZERO).await.unwrap(), 0, "a live index is left alone");
        store.delete_index("logs").await.unwrap();
        // A write the deletion overtook.
        storage.put(&split_key("logs", "late"), Bytes::from_static(b"split")).await.unwrap();
        assert_eq!(store.purge("logs", Duration::from_secs(60)).await.unwrap(), 0, "too soon");
        assert_eq!(store.purge("logs", Duration::ZERO).await.unwrap(), 2);
        let left = storage.list("indexes/logs", None).await.unwrap();
        assert_eq!(left.iter().map(|o| o.path.as_str()).collect::<Vec<_>>(), [manifest_key("logs", 2)]);
        assert_eq!(storage.list("indexes/logs2", None).await.unwrap().len(), 2);
        // Still known to be deleted, and still counted on from there.
        assert!(matches!(store.refresh("logs").await, Err(Error::NotFound(_))));
        // This is done for every index that there ever was.
        let before = storage.stats();
        assert_eq!(store.purge("logs", Duration::ZERO).await.unwrap(), 0);
        assert!(storage.stats().lists <= before.lists + 2, "{before:?} {:?}", storage.stats());
        assert_eq!(store.create_index(config("logs")).await.unwrap().version, 3);
        assert_eq!(store.purge("logs", Duration::ZERO).await.unwrap(), 0);
    }

    /// An index deleted and created again inherits no files, even if the
    /// deletion was cut short.
    #[tokio::test]
    async fn creating_an_index_again_clears_what_the_last_one_left() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        store.delete_index("logs").await.unwrap();
        for key in [split_key("logs", "old"), deletes_key("logs", "old")] {
            storage.put(&key, Bytes::from_static(b"x")).await.unwrap();
        }
        store.create_index(config("logs")).await.unwrap();
        storage.put(&split_key("logs", "new"), Bytes::from_static(b"x")).await.unwrap();
        for _ in 0..200 {
            if store.data_objects("logs").await.unwrap().len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(store.data_objects("logs").await.unwrap(), [split_key("logs", "new")]);
    }

    /// Someone repairs an index by copying the last good manifest over the
    /// damaged one.
    #[tokio::test]
    async fn a_manifest_restored_from_an_earlier_version_can_be_built_on() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        let good = storage.get(&manifest_key("logs", 1)).await.unwrap().unwrap();
        storage.put(&manifest_key("logs", 2), good).await.unwrap();
        assert_eq!(store.commit("logs", |_| Ok(())).await.unwrap().version, 3);
        store.delete_index("logs").await.unwrap();
        assert!(store.list_indexes().await.unwrap().is_empty());
    }

    /// Somebody who repairs an index by hand leaves copies beside the manifests.
    #[tokio::test]
    async fn other_files_among_the_manifests_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let uri = format!("file://{}", dir.path().display());
        let storage = Storage::from_uri(&uri, StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        store.commit("logs", |_| Ok(())).await.unwrap();
        let folder = dir.path().join("indexes/logs/manifest");
        let newest = "00000000000000000002.json";
        for name in ["old.json", "3.json", "v.json.bak", &format!("{newest}~"), &format!("{newest}.broken")] {
            std::fs::write(folder.join(name), b"{").unwrap();
        }
        let fresh = Metastore::new(storage.clone());
        assert_eq!(fresh.refresh("logs").await.unwrap().version, 2);
        assert_eq!(fresh.list_indexes().await.unwrap(), ["logs"]);
        assert_eq!(fresh.commit("logs", |_| Ok(())).await.unwrap().version, 3);
        fresh.delete_index("logs").await.unwrap();
        fresh.create_index(config("logs")).await.unwrap();
        // The newest one damaged, and a copy of it kept.
        let newest = fresh.refresh("logs").await.unwrap().version;
        std::fs::write(folder.join(format!("{newest:020}.json")), b"{").unwrap();
        let fresh = Metastore::new(storage);
        assert!(matches!(fresh.refresh("logs").await, Err(Error::Internal(_))));
        fresh.delete_index("logs").await.unwrap();
        assert!(fresh.list_indexes().await.unwrap().is_empty());
    }

    /// The bucket took the manifest, but its answer was lost and the request
    /// was repeated: that is a success.
    #[tokio::test]
    async fn finding_the_own_manifest_in_place_is_success() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage);
        let mut manifest = (*store.create_index(config("logs")).await.unwrap()).clone();
        manifest.version += 1;
        let key = manifest_key("logs", manifest.version);
        let body = Bytes::from(encode(&manifest).unwrap());
        assert!(store.write_as(&key, body.clone()).await.unwrap());
        assert!(store.write_as(&key, body).await.unwrap());
        // Another node with the very same change was not the one.
        assert!(!store.write(&manifest).await.unwrap());
    }

    #[tokio::test]
    async fn what_could_not_be_read_again_is_not_written() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        let nested =
            |levels: usize| (0..levels).fold(serde_json::json!(1), |inner, _| serde_json::json!([inner]));
        let mut deep = config("logs");
        deep.settings.insert("x".into(), nested(127));
        assert!(matches!(store.create_index(deep.clone()).await, Err(Error::InvalidRequest(_))));
        assert!(matches!(store.refresh("logs").await, Err(Error::NotFound(_))));
        store.create_index(config("logs")).await.unwrap();
        let edit = |manifest: &mut Manifest| {
            manifest.config.settings = deep.settings.clone();
            Ok(())
        };
        assert!(matches!(store.commit("logs", edit).await, Err(Error::InvalidRequest(_))));
        let fine = |manifest: &mut Manifest| {
            manifest.config.settings.insert("x".into(), nested(100));
            Ok(())
        };
        store.commit("logs", fine).await.unwrap();
        let fresh = Metastore::new(storage);
        assert_eq!(fresh.refresh("logs").await.unwrap().config.settings["x"], nested(100));
    }

    /// Copying the folder of an index makes an index of its own.
    #[tokio::test]
    async fn a_copied_folder_is_an_index_of_its_own() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        store
            .commit("logs", |m| {
                m.splits.push(split("s1"));
                Ok(())
            })
            .await
            .unwrap();
        storage.put(&split_key("logs", "s1"), Bytes::from_static(b"split")).await.unwrap();
        for object in storage.list("indexes/logs", None).await.unwrap() {
            let bytes = storage.get(&object.path).await.unwrap().unwrap();
            storage.put(&object.path.replace("indexes/logs/", "indexes/copy/"), bytes).await.unwrap();
        }
        assert_eq!(store.refresh("copy").await.unwrap().config.name, "copy");
        store.commit("copy", |_| Ok(())).await.unwrap();
        assert_eq!(store.refresh("logs").await.unwrap().version, 2);
        store.delete_index("copy").await.unwrap();
        assert_eq!(store.list_indexes().await.unwrap(), ["logs"]);
        assert_eq!(store.data_objects("logs").await.unwrap(), [split_key("logs", "s1")]);
        assert!(store.data_objects("copy").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_index_can_be_deleted_and_does_not_hide_the_others() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        for (name, bytes) in [("cut", &b"{\"broken"[..]), ("newer", &b"{\"format\": 9}"[..])] {
            storage.put(&manifest_key(name, 7), Bytes::from_static(bytes)).await.unwrap();
            storage.put(&split_key(name, "s"), Bytes::from_static(b"x")).await.unwrap();
        }
        assert_eq!(store.list_indexes().await.unwrap(), ["cut", "logs", "newer"]);
        for name in ["cut", "newer"] {
            assert!(matches!(store.refresh(name).await, Err(Error::Internal(_))));
            store.delete_index(name).await.unwrap();
            assert!(matches!(store.refresh(name).await, Err(Error::NotFound(_))));
            assert!(store.data_objects(name).await.unwrap().is_empty());
            assert_eq!(store.create_index(config(name)).await.unwrap().version, 9);
        }
        assert_eq!(store.list_indexes().await.unwrap(), ["cut", "logs", "newer"]);
    }

    /// Deleted by other means, versions start over at 1.
    #[tokio::test]
    async fn an_index_whose_folder_was_removed_can_be_created_again() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let a = Metastore::new(storage.clone());
        a.create_index(config("logs")).await.unwrap();
        for i in 0..5 {
            a.commit("logs", |m| {
                m.splits.push(split(&format!("s{i}")));
                Ok(())
            })
            .await
            .unwrap();
        }
        for object in storage.list("indexes/logs", None).await.unwrap() {
            storage.delete(&object.path).await.unwrap();
        }
        let created = a.create_index(config("logs")).await.unwrap();
        assert_eq!((created.version, created.deleted), (1, false));
        assert_eq!(a.refresh("logs").await.unwrap().uuid, created.uuid);
    }

    #[test]
    fn older_versions_cannot_read_manifests_they_would_misread() {
        /// What the first version requires of a manifest.
        #[derive(Debug, Deserialize)]
        struct First {
            #[allow(dead_code)]
            splits: Vec<serde_json::Value>,
        }
        let mut manifest = Manifest {
            version: 3,
            config: config("logs"),
            splits: vec![split("s1"), split("s2")],
            retired: Vec::new(),
            retired_deletes: Vec::new(),
            uuid: "u".into(),
            deleted: false,
            deleted_at_ms: 0,
            next_seq_no: 0,
            tombstones: Vec::new(),
        };
        let bytes = encode(&manifest).unwrap();
        serde_json::from_slice::<First>(&bytes).unwrap();
        assert_eq!(decode("logs", "m", &bytes).unwrap(), manifest);

        manifest.splits[1].deletes = Some(DeletesMeta { id: "d".into(), count: 4 });
        let bytes = encode(&manifest).unwrap();
        assert!(serde_json::from_slice::<First>(&bytes).unwrap_err().to_string().contains("missing field"));
        assert_eq!(decode("logs", "m", &bytes).unwrap(), manifest);

        let newer = String::from_utf8(bytes).unwrap().replace("\"format\":2", "\"format\":3");
        let error = decode("logs", "m", newer.as_bytes()).unwrap_err().to_string();
        assert!(error.contains("newer version"), "{error}");
    }

    #[tokio::test]
    async fn names_that_are_not_index_names_reach_nothing() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        for name in ["/", "", ".", "..", "logs/", "/logs", "logs/manifest", "../indexes/logs", "logs/../logs"]
        {
            assert!(matches!(store.delete_index(name).await, Err(Error::NotFound(_))), "{name:?}");
            assert!(matches!(store.refresh(name).await, Err(Error::NotFound(_))), "{name:?}");
            assert!(store.purge(name, Duration::ZERO).await.is_err(), "{name:?}");
            assert!(store.create_index(config(name)).await.is_err(), "{name:?}");
        }
        assert_eq!(store.refresh("logs").await.unwrap().version, 1);
        assert_eq!(storage.list("indexes", None).await.unwrap().len(), 1);

        // Any other name is found again under itself.
        store.create_index(config("log-中=2f")).await.unwrap();
        assert_eq!(store.list_indexes().await.unwrap(), ["log-中=2f", "logs"]);
        store.delete_index("log-中=2f").await.unwrap();
        assert_eq!(store.list_indexes().await.unwrap(), ["logs"]);
    }

    #[test]
    fn manifests_from_before_uuids_and_deletions_still_read() {
        let old = serde_json::json!({
            "version": 7, "config": config("logs"),
            "splits": [{ "id": "a", "num_docs": 3, "size_bytes": 9, "footer_offset": 4, "time_range": null,
                         "created_at_ms": 1 }],
        });
        let manifest: Manifest = serde_json::from_value(old).unwrap();
        assert_eq!((manifest.uuid.as_str(), manifest.deleted), ("", false));
        assert_eq!(manifest.splits[0].view(), "a");
    }

    #[tokio::test]
    async fn revalidation_probes_with_get_not_list() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let writer = Metastore::new(storage.clone());
        let reader = Metastore::new(storage.clone());
        writer.create_index(config("logs")).await.unwrap();
        reader.refresh("logs").await.unwrap();

        // Nothing new: one GET (a miss on the next version), no LIST.
        let before = storage.stats();
        assert_eq!(reader.manifest("logs", Duration::ZERO).await.unwrap().version, 1);
        let after = storage.stats();
        assert_eq!((after.gets - before.gets, after.lists - before.lists), (1, 0));

        // Within the staleness budget: no request at all.
        reader.manifest("logs", Duration::from_secs(60)).await.unwrap();
        assert_eq!(storage.stats().gets, after.gets);

        // Another node commits three versions; the reader catches up to the latest.
        for id in ["a", "b", "c"] {
            writer
                .commit("logs", |m| {
                    m.splits.push(split(id));
                    Ok(())
                })
                .await
                .unwrap();
        }
        let m = reader.manifest("logs", Duration::ZERO).await.unwrap();
        assert_eq!((m.version, m.splits.len()), (4, 3));
    }

    #[tokio::test]
    async fn failed_edit_publishes_nothing() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        let result = store.commit("logs", |_| Err(Error::Conflict("nope".into()))).await;
        assert!(matches!(result, Err(Error::Conflict(_))));
        assert_eq!(store.refresh("logs").await.unwrap().version, 1);
        assert_eq!(storage.list("indexes/logs/manifest", None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stale_writer_rebases_onto_newer_version() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let a = Metastore::new(storage.clone());
        let b = Metastore::new(storage);
        a.create_index(config("logs")).await.unwrap();
        b.refresh("logs").await.unwrap(); // b caches version 1
        a.commit("logs", |m| {
            m.splits.push(split("from-a"));
            Ok(())
        })
        .await
        .unwrap();
        // b still believes version 1 is current; its commit must keep a's split.
        let m = b
            .commit("logs", |m| {
                m.splits.push(split("from-b"));
                Ok(())
            })
            .await
            .unwrap();
        let ids: Vec<&str> = m.splits.iter().map(|s| s.id.as_str()).collect();
        assert_eq!((m.version, ids), (3, vec!["from-a", "from-b"]));
    }

    #[tokio::test]
    async fn invalid_config_is_rejected_before_writing() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        assert!(matches!(store.create_index(config("Bad Name")).await, Err(Error::Problem(_))));
        assert_eq!(storage.stats().puts, 0);
        assert!(store.list_indexes().await.unwrap().is_empty());
        assert!(matches!(store.delete_index("missing").await, Err(Error::NotFound(_))));
    }

    #[test]
    fn manifest_reads_older_format_without_retired() {
        let json = r#"{"version":3,"config":{"name":"logs","mapping":{"properties":{}}},"splits":[
            {"id":"s","num_docs":2,"size_bytes":9,"footer_offset":4,"created_at_ms":1}]}"#;
        let m: Manifest = serde_json::from_str(json).unwrap();
        assert!(m.retired.is_empty());
        assert_eq!(m.splits[0].time_range, None);
        // Unknown is not the same as "none": nothing may be assumed.
        assert_eq!(m.splits[0].multi_valued_fields, None);
        assert!(!m.splits[0].is_single_valued("anything"));
        let mut known = m.splits[0].clone();
        known.multi_valued_fields = Some(vec!["tags".into()]);
        assert!(known.is_single_valued("status") && !known.is_single_valued("tags"));
        assert_eq!((m.num_docs(), m.size_bytes()), (2, 9));
        assert_eq!(serde_json::from_str::<Manifest>(&serde_json::to_string(&m).unwrap()).unwrap(), m);
    }

    #[test]
    fn keys_sort_by_version() {
        assert!(manifest_key("i", 9) < manifest_key("i", 10));
        assert!(manifest_key("i", 99_999) < manifest_key("i", 100_000));
        assert_eq!(split_key("logs", "abc"), "indexes/logs/splits/abc.split");
    }
}
