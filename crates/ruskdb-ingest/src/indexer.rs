//! One indexer per index: group-commits batches into splits.
//!
//! Callers hand over prepared documents and wait. The indexer accumulates
//! documents from all callers into one tantivy index, and on a timer or size
//! trigger turns it into a split, uploads it, publishes it in the manifest,
//! and only then wakes the callers. An acknowledged write is therefore
//! durable in the bucket and visible to search.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Metastore, SplitMeta, now_ms, split_key};
use ruskdb_split::build_split_file;
use ruskdb_storage::Storage;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::schema::{Field, Schema};
use tantivy::{Index, IndexWriter, TantivyDocument, Term};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::ids::SplitLookup;
use crate::publish::{Publisher, WrittenIds};
use crate::{IngestConfig, Outcome};

/// What a document does if its id exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Write {
    /// Cannot be: the id was made up for it.
    New,
    Create,
    Replace,
}

pub(crate) struct NewDoc {
    pub id: String,
    pub write: Write,
    pub doc: TantivyDocument,
}

/// Outcomes in the order of the documents, or why none were written.
type Ack = oneshot::Sender<Result<Vec<Outcome>, Arc<Error>>>;

/// Documents ready to index, plus what the manifest needs to know about them.
pub(crate) struct Batch {
    pub docs: Vec<NewDoc>,
    pub source_bytes: usize,
    pub time_range: Option<(i64, i64)>,
    pub multi_valued: BTreeSet<String>,
    pub ack: Ack,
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
    /// Which index of that name.
    pub uuid: String,
    pub id_field: Field,
    pub lookup: Arc<SplitLookup>,
    pub schema: Schema,
    /// The index's analyzers, which tantivy needs to index text.
    pub tokenizers: tantivy::tokenizer::TokenizerManager,
    pub settings: tantivy::IndexSettings,
    pub storage: Storage,
    pub metastore: Metastore,
    pub config: IngestConfig,
    pub on_commit: mpsc::UnboundedSender<CommitReport>,
}

struct PendingId {
    /// Written at least once with [`Write::Replace`].
    replace: bool,
}

/// A caller and what each of its documents does, with the place of its id in
/// [`Pending::ids`].
struct Waiter {
    ack: Ack,
    writes: Vec<(Write, usize)>,
}

struct Pending {
    dir: tempfile::TempDir,
    writer: Arc<IndexWriter>,
    waiters: Vec<Waiter>,
    /// Ids given by callers, in the order they first came.
    ids: Vec<PendingId>,
    known: HashMap<String, usize>,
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
                let _ = batch.ack.send(Err(Arc::new(e.clone())));
                return Err(e);
            }
        }
    }
    let p = pending.as_mut().expect("opened above");
    p.source_bytes += batch.source_bytes;
    p.time_range = merge_time_range(p.time_range, batch.time_range);
    p.multi_valued.extend(batch.multi_valued);
    // `add_document` blocks when tantivy's indexing threads fall behind,
    // which is the backpressure we want, but not on an async worker.
    let writer = p.writer.clone();
    let id_field = ctx.id_field;
    let mut writes = Vec::with_capacity(batch.docs.len());
    let mut docs = Vec::with_capacity(batch.docs.len());
    for NewDoc { id, write, doc } in batch.docs {
        if write == Write::New {
            writes.push((write, 0));
            docs.push((None, doc));
            continue;
        }
        let seen = p.known.get(&id).copied();
        let number = seen.unwrap_or_else(|| {
            p.ids.push(PendingId { replace: false });
            p.known.insert(id.clone(), p.ids.len() - 1);
            p.ids.len() - 1
        });
        writes.push((write, number));
        p.ids[number].replace |= write == Write::Replace;
        match seen {
            None => docs.push((None, doc)),
            // Takes the place of the one a moment ago.
            Some(_) if write == Write::Replace => {
                docs.push((Some(Term::from_field_text(id_field, &id)), doc))
            }
            // Exists since a moment ago.
            Some(_) => {}
        }
    }
    p.waiters.push(Waiter { ack: batch.ack, writes });
    tokio::task::spawn_blocking(move || {
        for (replaces, doc) in docs {
            if let Some(term) = replaces {
                writer.delete_term(term);
            }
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
        waiters: Vec::new(),
        ids: Vec::new(),
        known: HashMap::new(),
        source_bytes: 0,
        time_range: None,
        multi_valued: BTreeSet::new(),
        deadline: Instant::now() + ctx.config.commit_interval,
    })
}

fn fail(pending: Option<Pending>, error: &Error) {
    tracing::error!(%error, "indexing batch failed");
    if let Some(p) = pending {
        let error = Arc::new(error.clone());
        for waiter in p.waiters {
            let _ = waiter.ack.send(Err(error.clone()));
        }
    }
}

