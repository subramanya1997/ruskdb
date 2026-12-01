//! The write path: group commit, split building, publishing, compaction.

mod compactor;
mod indexer;
mod merge_policy;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Metastore, SplitMeta};
use ruskdb_split::{DocMapper, SplitCache};
use ruskdb_storage::Storage;
use tantivy::TantivyDocument;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub use compactor::{MergeOptions, MergeReport, collect_garbage, merge_splits};
pub use indexer::CommitReport;
pub use merge_policy::MergePolicy;

#[derive(Debug, Clone)]
pub struct IngestConfig {
    /// Longest a document waits before its split is built. This is also the
    /// worst-case latency of an ingest request.
    pub commit_interval: Duration,
    /// Commit early once this much source JSON is pending.
    pub max_batch_bytes: usize,
    pub writer_threads: usize,
    pub writer_memory_bytes: usize,
    /// Merge each split down to one segment before uploading it. Costs
    /// indexing CPU; saves object-store requests on every cold query, which
    /// pays one chain of reads per segment.
    pub single_segment_splits: bool,
    /// Splits being built and uploaded at once, per index. Ingest continues
    /// into a new batch meanwhile; at the limit it applies backpressure.
    pub max_inflight_commits: usize,
    /// Scratch space for building splits. Holds nothing durable.
    pub data_dir: PathBuf,
    /// Merge small splits in the background after commits.
    pub compaction: Option<MergePolicy>,
    /// How long a merged-away split object outlives its removal.
    pub retired_grace: Duration,
    /// How long an index must go without a write before its small splits
    /// are merged beyond what the tiers require.
    pub quiet_before_consolidating: Duration,
    /// Local split copies shared with search. Splits built here are handed
    /// to it, so the node never downloads what it has just uploaded.
    pub split_cache: Option<Arc<SplitCache>>,
}

impl Default for IngestConfig {
    fn default() -> Self {
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(1, 8);
        Self {
            commit_interval: Duration::from_secs(1),
            max_batch_bytes: 256 << 20,
            writer_threads: threads,
            writer_memory_bytes: threads * (128 << 20),
            single_segment_splits: true,
            max_inflight_commits: 2,
            data_dir: std::env::temp_dir().join("ruskdb"),
            compaction: Some(MergePolicy::default()),
            retired_grace: Duration::from_secs(300),
            quiet_before_consolidating: Duration::from_secs(30),
            split_cache: None,
        }
    }
}

/// One document as it arrived: optional id and its JSON text.
pub struct DocInput {
    pub id: Option<String>,
    pub raw: String,
}

/// The outcome for one input document, in input order.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemResult {
    pub id: String,
    pub error: Option<String>,
}

/// Parsed, validated documents. Building this is the CPU-heavy part of
/// ingest and holds no locks, so callers should do it on a blocking thread.
pub struct PreparedBatch {
    docs: Vec<TantivyDocument>,
    source_bytes: usize,
    time_range: Option<(i64, i64)>,
    multi_valued: BTreeSet<String>,
    pub items: Vec<ItemResult>,
}

impl PreparedBatch {
    pub fn new(mapper: &DocMapper, inputs: Vec<DocInput>) -> Self {
        let mut batch = PreparedBatch {
            docs: Vec::with_capacity(inputs.len()),
            source_bytes: 0,
            time_range: None,
            multi_valued: BTreeSet::new(),
            items: Vec::with_capacity(inputs.len()),
        };
        for input in inputs {
            let id = input.id.unwrap_or_else(|| ulid::Ulid::new().to_string().to_lowercase());
            let built = serde_json::from_str::<serde_json::Value>(&input.raw)
                .map_err(|e| Error::invalid(format!("malformed JSON: {e}")))
                .and_then(|value| mapper.build_tracking(&id, &input.raw, &value, &mut batch.multi_valued));
            match built {
                Ok((doc, timestamp)) => {
                    batch.docs.push(doc);
                    batch.source_bytes += input.raw.len();
                    batch.time_range = indexer::merge_time_range(batch.time_range, timestamp.map(|t| (t, t)));
                    batch.items.push(ItemResult { id, error: None });
                }
                Err(e) => batch.items.push(ItemResult { id, error: Some(e.to_string()) }),
            }
        }
        batch
    }

    pub fn num_valid(&self) -> usize {
        self.docs.len()
    }
}

struct IndexerHandle {
    mapper: Arc<DocMapper>,
    tx: mpsc::Sender<indexer::Batch>,
    task: JoinHandle<()>,
}

struct Inner {
    storage: Storage,
    metastore: Metastore,
    config: IngestConfig,
    indexers: Mutex<HashMap<String, Arc<IndexerHandle>>>,
    commits: mpsc::UnboundedSender<CommitReport>,
    compacting: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// When a batch last arrived, on any index.
    last_ingest: Mutex<std::time::Instant>,
}

