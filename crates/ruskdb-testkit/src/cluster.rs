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
        let metastore = Metastore::new(storage.clone());
        let ingest = IngestService::new(storage.clone(), metastore.clone(), ingest_config);
        let search_config = SearchConfig { manifest_staleness: Duration::ZERO, ..SearchConfig::default() };
        let search = SearchService::new(storage.clone(), metastore.clone(), search_config);
        Self { storage, metastore, ingest, search, scratch }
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
        let inputs = lines.into_iter().map(|raw| DocInput { id: None, raw }).collect();
        self.ingest.ingest(index, PreparedBatch::new(&mapper, inputs)).await
    }

    /// Ingests documents as one batch. A document's `_id` key, if present,
    /// becomes its id and is removed from the stored source.
    pub async fn ingest_docs(&self, index: &str, docs: &[Value]) -> Result<Vec<ItemResult>> {
        let mapper = self.ingest.mapper(index).await?;
        let inputs = docs
            .iter()
            .map(|doc| {
                let mut doc = doc.clone();
                let id = doc
                    .as_object_mut()
                    .and_then(|o| o.remove("_id"))
                    .and_then(|v| v.as_str().map(str::to_owned));
                DocInput { id, raw: doc.to_string() }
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