async fn commit(ctx: &IndexerContext, pending: Pending) {
    let Pending { dir, writer, waiters, ids, known, source_bytes, time_range, multi_valued, .. } = pending;
    let built = Built {
        writer,
        source_bytes,
        time_range,
        multi_valued: multi_valued.into_iter().collect(),
        waiters: waiters.len(),
    };
    let create_only = known.iter().filter(|(_, number)| !ids[**number].replace).map(|(id, _)| id.clone());
    let create_only = create_only.collect();
    let mut sorted: Vec<String> = known.keys().cloned().collect();
    sorted.sort_unstable();
    let written = WrittenIds { ids: Arc::new(sorted), create_only };
    let result = publish(ctx, dir.path(), built, &written).await;
    match &result {
        Ok((report, _)) => {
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
    let existed = match result {
        Ok((_, existed)) => existed,
        Err(error) => {
            let error = Arc::new(error);
            for waiter in waiters {
                let _ = waiter.ack.send(Err(error.clone()));
            }
            return;
        }
    };
    let mut exists = vec![false; ids.len()];
    for id in &existed {
        if let Some(number) = known.get(id) {
            exists[*number] = true;
        }
    }
    // As if the documents had been written one after the other.
    for waiter in waiters {
        let outcomes = waiter.writes.iter().map(|&(write, number)| match write {
            Write::New => Outcome::Created,
            _ if !std::mem::replace(&mut exists[number], true) => Outcome::Created,
            Write::Create => Outcome::Exists,
            Write::Replace => Outcome::Updated,
        });
        let _ = waiter.ack.send(Ok(outcomes.collect()));
    }
}

/// A finished batch, about to become a split.
struct Built {
    writer: Arc<IndexWriter>,
    source_bytes: usize,
    time_range: Option<(i64, i64)>,
    multi_valued: Vec<String>,
    waiters: usize,
}

async fn publish(
    ctx: &IndexerContext,
    dir: &Path,
    batch: Built,
    written: &WrittenIds,
) -> Result<(CommitReport, HashSet<String>)> {
    let Built { writer, source_bytes, time_range, multi_valued, waiters } = batch;
    let started = Instant::now();
    let path = dir.to_path_buf();
    let single_segment = ctx.config.single_segment_splits;
    let built = tokio::task::spawn_blocking(move || {
        let mut writer = Arc::try_unwrap(writer)
            .map_err(|_| Error::Internal("index writer still shared at commit".into()))?;
        let err = |e: tantivy::TantivyError| Error::Index(e.to_string());
        writer.commit().map_err(err)?;
        // Documents replaced within the batch are only marked as deleted.
        // Splits hold no such marks, so those segments are always rewritten.
        let segments = writer.index().searchable_segment_metas().map_err(err)?;
        let marked = |s: &tantivy::SegmentMeta| s.has_deletes();
        if single_segment && (segments.len() > 1 || segments.iter().any(marked)) {
            let all: Vec<_> = segments.iter().map(|s| s.id()).collect();
            writer.merge(&all).wait().map_err(err)?;
        } else {
            for segment in segments.iter().filter(|s| marked(s)) {
                writer.merge(&[segment.id()]).wait().map_err(err)?;
            }
        }
        drop(segments);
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
        deletes: None,
    };
    let publisher = Publisher {
        index: &ctx.index,
        uuid: &ctx.uuid,
        storage: &ctx.storage,
        metastore: &ctx.metastore,
        lookup: &ctx.lookup,
    };

    let started = Instant::now();
    let key = split_key(&ctx.index, &split_id);
    // Looking the ids up in the splits known now, while uploading, leaves
    // little to do between reading the manifest and replacing it.
    let warm = async {
        let mut found = HashMap::new();
        if let Some(manifest) = ctx.metastore.cached(&ctx.index).filter(|m| !m.deleted) {
            // Whatever goes wrong here goes wrong again below, and counts.
            let _ = publisher.look_up(&manifest, &written.ids, &mut found).await;
        }
        found
    };
    let (stored, found) = tokio::join!(ctx.storage.put_file(&key, &built.path), warm);
    stored?;
    let upload = started.elapsed();
    // Keep the file as the local copy, so the first search of this split
    // reads memory instead of the bucket.
    let cache = ctx.config.split_cache.as_deref();
    let adopted = cache.is_some_and(|c| c.adopt(&ctx.index, &split_id, &built.path, built.size_bytes));

    // The split only exists once the manifest says so. If this fails, the
    // uploaded object is unreferenced garbage, never partial data.
    let started = Instant::now();
    let committed = publisher.publish(&meta, written, found).await;
    if let (Err(_), true, Some(cache)) = (&committed, adopted, cache) {
        cache.remove(&ctx.index, &split_id);
    }
    if committed.as_ref().is_err_and(|failed| !failed.uncertain) {
        publisher.discard(&split_id).await;
    }
    let existed = committed.map_err(|failed| failed.error)?;
    let publish = started.elapsed();

    let report = CommitReport {
        index: ctx.index.clone(),
        split_id,
        num_docs: meta.num_docs,
        source_bytes,
        split_bytes: meta.size_bytes,
        waiters,
        build,
        upload,
        publish,
    };
    Ok((report, existed))
}
