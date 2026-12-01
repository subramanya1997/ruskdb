//! One indexer per index: group-commits batches into splits.
//!
//! Callers hand over prepared documents and wait. The indexer accumulates
//! documents from all callers into one tantivy index, and on a timer or size
//! trigger turns it into a split, uploads it, publishes it in the manifest,
//! and only then wakes the callers. An acknowledged write is therefore
//! durable in the bucket and visible to search.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Metastore, SplitMeta, now_ms, split_key};
use ruskdb_split::build_split_file;
use ruskdb_storage::Storage;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::schema::Schema;
use tantivy::{Index, IndexWriter, TantivyDocument};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::IngestConfig;

/// Documents ready to index, plus what the manifest needs to know about them.
pub(crate) struct Batch {
    pub docs: Vec<TantivyDocument>,
    pub source_bytes: usize,
    pub time_range: Option<(i64, i64)>,
    pub multi_valued: BTreeSet<String>,
    pub ack: oneshot::Sender<Result<(), String>>,
}

/// What one commit produced. Reported to the log and to `on_commit`.
#[derive(Debug, Clone)]
pub struct CommitReport {
    pub index: String,
    pub split_id: String,
    pub num_docs: u64,
    pub source_bytes: usize,
    pub split_bytes: u64,
    pub waiters: usize,
    pub build: Duration,
    pub upload: Duration,
    pub publish: Duration,
}

pub(crate) struct IndexerContext {
    pub index: String,
    pub schema: Schema,
    /// The index's analyzers, which tantivy needs to index text.
    pub tokenizers: tantivy::tokenizer::TokenizerManager,
    pub settings: tantivy::IndexSettings,
    pub storage: Storage,
    pub metastore: Metastore,
    pub config: IngestConfig,
    pub on_commit: mpsc::UnboundedSender<CommitReport>,
}

struct Pending {
    dir: tempfile::TempDir,
    writer: Arc<IndexWriter>,
    acks: Vec<oneshot::Sender<Result<(), String>>>,
    source_bytes: usize,
    time_range: Option<(i64, i64)>,
    multi_valued: BTreeSet<String>,
    deadline: Instant,
}

pub(crate) fn merge_time_range(a: Option<(i64, i64)>, b: Option<(i64, i64)>) -> Option<(i64, i64)> {
    match (a, b) {
        (Some((a0, a1)), Some((b0, b1))) => Some((a0.min(b0), a1.max(b1))),
        (x, None) | (None, x) => x,
    }
}

/// Runs until every sender is dropped, then flushes what is pending.
///
/// Commits run as separate tasks, so the indexer keeps accepting documents
/// into a new batch while earlier ones are built and uploaded. The number in
/// flight is bounded; when the bound is reached the indexer stops reading
/// its queue, which pushes back on callers.
pub(crate) async fn run(ctx: IndexerContext, mut rx: mpsc::Receiver<Batch>) {
    let ctx = Arc::new(ctx);
    let permits = Arc::new(Semaphore::new(ctx.config.max_inflight_commits.max(1)));
    let mut inflight: JoinSet<()> = JoinSet::new();
    let mut pending: Option<Pending> = None;
    loop {
        while inflight.try_join_next().is_some() {}
        let deadline = pending.as_ref().map(|p| p.deadline);
        let message = match deadline {
            Some(deadline) => tokio::select! {
                m = rx.recv() => Some(m),
                _ = tokio::time::sleep_until(deadline.into()) => None,
            },
            None => Some(rx.recv().await),
        };
        match message {
            Some(Some(batch)) => {
                if let Err(e) = add(&ctx, &mut pending, batch).await {
                    fail(pending.take(), &e);
                    continue;
                }
                let full = pending.as_ref().is_some_and(|p| p.source_bytes >= ctx.config.max_batch_bytes);
                if !full {
                    continue;
                }
            }
            Some(None) => break,
            None => {} // deadline reached
        }
        if let Some(p) = pending.take() {
            start_commit(&ctx, &permits, &mut inflight, p).await;
        }
    }
    if let Some(p) = pending.take() {
        start_commit(&ctx, &permits, &mut inflight, p).await;
    }
    while inflight.join_next().await.is_some() {}
}

async fn start_commit(
    ctx: &Arc<IndexerContext>,
    permits: &Arc<Semaphore>,
    inflight: &mut JoinSet<()>,
    pending: Pending,
) {
    let permit = permits.clone().acquire_owned().await.expect("semaphore is never closed");
    let ctx = ctx.clone();
    inflight.spawn(async move {
        commit(&ctx, pending).await;
        drop(permit);
    });
}

async fn add(ctx: &IndexerContext, pending: &mut Option<Pending>, batch: Batch) -> Result<()> {
    if pending.is_none() {
        match open(ctx) {
            Ok(p) => *pending = Some(p),
            Err(e) => {
                let _ = batch.ack.send(Err(e.to_string()));
                return Err(e);
            }
        }
    }
    let p = pending.as_mut().expect("opened above");
    p.acks.push(batch.ack);
    p.source_bytes += batch.source_bytes;
    p.time_range = merge_time_range(p.time_range, batch.time_range);
    p.multi_valued.extend(batch.multi_valued);
    // `add_document` blocks when tantivy's indexing threads fall behind,
    // which is the backpressure we want, but not on an async worker.
    let writer = p.writer.clone();
    tokio::task::spawn_blocking(move || {
        for doc in batch.docs {
            writer.add_document(doc)?;
        }
        Ok::<_, tantivy::TantivyError>(())
    })
    .await
    .map_err(Error::internal)?
    .map_err(|e| Error::Index(e.to_string()))
}

