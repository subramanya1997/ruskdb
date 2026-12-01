//! One process-worth of RuskDB: storage, manifest, ingest and search.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{IndexConfig, Result};
use ruskdb_ingest::{IngestConfig, IngestService};
use ruskdb_metastore::{Manifest, Metastore};
use ruskdb_search::{SearchConfig, SearchService};
use ruskdb_split::SplitCache;
use ruskdb_storage::{Storage, StorageOptions};

use crate::auth::KeyStore;

#[derive(Debug, Clone)]
pub struct NodeConfig {
    /// Where the data lives: `s3://`, `r2://`, `file://`, a path, or `memory://`.
    pub storage_uri: String,
    pub storage: StorageOptions,
    pub ingest: IngestConfig,
    pub search: SearchConfig,
    /// Searches slower than this are logged at warn level.
    pub slow_query: Duration,
    /// Requires API keys. This secret is the root admin key; further keys
    /// are created through the API and stored in the bucket.
    pub admin_key: Option<String>,
    /// Local disk for split copies, read through memory mapping. Zero
    /// disables it. Kept under the scratch directory unless
    /// `split_cache_dir` says otherwise.
    pub split_cache_bytes: u64,
    pub split_cache_dir: Option<PathBuf>,
    /// Memory for whole search responses, reused while the indexes they
    /// came from have not changed. Zero disables it.
    pub result_cache_bytes: u64,
}

impl NodeConfig {
    pub fn new(storage_uri: impl Into<String>) -> Self {
        Self {
            storage_uri: storage_uri.into(),
            storage: StorageOptions::default(),
            ingest: IngestConfig::default(),
            search: SearchConfig::default(),
            slow_query: Duration::from_secs(1),
            admin_key: None,
            split_cache_bytes: 0,
            split_cache_dir: None,
            result_cache_bytes: 0,
        }
    }

    /// Everything in memory, scratch files in a fresh temp directory.
    pub fn in_memory(scratch: impl Into<PathBuf>) -> Self {
        let mut config = Self::new("memory://");
        config.ingest.data_dir = scratch.into();
        config
    }
}

#[derive(Clone)]
pub struct Node {
    pub storage: Storage,
    pub metastore: Metastore,
    pub ingest: IngestService,
    pub search: SearchService,
    /// `None` when the node runs without authentication.
    pub auth: Option<Arc<KeyStore>>,
    pub config: Arc<NodeConfig>,
    /// Finished search responses by (indexes, their versions, request).
    pub results: Option<ResultCache>,
}

/// Serialized search responses. A split never changes and every write
/// publishes a new manifest version, so a response is right for exactly as
/// long as the versions of the indexes it searched stand; the versions are
/// part of the key, and stale entries simply stop being asked for.
pub type ResultCache = moka::sync::Cache<(String, String, bytes::Bytes), bytes::Bytes>;

impl Node {
    pub fn open(mut config: NodeConfig) -> Result<Self> {
        if config.split_cache_bytes > 0 {
            let dir = match &config.split_cache_dir {
                Some(dir) => dir.clone(),
                None => config.ingest.data_dir.join("split-cache"),
            };
            let cache = SplitCache::open(dir, config.split_cache_bytes)?;
            config.ingest.split_cache = Some(cache.clone());
            config.search.split_cache = Some(cache);
        }
        let storage = Storage::from_uri(&config.storage_uri, config.storage.clone())?;
        let metastore = Metastore::new(storage.clone());
        let ingest = IngestService::new(storage.clone(), metastore.clone(), config.ingest.clone());
        let search = SearchService::new(storage.clone(), metastore.clone(), config.search.clone());
        let auth = config.admin_key.as_deref().map(|key| Arc::new(KeyStore::new(storage.clone(), key)));
        let results = (config.result_cache_bytes > 0).then(|| {
            moka::sync::Cache::builder()
                .max_capacity(config.result_cache_bytes)
                .weigher(|key: &(String, String, bytes::Bytes), value: &bytes::Bytes| {
                    (key.0.len() + key.1.len() + key.2.len() + value.len() + 64).min(u32::MAX as usize) as u32
                })
                .build()
        });
        Ok(Self { storage, metastore, ingest, search, auth, config: Arc::new(config), results })
    }

    pub async fn create_index(&self, config: IndexConfig) -> Result<Arc<Manifest>> {
        // Builds every analyzer, so a bad definition is refused now rather
        // than when the first document arrives.
        ruskdb_split::DocMapper::new(&config)?;
        let manifest = self.metastore.create_index(config).await?;
        tracing::info!(index = %manifest.config.name, "index created");
        Ok(manifest)
    }

    pub async fn delete_index(&self, index: &str) -> Result<()> {
        // Stop writers first so nothing publishes into a deleted index.
        self.ingest.close_index(index).await;
        self.metastore.delete_index(index).await?;
        self.search.forget_index(index);
        tracing::info!(index, "index deleted");
        Ok(())
    }

    /// The current manifest, read fresh from the bucket.
    pub async fn manifest(&self, index: &str) -> Result<Arc<Manifest>> {
        self.metastore.manifest(index, self.config.search.manifest_staleness).await
    }

    /// Flushes pending writes. Call before the process exits.
    pub async fn shutdown(&self) {
        self.ingest.shutdown().await;
    }
}
