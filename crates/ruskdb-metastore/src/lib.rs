//! The manifest: which splits make up each index.
//!
//! Each version is a new object written with put-if-absent, so concurrent
//! writers cannot both commit the same version. There is no other metadata
//! store: the highest-numbered manifest object is the truth.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::RwLock;
use ruskdb_common::{Error, IndexConfig, Result};
use ruskdb_storage::Storage;
use serde::{Deserialize, Serialize};

const MAX_COMMIT_ATTEMPTS: usize = 32;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitMeta {
    pub id: String,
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
}

impl SplitMeta {
    /// Whether every document in this split is known to hold at most one
    /// value of `field`.
    pub fn is_single_valued(&self, field: &str) -> bool {
        self.multi_valued_fields.as_ref().is_some_and(|multi| !multi.iter().any(|f| f == field))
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u64,
    pub config: IndexConfig,
    pub splits: Vec<SplitMeta>,
    #[serde(default)]
    pub retired: Vec<RetiredSplit>,
}

impl Manifest {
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
    format!("indexes/{index}/splits/{split_id}.split")
}

fn manifest_prefix(index: &str) -> String {
    format!("indexes/{index}/manifest")
}

fn manifest_key(index: &str, version: u64) -> String {
    format!("indexes/{index}/manifest/{version:020}.json")
}

struct Cached {
    manifest: Arc<Manifest>,
    checked_at: Instant,
}

#[derive(Clone)]
pub struct Metastore {
    storage: Storage,
    cache: Arc<RwLock<HashMap<String, Cached>>>,
}

impl Metastore {
    pub fn new(storage: Storage) -> Self {
        Self { storage, cache: Arc::default() }
    }

    pub async fn create_index(&self, config: IndexConfig) -> Result<Arc<Manifest>> {
        config.validate()?;
        let name = config.name.clone();
        // An index exists if it has any manifest version, not just version 1.
        if !self.storage.list(&manifest_prefix(&name), None).await?.is_empty() {
            return Err(Error::AlreadyExists(format!("index [{name}]")));
        }
        let manifest = Manifest { version: 1, config, splits: Vec::new(), retired: Vec::new() };
        if !self.write(&manifest).await? {
            return Err(Error::AlreadyExists(format!("index [{name}]")));
        }
        Ok(self.remember(manifest))
    }

    /// The manifest, at most `max_staleness` old. A node always sees its own
    /// commits immediately because committing updates the cache.
    pub async fn manifest(&self, index: &str, max_staleness: Duration) -> Result<Arc<Manifest>> {
        if let Some(c) = self.cache.read().get(index)
            && c.checked_at.elapsed() <= max_staleness
        {
            return Ok(c.manifest.clone());
        }
        self.refresh(index).await
    }

    /// Reads the latest manifest from the bucket.
    pub async fn refresh(&self, index: &str) -> Result<Arc<Manifest>> {
        let known = self.cache.read().get(index).map(|c| c.manifest.clone());
        // Fast path: probe for the next version with a GET. A miss means we
        // are current. LIST costs 12x a GET on R2, so it is kept for cold
        // starts and for catching up after falling behind.
        if let Some(manifest) = &known
            && self.storage.get(&manifest_key(index, manifest.version + 1)).await?.is_none()
        {
            if let Some(c) = self.cache.write().get_mut(index) {
                c.checked_at = Instant::now();
            }
            return Ok(manifest.clone());
        }
        // Only ask for versions newer than the one we hold.
        let after = known.as_ref().map(|m| manifest_key(index, m.version));
        let listed = self.storage.list(&manifest_prefix(index), after.as_deref()).await?;
        let Some(newest) = listed.last() else {
            return match known {
                Some(manifest) => {
                    if let Some(c) = self.cache.write().get_mut(index) {
                        c.checked_at = Instant::now();
                    }
                    Ok(manifest)
                }
                None => Err(Error::NotFound(format!("index [{index}]"))),
            };
        };
        let bytes = self
            .storage
            .get(&newest.path)
            .await?
            .ok_or_else(|| Error::NotFound(format!("index [{index}]")))?;
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Internal(format!("corrupt manifest {}: {e}", newest.path)))?;
        Ok(self.remember(manifest))
    }

    /// Applies `edit` to the latest manifest and publishes the result as the
    /// next version, retrying from a fresh read when another writer wins.
    pub async fn commit<F>(&self, index: &str, mut edit: F) -> Result<Arc<Manifest>>
    where
        F: FnMut(&mut Manifest) -> Result<()>,
    {
        let mut base = self.manifest(index, Duration::MAX).await?;
        for _ in 0..MAX_COMMIT_ATTEMPTS {
            let mut next = (*base).clone();
            edit(&mut next)?;
            next.version = base.version + 1;
            if self.write(&next).await? {
                return Ok(self.remember(next));
            }
            base = self.refresh(index).await?;
        }
        Err(Error::Conflict(format!("index [{index}]: lost {MAX_COMMIT_ATTEMPTS} commit races in a row")))
    }

    pub async fn delete_index(&self, index: &str) -> Result<()> {
        let objects = self.storage.list(&format!("indexes/{index}"), None).await?;
        if objects.is_empty() {
            return Err(Error::NotFound(format!("index [{index}]")));
        }
        // Manifests go first, newest last, so a reader never finds a manifest
        // pointing at splits that are already gone... then the splits.
        let (manifests, rest): (Vec<_>, Vec<_>) = objects.iter().partition(|o| o.path.contains("/manifest/"));
        for object in manifests.iter().rev().chain(rest.iter()) {
            self.storage.delete(&object.path).await?;
        }
        self.cache.write().remove(index);
        Ok(())
    }

    pub async fn list_indexes(&self) -> Result<Vec<String>> {
        let mut names = self.storage.list_dirs("indexes").await?;
        names.sort();
        Ok(names)
    }

    async fn write(&self, manifest: &Manifest) -> Result<bool> {
        let body = serde_json::to_vec(manifest).map_err(Error::internal)?;
        self.storage
            .put_if_absent(&manifest_key(&manifest.config.name, manifest.version), Bytes::from(body))
            .await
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
    use ruskdb_common::Mapping;
    use ruskdb_storage::StorageOptions;

    fn config(name: &str) -> IndexConfig {
        IndexConfig { name: name.into(), mapping: Mapping::default(), timestamp_field: None }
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
    async fn delete_index_removes_everything() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let store = Metastore::new(storage.clone());
        store.create_index(config("logs")).await.unwrap();
        store.delete_index("logs").await.unwrap();
        assert!(storage.list("indexes", None).await.unwrap().is_empty());
        assert!(matches!(store.manifest("logs", Duration::ZERO).await, Err(Error::NotFound(_))));
        store.create_index(config("logs")).await.unwrap();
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
        assert!(matches!(store.create_index(config("Bad Name")).await, Err(Error::InvalidRequest(_))));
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