fn open(ctx: &IndexerContext) -> Result<Pending> {
    let err = |e: &dyn std::fmt::Display| Error::Index(e.to_string());
    std::fs::create_dir_all(&ctx.config.data_dir).map_err(|e| err(&e))?;
    let dir =
        tempfile::Builder::new().prefix("indexing-").tempdir_in(&ctx.config.data_dir).map_err(|e| err(&e))?;
    let mut index = Index::builder()
        .schema(ctx.schema.clone())
        .settings(ctx.settings.clone())
        .create_in_dir(dir.path())
        .map_err(|e| err(&e))?;
    index.set_tokenizers(ctx.tokenizers.clone());
    let writer: IndexWriter = index
        .writer_with_num_threads(ctx.config.writer_threads, ctx.config.writer_memory_bytes)
        .map_err(|e| err(&e))?;
    // The split is uploaded as soon as it is committed; merging segments
    // inside it first would be wasted work. Compaction merges splits later.
    writer.set_merge_policy(Box::new(NoMergePolicy));
    Ok(Pending {
        dir,
        writer: Arc::new(writer),
        acks: Vec::new(),
        source_bytes: 0,
        time_range: None,
        multi_valued: BTreeSet::new(),
        deadline: Instant::now() + ctx.config.commit_interval,
    })
}

fn fail(pending: Option<Pending>, error: &Error) {
    tracing::error!(%error, "indexing batch failed");
    if let Some(p) = pending {
        for ack in p.acks {
            let _ = ack.send(Err(error.to_string()));
        }
    }
}

async fn commit(ctx: &IndexerContext, pending: Pending) {
    let Pending { dir, writer, acks, source_bytes, time_range, multi_valued, .. } = pending;
    let multi_valued = multi_valued.into_iter().collect();
    let result = publish(ctx, dir.path(), writer, source_bytes, time_range, multi_valued, acks.len()).await;
    match &result {
        Ok(report) => {
            tracing::info!(
                index = %report.index,
                split = %report.split_id,
                docs = report.num_docs,
                source_bytes = report.source_bytes,
                split_bytes = report.split_bytes,
                waiters = report.waiters,
                build_ms = report.build.as_millis() as u64,
                upload_ms = report.upload.as_millis() as u64,
                publish_ms = report.publish.as_millis() as u64,
                "split committed"
            );
            let _ = ctx.on_commit.send(report.clone());
        }
        Err(error) => tracing::error!(index = %ctx.index, %error, "split commit failed"),
    }
    let outcome = result.map(|_| ()).map_err(|e| e.to_string());
    for ack in acks {
        let _ = ack.send(outcome.clone());
    }
}

async fn publish(
    ctx: &IndexerContext,
    dir: &Path,
    writer: Arc<IndexWriter>,
    source_bytes: usize,
    time_range: Option<(i64, i64)>,
    multi_valued: Vec<String>,
    waiters: usize,
) -> Result<CommitReport> {
    let started = Instant::now();
    let path = dir.to_path_buf();
    let single_segment = ctx.config.single_segment_splits;
    let built = tokio::task::spawn_blocking(move || {
        let mut writer = Arc::try_unwrap(writer)
            .map_err(|_| Error::Internal("index writer still shared at commit".into()))?;
        let err = |e: tantivy::TantivyError| Error::Index(e.to_string());
        writer.commit().map_err(err)?;
        if single_segment {
            let segments = writer.index().searchable_segment_ids().map_err(err)?;
            if segments.len() > 1 {
                writer.merge(&segments).wait().map_err(err)?;
            }
        }
        writer.wait_merging_threads().map_err(err)?;
        build_split_file(&path, &path.join("split.bundle"))
    })
    .await
    .map_err(Error::internal)??;
    let build = started.elapsed();

    let split_id = ulid::Ulid::new().to_string().to_lowercase();
    let meta = SplitMeta {
        id: split_id.clone(),
        num_docs: built.num_docs,
        size_bytes: built.size_bytes,
        footer_offset: built.footer_offset,
        time_range,
        multi_valued_fields: Some(multi_valued),
        created_at_ms: now_ms(),
    };

    let started = Instant::now();
    ctx.storage.put_file(&split_key(&ctx.index, &split_id), &built.path).await?;
    let upload = started.elapsed();
    // Keep the file as the local copy, so the first search of this split
    // reads memory instead of the bucket.
    let cache = ctx.config.split_cache.as_deref();
    let adopted = cache.is_some_and(|c| c.adopt(&ctx.index, &split_id, &built.path, built.size_bytes));

    // The split only exists once the manifest says so. If this fails, the
    // uploaded object is unreferenced garbage, never partial data.
    let started = Instant::now();
    let committed = ctx
        .metastore
        .commit(&ctx.index, |m| {
            m.splits.push(meta.clone());
            Ok(())
        })
        .await;
    if let (Err(_), true, Some(cache)) = (&committed, adopted, cache) {
        cache.remove(&ctx.index, &split_id);
    }
    committed?;
    let publish = started.elapsed();

    Ok(CommitReport {
        index: ctx.index.clone(),
        split_id,
        num_docs: meta.num_docs,
        source_bytes,
        split_bytes: meta.size_bytes,
        waiters,
        build,
        upload,
        publish,
    })
}
