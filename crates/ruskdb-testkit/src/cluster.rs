//! An in-process RuskDB with everything in memory.

use std::time::Duration;

use ruskdb_common::{IndexConfig, Result};
use ruskdb_ingest::{DocInput, IngestConfig, IngestService, ItemResult, PreparedBatch};
use ruskdb_metastore::Metastore;
use ruskdb_search::{SearchConfig, SearchRequest, SearchResponse, SearchService};
use ruskdb_storage::{Storage, StorageOptions};
use serde_json::Value;

pub struct TestCluster {
    pub storage: Storage,
    pub metastore: Metastore,
    pub ingest: IngestService,
    pub search: SearchService,
    /// Local split copies, when the cluster was built with them.
    pub split_cache: Option<std::sync::Arc<ruskdb_split::SplitCache>>,
    scratch: tempfile::TempDir,
}

impl TestCluster {
    /// Fast commits, no background compaction: tests decide when to merge.
    pub fn new() -> Self {
        Self::with(StorageOptions::default(), |_| {})
    }

    pub fn with(storage: StorageOptions, configure: impl FnOnce(&mut IngestConfig)) -> Self {
        Self::on(crate::memory_storage_with(storage), configure)
    }

    /// Like [`new`](Self::new), with local split copies of up to `max_bytes`.
    pub fn with_split_cache(max_bytes: u64) -> Self {
        let dir = tempfile::tempdir().expect("create cache dir").keep();
        let cache = ruskdb_split::SplitCache::open(dir, max_bytes).expect("open split cache");
        Self::with(StorageOptions::default(), |ingest| ingest.split_cache = Some(cache))
    }

    /// A second node over the same bucket shares data but no caches.
    pub fn on(storage: Storage, configure: impl FnOnce(&mut IngestConfig)) -> Self {
        let scratch = tempfile::tempdir().expect("create scratch dir");
        let mut ingest_config = IngestConfig {
            commit_interval: Duration::from_millis(20),
            writer_threads: 1,
            writer_memory_bytes: 32 << 20,
            data_dir: scratch.path().to_path_buf(),
            compaction: None,
            retired_grace: Duration::ZERO,
            ..IngestConfig::default()
        };
        configure(&mut ingest_config);
        // RUSKDB_TEST_SPLIT_CACHE=1 runs any test suite with local split
        // copies on, so both read paths get the same coverage.
        if ingest_config.split_cache.is_none() && std::env::var_os("RUSKDB_TEST_SPLIT_CACHE").is_some() {
            let cache = ruskdb_split::SplitCache::open(scratch.path().join("split-cache"), 1 << 30);
            ingest_config.split_cache = Some(cache.expect("open split cache"));
        }
        let metastore = Metastore::new(storage.clone());
        let split_cache = ingest_config.split_cache.clone();
        let ingest = IngestService::new(storage.clone(), metastore.clone(), ingest_config);
        let search_config = SearchConfig {
            manifest_staleness: Duration::ZERO,
            split_cache: split_cache.clone(),
            ..SearchConfig::default()
        };
        let search = SearchService::new(storage.clone(), metastore.clone(), search_config);
        Self { storage, metastore, ingest, search, split_cache, scratch }
    }

    pub fn scratch_dir(&self) -> &std::path::Path {
        self.scratch.path()
    }

    pub async fn create_index(&self, config: IndexConfig) {
        self.metastore.create_index(config).await.expect("create index");
    }

    /// Ingests raw JSON lines as one batch, producing one split.
    pub async fn ingest_lines(&self, index: &str, lines: Vec<String>) -> Result<Vec<ItemResult>> {
        let mapper = self.ingest.mapper(index).await?;
        let inputs: Vec<DocInput> =
            lines.into_iter().map(|raw| DocInput { raw, ..Default::default() }).collect();
        self.ingest.ingest(index, PreparedBatch::new(&mapper, inputs)).await
    }

    /// Ingests documents as one batch. A document's `_id` key, if present,
    /// becomes its id and is removed from the stored source.
    pub async fn ingest_docs(&self, index: &str, docs: &[Value]) -> Result<Vec<ItemResult>> {
        let mapper = self.ingest.mapper(index).await?;
        let inputs: Vec<DocInput> = docs
            .iter()
            .map(|doc| {
                let mut doc = doc.clone();
                let id = doc
                    .as_object_mut()
                    .and_then(|o| o.remove("_id"))
                    .and_then(|v| v.as_str().map(str::to_owned));
                DocInput { id, raw: doc.to_string(), ..Default::default() }
            })
            .collect();
        self.ingest.ingest(index, PreparedBatch::new(&mapper, inputs)).await
    }

    pub async fn search(&self, index: &str, body: Value) -> Result<SearchResponse> {
        self.search.search(index, &SearchRequest::from_json(&body)?).await
    }

    /// Ids of the hits for `body`, in rank order.
    pub async fn search_ids(&self, index: &str, body: Value) -> Vec<String> {
        let response = self.search(index, body).await.expect("search");
        response.hits.into_iter().map(|hit| hit.id).collect()
    }

    pub async fn num_splits(&self, index: &str) -> usize {
        self.metastore.refresh(index).await.expect("manifest").splits.len()
    }
}

impl Default for TestCluster {
    fn default() -> Self {
        Self::new()
    }
}