#[derive(Clone)]
pub struct IngestService {
    inner: Arc<Inner>,
}

impl IngestService {
    pub fn new(storage: Storage, metastore: Metastore, config: IngestConfig) -> Self {
        let (commits, mut commit_rx) = mpsc::unbounded_channel::<CommitReport>();
        let inner = Arc::new(Inner {
            storage,
            metastore,
            config,
            indexers: Mutex::default(),
            commits,
            compacting: Mutex::default(),
            last_ingest: Mutex::new(std::time::Instant::now() - Duration::from_secs(3600)),
        });
        // Compaction is triggered by commits and runs off the ingest path.
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(report) = commit_rx.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                let service = IngestService { inner };
                tokio::spawn(async move {
                    if let Err(error) = service.compact_if_idle(&report.index).await {
                        tracing::warn!(index = %report.index, %error, "compaction failed");
                    }
                    // If nothing more arrives for a while, tidy up what
                    // the tiers left behind.
                    tokio::time::sleep(service.inner.config.quiet_before_consolidating).await;
                    if let Err(error) = service.consolidate_if_quiet(&report.index).await {
                        tracing::warn!(index = %report.index, %error, "consolidation failed");
                    }
                });
            }
        });
        Self { inner }
    }

    /// The document mapper for `index`. Use it to build a [`PreparedBatch`].
    pub async fn mapper(&self, index: &str) -> Result<Arc<DocMapper>> {
        Ok(self.indexer(index).await?.mapper.clone())
    }

    /// Indexes a batch and returns once it is durable and searchable.
    pub async fn ingest(&self, index: &str, batch: PreparedBatch) -> Result<Vec<ItemResult>> {
        let PreparedBatch { docs, source_bytes, time_range, multi_valued, items } = batch;
        if docs.is_empty() {
            return Ok(items);
        }
        *self.inner.last_ingest.lock() = std::time::Instant::now();
        let (ack, done) = oneshot::channel();
        // Hold only a sender, and only while sending: a caller waiting for
        // its commit must not keep the indexer from being shut down, since
        // shutting down is what flushes it.
        let tx = self.indexer(index).await?.tx.clone();
        tx.send(indexer::Batch { docs, source_bytes, time_range, multi_valued, ack })
            .await
            .map_err(|_| Error::Internal(format!("indexer for [{index}] has stopped")))?;
        drop(tx);
        done.await
            .map_err(|_| Error::Internal(format!("indexer for [{index}] dropped the batch")))?
            .map_err(Error::Index)?;
        Ok(items)
    }

    async fn indexer(&self, index: &str) -> Result<Arc<IndexerHandle>> {
        if let Some(handle) = self.inner.indexers.lock().get(index) {
            return Ok(handle.clone());
        }
        let manifest = self.inner.metastore.manifest(index, Duration::from_secs(1)).await?;
        let mapper = Arc::new(DocMapper::new(&manifest.config)?);
        let mut indexers = self.inner.indexers.lock();
        if let Some(handle) = indexers.get(index) {
            return Ok(handle.clone());
        }
        let (tx, rx) = mpsc::channel(64);
        let ctx = indexer::IndexerContext {
            index: index.to_string(),
            schema: mapper.schema().clone(),
            tokenizers: mapper.tokenizers().clone(),
            settings: mapper.index_settings(),
            storage: self.inner.storage.clone(),
            metastore: self.inner.metastore.clone(),
            config: self.inner.config.clone(),
            on_commit: self.inner.commits.clone(),
        };
        let handle = Arc::new(IndexerHandle { mapper, tx, task: tokio::spawn(indexer::run(ctx, rx)) });
        indexers.insert(index.to_string(), handle.clone());
        Ok(handle)
    }

    /// Stops the indexer for `index`, after flushing what it holds. Call
    /// before deleting the index so a recreated one starts from its mapping.
    pub async fn close_index(&self, index: &str) {
        let handle = self.inner.indexers.lock().remove(index);
        if let Some(handle) = handle {
            Self::stop(handle).await;
        }
    }

    /// Flushes and stops every indexer.
    pub async fn shutdown(&self) {
        let handles: Vec<_> = self.inner.indexers.lock().drain().map(|(_, h)| h).collect();
        for handle in handles {
            Self::stop(handle).await;
        }
    }

    async fn stop(handle: Arc<IndexerHandle>) {
        // The indexer exits when the last sender is dropped. In-flight
        // `ingest` calls hold their own clone and finish first.
        let mut handle = handle;
        loop {
            match Arc::try_unwrap(handle) {
                Ok(IndexerHandle { tx, task, .. }) => {
                    drop(tx);
                    let _ = task.await;
                    return;
                }
                Err(shared) => {
                    handle = shared;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        }
    }

    /// Runs merges until the policy has nothing left to do, then deletes
    /// expired retired splits. One compaction runs per index at a time; this
    /// waits for one already in progress, so when it returns the index is
    /// settled as of the call.
    pub async fn compact(&self, index: &str) -> Result<Vec<MergeReport>> {
        let Some(policy) = self.inner.config.compaction.clone() else {
            return Ok(Vec::new());
        };
        let slot = self.compaction_slot(index);
        let _held = slot.lock().await;
        self.compact_locked(index, &policy).await
    }

    /// Merges every split of `index` that is not mature into as few as the
    /// policy's target size allows, whatever the tiers say. For an explicit
    /// request to compact.
    pub async fn force_merge(&self, index: &str) -> Result<Vec<MergeReport>> {
        let Some(policy) = self.inner.config.compaction.clone() else {
            return Ok(Vec::new());
        };
        let slot = self.compaction_slot(index);
        let _held = slot.lock().await;
        self.compact_with(index, &policy, MergePolicy::plan_all).await
    }

    /// Merges the small splits of an index nothing is being written to, so
    /// searches pay for fewer of them. Does nothing while documents are
    /// arriving or a compaction is running.
    pub async fn consolidate_if_quiet(&self, index: &str) -> Result<()> {
        let Some(policy) = self.inner.config.compaction.clone() else {
            return Ok(());
        };
        if self.inner.last_ingest.lock().elapsed() < self.inner.config.quiet_before_consolidating {
            return Ok(());
        }
        let slot = self.compaction_slot(index);
        let Ok(_held) = slot.try_lock() else { return Ok(()) };
        self.compact_with(index, &policy, MergePolicy::plan_quiet).await.map(|_| ())
    }

    /// Like [`compact`](Self::compact), but does nothing if a compaction is
    /// already running: that run will see the same manifest.
    async fn compact_if_idle(&self, index: &str) -> Result<()> {
        let Some(policy) = self.inner.config.compaction.clone() else {
            return Ok(());
        };
        let slot = self.compaction_slot(index);
        let Ok(_held) = slot.try_lock() else { return Ok(()) };
        self.compact_locked(index, &policy).await.map(|_| ())
    }

    /// How many segment merges to run at once right now. While documents
    /// are arriving, compaction takes one core and leaves the rest to
    /// indexing; once ingest has been quiet for a few commit intervals it
    /// uses a third of the machine to catch up.
    fn concurrent_merges(&self) -> usize {
        let quiet_for = self.inner.last_ingest.lock().elapsed();
        if quiet_for < self.inner.config.commit_interval * 3 + Duration::from_secs(1) {
            return 1;
        }
        std::thread::available_parallelism().map_or(2, |n| n.get() / 3).clamp(2, 6)
    }

    fn compaction_slot(&self, index: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.inner.compacting.lock().entry(index.to_string()).or_default().clone()
    }

    async fn compact_locked(&self, index: &str, policy: &MergePolicy) -> Result<Vec<MergeReport>> {
        self.compact_with(index, policy, MergePolicy::plan).await
    }

    /// Runs the merges `plan` asks for until it asks for none.
    async fn compact_with(
        &self,
        index: &str,
        policy: &MergePolicy,
        plan: fn(&MergePolicy, &[SplitMeta]) -> Vec<Vec<SplitMeta>>,
    ) -> Result<Vec<MergeReport>> {
        let inner = &self.inner;
        let mut reports = Vec::new();
        loop {
            let manifest = inner.metastore.manifest(index, Duration::ZERO).await?;
            let plans = plan(policy, &manifest.splits);
            if plans.is_empty() {
                break;
            }
            for inputs in plans {
                let report = merge_splits(
                    &inner.storage,
                    &inner.metastore,
                    index,
                    &inputs,
                    &inner.config.data_dir,
                    MergeOptions {
                        segment_target_docs: policy.segment_target_docs,
                        concurrent_merges: self.concurrent_merges(),
                        split_cache: inner.config.split_cache.as_deref(),
                    },
                )
                .await?;
                tracing::info!(
                    index,
                    inputs = report.inputs,
                    split = %report.split_id,
                    docs = report.num_docs,
                    input_bytes = report.input_bytes,
                    output_bytes = report.output_bytes,
                    elapsed_ms = report.elapsed.as_millis() as u64,
                    "splits merged"
                );
                reports.push(report);
            }
        }
        let deleted =
            collect_garbage(&inner.storage, &inner.metastore, index, inner.config.retired_grace).await?;
        if deleted > 0 {
            tracing::info!(index, deleted, "retired splits deleted");
        }
        Ok(reports)
    }
}
