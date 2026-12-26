//! One indexer per index: group-commits batches into splits.
//!
//! Callers hand over prepared documents and wait. The indexer accumulates
//! documents from all callers into one tantivy index, and on a timer or size
//! trigger turns it into a split, uploads it, publishes it in the manifest,
//! and only then wakes the callers. An acknowledged write is therefore
//! durable in the bucket and visible to search.
//!
//! What comes of an update cannot be known before the document there is has
//! been read. That is left to [`update`], with everything else the same
//! request does, and everything other requests do with an id that it names.
//! It has a queue of its own: callers that update nothing do not wait for
//! those that do.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use ruskdb_common::{Error, IndexConfig, Kind, Result};
use ruskdb_metastore::{Manifest, Metastore, SplitMeta, now_ms, split_key};
use ruskdb_split::{
    DocMapper, DocVector, Objects, PLACE_FIELD, ScratchDirectory, TokenCounts, VectorSpool, build_split_file,
    count_vectors, write_objects,
};
use ruskdb_storage::Storage;
use tantivy::index::SegmentId;
use tantivy::indexer::UserOperation;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::{Index, IndexWriter, SegmentReader, TantivyDocument, Term};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::ids::{Found, SplitLookup};
use crate::publish::{Change, Expected, NewVersion, Published, Publisher, WrittenIds};
use crate::update::{Chain, Step, Updates};
use crate::{DocInput, IngestConfig, Outcome, Together};

/// Documents that one thread takes at a time. It keeps them in their order,
/// so those of a small request come out as they were sent, as hits that are
/// equally good do in Elasticsearch, and make one segment.
pub(crate) const TOGETHER: usize = 128;

/// What an operation does if its id exists, and if not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Write {
    /// Cannot be: the id was made up for it.
    New,
    Create,
    Replace,
    Delete,
    /// Depends on more than whether it exists.
    Update,
}

pub(crate) struct Operation {
    pub id: String,
    pub write: Write,
    /// Where it came from, in [`Batch::inputs`].
    pub input: usize,
    /// The document to write. Deletions have none, and neither does what
    /// depends on the document there is.
    pub doc: Option<Document>,
    /// What an operation writes that may turn out not to.
    pub ready: Option<Box<Ready>>,
    /// Whether it has something to do with fields the mapping lacked, which are
    /// to be added in turn with those that updates bring.
    pub brings: bool,
}

/// A document that is written unless the one there is speaks against it.
pub(crate) struct Ready {
    pub document: Document,
    pub times: Option<(i64, i64)>,
    pub multi_valued: BTreeSet<String>,
}

/// A document to be added to a split.
pub(crate) struct Document {
    pub doc: TantivyDocument,
    pub vectors: Vec<DocVector>,
    /// The nested objects in it.
    pub objects: Vec<Objects>,
}

/// What came of one operation.
#[derive(Debug)]
pub(crate) struct Done {
    pub outcome: Outcome,
    /// Why nothing was written.
    pub error: Option<Error>,
    /// The document an update left, if it was asked for.
    pub source: Option<String>,
    /// Of the document or its deletion, as it then is.
    pub version: u64,
    pub seq_no: SeqNo,
}

/// The sequence number of an operation or a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeqNo {
    Known(u64),
    /// That of this operation of a commit, which gets its numbers last.
    Place(u64),
}

impl SeqNo {
    /// The number, once that of the first operation of the commit is known.
    pub fn after(self, first: u64) -> u64 {
        match self {
            Self::Known(number) => number,
            Self::Place(place) => first + place,
        }
    }
}

impl From<Outcome> for Done {
    fn from(outcome: Outcome) -> Self {
        Self { outcome, error: None, source: None, version: 0, seq_no: SeqNo::Known(0) }
    }
}

/// What came of each operation, in their order, or why that is not known.
type Ack = oneshot::Sender<Vec<Result<Done, Arc<Error>>>>;

/// Turns documents into what is indexed, for one index as its mapping grows.
/// Fields are only ever added after those there are, so what an earlier
/// mapper made fits an index made for a later one.
pub(crate) struct Mappers {
    now: RwLock<Arc<DocMapper>>,
    /// The config that one was made for, and the last version of the manifest
    /// it was compared with.
    seen: Mutex<(u64, IndexConfig)>,
    /// Those replaced that someone may still hold.
    earlier: Mutex<Vec<Weak<DocMapper>>>,
}

impl Mappers {
    pub fn new(manifest: &Manifest) -> Result<Self> {
        Ok(Self {
            now: RwLock::new(Arc::new(DocMapper::new(&manifest.config)?)),
            seen: Mutex::new((manifest.version, manifest.config.clone())),
            earlier: Mutex::default(),
        })
    }

    /// Has documents prepared by what the manifest says from here on.
    pub fn follow(&self, manifest: &Manifest) -> Result<()> {
        let mut seen = self.seen.lock();
        if seen.0 >= manifest.version {
            return Ok(());
        }
        let (before, now) = (&seen.1, &manifest.config);
        let same = before.mapping == now.mapping
            && before.field_order == now.field_order
            && before.settings == now.settings
            && before.analysis == now.analysis;
        if !same {
            self.replace(DocMapper::new(now)?);
            seen.1 = now.clone();
        }
        seen.0 = manifest.version;
        Ok(())
    }

    pub fn now(&self) -> Arc<DocMapper> {
        self.now.read().clone()
    }

    fn replace(&self, mapper: DocMapper) {
        let before = std::mem::replace(&mut *self.now.write(), Arc::new(mapper));
        let mut earlier = self.earlier.lock();
        earlier.retain(|mapper| mapper.strong_count() > 0);
        earlier.push(Arc::downgrade(&before));
    }

    /// Whether this is one of them, and not one for another index.
    pub fn include(&self, mapper: &Arc<DocMapper>) -> bool {
        let known = Arc::downgrade(mapper);
        Arc::ptr_eq(&self.now.read(), mapper) || self.earlier.lock().iter().any(|m| m.ptr_eq(&known))
    }
}

/// Operations ready to carry out, plus what the manifest needs to know about
/// their documents.
pub(crate) struct Batch {
    /// What prepared it.
    pub mapper: Arc<DocMapper>,
    pub operations: Vec<Operation>,
    pub inputs: Arc<Vec<DocInput>>,
    pub source_bytes: usize,
    pub time_range: Option<(i64, i64)>,
    pub multi_valued: BTreeSet<String>,
    pub together: Option<Together>,
    pub ack: Ack,
}

/// What one commit produced. Reported to the log and to `on_commit`.
#[derive(Debug, Clone)]
pub struct CommitReport {
    pub index: String,
    /// The new split. A commit that only deletes has none.
    pub split_id: Option<String>,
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
    pub mappers: Arc<Mappers>,
    pub lookup: Arc<SplitLookup>,
    pub storage: Storage,
    pub metastore: Metastore,
    pub config: IngestConfig,
    pub on_commit: mpsc::UnboundedSender<CommitReport>,
}

impl IndexerContext {
    pub fn publisher(&self) -> Publisher<'_> {
        Publisher {
            index: &self.index,
            uuid: &self.uuid,
            storage: &self.storage,
            metastore: &self.metastore,
            lookup: &self.lookup,
        }
    }
}

/// A split being written.
pub(crate) struct Draft {
    dir: tempfile::TempDir,
    files: ScratchDirectory,
    mapper: Arc<DocMapper>,
    pub writer: Arc<IndexWriter>,
    /// The nested objects, by the place of their document. Which segment that
    /// ends up in is known last, and they go where it goes.
    pub objects: HashMap<u64, Vec<Objects>>,
    pub vectors: Arc<Mutex<VectorSpool>>,
    pub source_bytes: usize,
    pub time_range: Option<(i64, i64)>,
    pub multi_valued: BTreeSet<String>,
}

#[derive(Default)]
struct PendingId {
    /// The document there was is gone in any case.
    replace: bool,
    /// The operation that wrote the document of this id the draft holds.
    written: Option<u64>,
    /// The draft has held one, whether or not it still does.
    came: bool,
    /// Updated at least once, so nothing is known before the commit.
    update: bool,
    /// How many versions have come on top, if there was no document and if
    /// there was one.
    more: [u64; 2],
    /// Whether there is a document by now, in either case.
    absent: [bool; 2],
}

impl PendingId {
    fn new() -> Self {
        Self { absent: [true, false], ..Self::default() }
    }

    fn count(&mut self, write: Write) {
        for (more, absent) in self.more.iter_mut().zip(&mut self.absent) {
            if write != Write::Create || *absent {
                *more += 1;
                *absent = write == Write::Delete;
            }
        }
    }
}

/// What an operation of a caller does.
struct Written {
    write: Write,
    /// The place of its id in [`Pending::ids`].
    id: usize,
    /// Its own among the `inputs` of the caller.
    input: usize,
    /// Its own among the operations of the commit.
    place: u64,
    ready: Option<Box<Ready>>,
    brings: bool,
}

struct Waiter {
    ack: Ack,
    inputs: Arc<Vec<DocInput>>,
    writes: Vec<Written>,
}

struct Pending {
    /// Opened for the first document.
    draft: Option<Draft>,
    /// Documents in the draft whose id was made up.
    new: usize,
    /// All but updates.
    operations: u64,
    waiters: Vec<Waiter>,
    /// Ids given by callers, in the order they first came.
    ids: Vec<PendingId>,
    known: HashMap<String, usize>,
    source_bytes: usize,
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
    let updates = Arc::new(Updates::new(ctx.config.max_inflight_commits.max(1)));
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
                // Documents with fields that the split being written has not.
                let wanted = batch.mapper.num_fields();
                let draft = pending.as_ref().and_then(|p| p.draft.as_ref());
                if draft.is_some_and(|draft| draft.mapper.num_fields() < wanted)
                    && let Some(p) = pending.take()
                {
                    start_commit(&ctx, &permits, &updates, &mut inflight, p).await;
                }
                let complete = batch.together.as_ref().is_some_and(Together::is_complete_with_this);
                if let Err(e) = add(&ctx, &mut pending, batch).await {
                    fail(pending.take(), &e);
                    continue;
                }
                let full = pending.as_ref().is_some_and(|p| p.source_bytes >= ctx.config.max_batch_bytes);
                if !full && !complete {
                    continue;
                }
            }
            Some(None) => break,
            None => {} // deadline reached
        }
        if let Some(p) = pending.take() {
            start_commit(&ctx, &permits, &updates, &mut inflight, p).await;
        }
    }
    if let Some(p) = pending.take() {
        start_commit(&ctx, &permits, &updates, &mut inflight, p).await;
    }
    while inflight.join_next().await.is_some() {}
}

async fn start_commit(
    ctx: &Arc<IndexerContext>,
    permits: &Arc<Semaphore>,
    updates: &Arc<Updates>,
    inflight: &mut JoinSet<()>,
    pending: Pending,
) {
    let permit = permits.clone().acquire_owned().await.expect("semaphore is never closed");
    let (ctx, updates) = (ctx.clone(), updates.clone());
    inflight.spawn(async move { commit(&ctx, &updates, permit, pending).await });
}

async fn add(ctx: &IndexerContext, pending: &mut Option<Pending>, batch: Batch) -> Result<()> {
    let p = pending.get_or_insert_with(|| Pending {
        draft: None,
        new: 0,
        operations: 0,
        waiters: Vec::new(),
        ids: Vec::new(),
        known: HashMap::new(),
        source_bytes: 0,
        deadline: Instant::now() + ctx.config.commit_interval,
    });
    p.source_bytes += batch.source_bytes;
    let id_field = batch.mapper.id_field();
    let mut writes = Vec::with_capacity(batch.operations.len());
    // To the draft: the id whose document goes, and the one that comes.
    let mut changes = Vec::with_capacity(batch.operations.len());
    for Operation { id, write, input, mut doc, ready, brings } in batch.operations {
        let place = p.operations;
        if let Some(document) = &mut doc {
            batch.mapper.set_place(&mut document.doc, place);
        }
        let doc = doc.map(|document| (place, document));
        if write == Write::New {
            p.new += 1;
            p.operations += 1;
            writes.push(Written { write, id: 0, input, place, ready, brings });
            changes.push((None, doc));
            continue;
        }
        let number = p.known.get(&id).copied().unwrap_or_else(|| {
            p.ids.push(PendingId::new());
            p.known.insert(id.clone(), p.ids.len() - 1);
            p.ids.len() - 1
        });
        writes.push(Written { write, id: number, input, place, ready, brings });
        let state = &mut p.ids[number];
        if state.update {
            continue;
        }
        if write != Write::Update {
            p.operations += 1;
            state.count(write);
        }
        let before = state.written.map(|_| Term::from_field_text(id_field, &id));
        match write {
            // Exists since a moment ago.
            Write::Create if state.written.is_some() => {}
            Write::New | Write::Create | Write::Replace => {
                state.replace |= write == Write::Replace;
                state.written = Some(place);
                state.came = true;
                changes.push((before, doc));
            }
            Write::Delete | Write::Update => {
                state.replace |= write == Write::Delete;
                state.update |= write == Write::Update;
                state.written = None;
                if before.is_some() {
                    changes.push((before, None));
                }
            }
        }
    }
    p.waiters.push(Waiter { ack: batch.ack, inputs: batch.inputs, writes });
    if changes.is_empty() {
        return Ok(());
    }
    if p.draft.is_none() {
        // A slow disk must not leave less time for others to join.
        let started = Instant::now();
        p.draft = Some(open(ctx, ctx.mappers.now())?);
        p.deadline += started.elapsed();
    }
    let draft = p.draft.as_mut().expect("opened above");
    draft.source_bytes += batch.source_bytes;
    draft.time_range = merge_time_range(draft.time_range, batch.time_range);
    draft.multi_valued.extend(batch.multi_valued);
    if !batch.mapper.levels().is_empty() {
        for (place, document) in changes.iter_mut().filter_map(|(_, doc)| doc.as_mut()) {
            if !document.objects.is_empty() {
                draft.objects.insert(*place, std::mem::take(&mut document.objects));
            }
        }
    }
    // `add_document` blocks when tantivy's indexing threads fall behind,
    // which is the backpressure we want, but not on an async worker.
    let (writer, spool) = (draft.writer.clone(), draft.vectors.clone());
    tokio::task::spawn_blocking(move || {
        let err = |e: tantivy::TantivyError| Error::Index(e.to_string());
        let (mut together, mut left) = (Vec::new(), changes.len());
        for (before, doc) in changes {
            left -= 1;
            together.extend(before.map(UserOperation::Delete));
            if let Some((place, Document { doc, vectors, .. })) = doc {
                if !vectors.is_empty() {
                    spool.lock().add(place, vectors)?;
                }
                together.push(UserOperation::Add(doc));
            }
            if together.len() >= TOGETHER || left == 0 {
                writer.run(std::mem::take(&mut together)).map_err(err)?;
            }
        }
        Ok(())
    })
    .await
    .map_err(Error::internal)?
}

pub(crate) fn open(ctx: &IndexerContext, mapper: Arc<DocMapper>) -> Result<Draft> {
    let err = |e: &dyn std::fmt::Display| Error::Index(e.to_string());
    std::fs::create_dir_all(&ctx.config.data_dir).map_err(|e| err(&e))?;
    let dir =
        tempfile::Builder::new().prefix("indexing-").tempdir_in(&ctx.config.data_dir).map_err(|e| err(&e))?;
    let files = ScratchDirectory::open(dir.path())?;
    let mut index = Index::builder()
        .schema(mapper.schema().clone())
        .settings(mapper.index_settings())
        .open_or_create(files.clone())
        .map_err(|e| err(&e))?;
    index.set_tokenizers(mapper.tokenizers().clone());
    let writer: IndexWriter = index
        .writer_with_num_threads(ctx.config.writer_threads, ctx.config.writer_memory_bytes)
        .map_err(|e| err(&e))?;
    // The split is uploaded as soon as it is committed; merging segments
    // inside it first would be wasted work. Compaction merges splits later.
    writer.set_merge_policy(Box::new(NoMergePolicy));
    Ok(Draft {
        vectors: Arc::new(Mutex::new(VectorSpool::new(files.clone()))),
        dir,
        files,
        mapper,
        writer: Arc::new(writer),
        objects: HashMap::new(),
        source_bytes: 0,
        time_range: None,
        multi_valued: BTreeSet::new(),
    })
}

fn fail(pending: Option<Pending>, error: &Error) {
    tracing::error!(%error, "indexing batch failed");
    let error = Arc::new(error.clone());
    for waiter in pending.into_iter().flat_map(|p| p.waiters) {
        let _ = waiter.ack.send(waiter.writes.iter().map(|_| Err(error.clone())).collect());
    }
}

/// Publishes everything but updates, holding the `permit` meanwhile, and
/// hands those to the queue for them.
async fn commit(
    ctx: &Arc<IndexerContext>,
    updates: &Updates,
    permit: OwnedSemaphorePermit,
    pending: Pending,
) {
    let Pending { draft, new, operations, mut waiters, ids, known, .. } = pending;
    let mut chains: Vec<Chain> = Vec::new();
    let mut sorted = Vec::with_capacity(known.len());
    let mut chain_of = HashMap::new();
    let mut expected = HashMap::new();
    let mut changes = HashMap::with_capacity(known.len());
    let mut in_order: Vec<_> = known.iter().collect();
    in_order.sort_unstable_by_key(|(_, number)| **number);
    for (id, number) in in_order {
        let state = &ids[*number];
        if state.update {
            chain_of.insert(*number, chains.len());
            chains.push(Chain { id: id.clone(), steps: Vec::new() });
            continue;
        }
        sorted.push(id.clone());
        if !state.replace {
            expected.insert(id.clone(), Expected { places: Vec::new(), deleted_version: None });
        }
        let version = NewVersion::Later(state.more);
        changes.insert(id.clone(), Change { place: state.written, version, remember: state.came });
    }
    // Whether a caller has to be told what came of an update as well.
    let mut updates_too = vec![false; waiters.len()];
    if !chains.is_empty() {
        for (number, waiter) in waiters.iter_mut().enumerate() {
            for (place, written) in waiter.writes.iter_mut().enumerate() {
                let Written { write, id, input, ready, brings, .. } = written;
                if let (true, Some(chain)) = (*write != Write::New, chain_of.get(id)) {
                    let ready = Mutex::new(ready.take());
                    let inputs = waiter.inputs.clone();
                    let step = Step { inputs, input: *input, waiter: number, place, ready, brings: *brings };
                    chains[*chain].steps.push(step);
                    updates_too[number] = true;
                }
            }
        }
    }
    sorted.sort_unstable();
    let written = WrittenIds { ids: Arc::new(sorted), expected, changes, operations };
    let draft = draft.filter(|_| new > 0 || ids.iter().any(|id| id.written.is_some()));
    // An index from before versions were kept has only first ones.
    let versioned = ctx.mappers.now().system_fields().is_some();
    let callers = waiters.len();
    let others = async {
        let published = match draft {
            None if written.ids.is_empty() => Ok(Published::default()),
            draft => publish(ctx, draft, &written, HashMap::new(), callers).await.map_err(Arc::new),
        };
        // As if the operations had been carried out one after the other.
        let mut now = vec![(false, 0u64); ids.len()];
        if let Ok(published) = &published {
            for (exists, versions) in [(false, &published.deleted_versions), (true, &published.existed)] {
                for (id, version) in versions {
                    if let Some(number) = known.get(id) {
                        now[*number] = (exists, *version);
                    }
                }
            }
        }
        let mut waiting = HashMap::new();
        for (number, waiter) in waiters.into_iter().enumerate() {
            let results = waiter.writes.iter().map(|&Written { write, id, place, .. }| {
                let published = published.as_ref().map_err(Arc::clone)?;
                let mut new = (false, 0);
                let (exists, version) = if write == Write::New { &mut new } else { &mut now[id] };
                let outcome = match (write, *exists) {
                    (Write::Create, true) => Outcome::Exists,
                    (Write::Delete, true) => Outcome::Deleted,
                    (Write::Delete, false) => Outcome::Missing,
                    (_, true) => Outcome::Updated,
                    (_, false) => Outcome::Created,
                };
                if outcome != Outcome::Exists {
                    *exists = write != Write::Delete;
                    *version = if versioned { version.saturating_add(1) } else { 1 };
                }
                let seq_no = SeqNo::Known(published.first_seq_no + place);
                Ok(Done { version: *version, seq_no, ..outcome.into() })
            });
            let results: Vec<_> = results.collect();
            if updates_too[number] {
                waiting.insert(number, (waiter.ack, results));
            } else {
                let _ = waiter.ack.send(results);
            }
        }
        drop(permit);
        waiting
    };
    let (mut waiting, updated) = tokio::join!(others, updates.commit(ctx, chains, callers));
    for (waiter, place, result) in updated {
        if let Some((_, results)) = waiting.get_mut(&waiter) {
            results[place] = result;
        }
    }
    for (ack, results) in waiting.into_values() {
        let _ = ack.send(results);
    }
}

/// Publishes a draft and what else is `written`, and reports the commit.
/// `found` is what is known already about where the ids are.
pub(crate) async fn publish(
    ctx: &IndexerContext,
    draft: Option<Draft>,
    written: &WrittenIds,
    found: HashMap<String, Found>,
    waiters: usize,
) -> Result<Published> {
    let mut report = CommitReport {
        index: ctx.index.clone(),
        split_id: None,
        num_docs: 0,
        source_bytes: 0,
        split_bytes: 0,
        waiters,
        build: Duration::ZERO,
        upload: Duration::ZERO,
        publish: Duration::ZERO,
    };
    let result = match draft {
        Some(draft) => publish_split(ctx, draft, written, found, &mut report).await,
        None => {
            let started = Instant::now();
            let published = ctx.publisher().publish(None, written, found).await;
            report.publish = started.elapsed();
            published.map_err(|failed| failed.error)
        }
    };
    match &result {
        Ok(published) if published.changed => {
            tracing::info!(
                index = %report.index,
                split = report.split_id.as_deref(),
                docs = report.num_docs,
                existed = published.existed.len(),
                source_bytes = report.source_bytes,
                split_bytes = report.split_bytes,
                waiters = report.waiters,
                build_ms = report.build.as_millis() as u64,
                upload_ms = report.upload.as_millis() as u64,
                publish_ms = report.publish.as_millis() as u64,
                "committed"
            );
            let _ = ctx.on_commit.send(report);
        }
        Ok(_) => {}
        Err(error) => tracing::error!(index = %ctx.index, %error, "commit failed"),
    }
    result
}

/// The segments of a new split by when their first documents came. Each has
/// what one thread took, so a long request is in order at least at first.
fn in_order(index: &Index) -> tantivy::Result<Vec<SegmentId>> {
    let mut segments = Vec::new();
    for segment in index.searchable_segments()? {
        let reader = SegmentReader::open(&segment)?;
        let place = reader.fast_fields().u64(PLACE_FIELD).ok().and_then(|places| places.first(0));
        segments.push((place, segment.id()));
    }
    segments.sort_by_key(|(place, _)| *place);
    Ok(segments.into_iter().map(|(_, id)| id).collect())
}

async fn publish_split(
    ctx: &IndexerContext,
    draft: Draft,
    written: &WrittenIds,
    mut found: HashMap<String, Found>,
    report: &mut CommitReport,
) -> Result<Published> {
    let Draft { dir, files, mapper, writer, objects, vectors, source_bytes, time_range, multi_valued } =
        draft;
    let started = Instant::now();
    let bundle = dir.path().join("split.bundle");
    let single_segment = ctx.config.single_segment_splits;
    let threads = ctx.config.writer_threads;
    let (built, vectors) = tokio::task::spawn_blocking(move || {
        let mut writer = Arc::try_unwrap(writer)
            .map_err(|_| Error::Internal("index writer still shared at commit".into()))?;
        let err = |e: tantivy::TantivyError| Error::Index(e.to_string());
        let mut commit = writer.prepare_commit().map_err(err)?;
        commit.set_payload(TokenCounts::OF_NEW);
        commit.commit().map_err(err)?;
        // Documents replaced within the batch are only marked as deleted.
        // Splits hold no such marks, so those segments are always rewritten.
        let segments = writer.index().searchable_segment_metas().map_err(err)?;
        let marked = |s: &tantivy::SegmentMeta| s.has_deletes();
        let mut shrunk = Vec::new();
        if single_segment && (segments.len() > 1 || segments.iter().any(marked)) {
            let all = in_order(writer.index()).map_err(err)?;
            let merged = writer.merge(&all).wait().map_err(err)?;
            shrunk.extend(merged.filter(|_| segments.iter().any(marked)));
        } else {
            for segment in segments.iter().filter(|s| marked(s)) {
                shrunk.extend(writer.merge(&[segment.id()]).wait().map_err(err)?);
            }
        }
        drop(segments);
        let index = writer.index().clone();
        writer.wait_merging_threads().map_err(err)?;
        let vectors = std::mem::replace(&mut *vectors.lock(), VectorSpool::new(files.clone()));
        let vectors = vectors.close()?;
        vectors.give(&index, mapper.given_vectors())?;
        write_objects(&files, &mapper, objects, &vectors, threads)?;
        vectors.remove()?;
        if !shrunk.is_empty() {
            let mut counts = TokenCounts::default();
            for segment in index.searchable_segments().map_err(err)? {
                if shrunk.iter().any(|meta| meta.id() == segment.id()) {
                    counts.count(&SegmentReader::open(&segment).map_err(err)?)?;
                }
            }
            counts.write(&files)?;
        }
        let of_objects = mapper.levels().iter().flat_map(|level| level.mapper.given_features());
        let features = mapper.given_features().iter().chain(of_objects);
        let sparse = features.filter(|field| field.options.kind == Kind::SparseVector);
        let vectors = count_vectors(&index, &files, sparse.map(|field| &*field.name))?;
        Ok::<_, Error>((build_split_file(&files, &bundle)?, vectors))
    })
    .await
    .map_err(Error::internal)??;
    report.build = started.elapsed();

    let split_id = ulid::Ulid::new().to_string().to_lowercase();
    let mut meta = SplitMeta {
        id: split_id.clone(),
        num_docs: built.num_docs,
        size_bytes: built.size_bytes,
        footer_offset: built.footer_offset,
        time_range,
        multi_valued_fields: Some(multi_valued.into_iter().collect()),
        created_at_ms: now_ms(),
        deletes: None,
        first_seq_no: 0,
        versions: None,
        vectors,
        crc32: None,
        suggested_bytes: built.suggested_bytes,
    };
    let publisher = ctx.publisher();

    let started = Instant::now();
    let key = split_key(&ctx.index, &split_id);
    // Looking the ids up in the splits known now, while uploading, leaves
    // little to do between reading the manifest and replacing it.
    let warm = async {
        if let Some(manifest) = ctx.metastore.cached(&ctx.index).filter(|m| !m.deleted) {
            // Whatever goes wrong here goes wrong again below, and counts.
            let _ = publisher.look_up(&manifest, &written.ids, &mut found).await;
        }
        found
    };
    let (stored, found) = tokio::join!(ctx.storage.put_file(&key, &built.path), warm);
    meta.crc32 = Some(stored?.crc32);
    report.upload = started.elapsed();
    // Keep the file as the local copy, so the first search of this split
    // reads memory instead of the bucket.
    let cache = ctx.config.split_cache.as_deref();
    let adopted = cache.is_some_and(|c| c.adopt(&ctx.index, &split_id, &built.path, built.size_bytes));

    // The split only exists once the manifest says so. If this fails, the
    // uploaded object is unreferenced garbage, never partial data.
    let started = Instant::now();
    let committed = publisher.publish(Some(&meta), written, found).await;
    if let (Err(_), true, Some(cache)) = (&committed, adopted, cache) {
        cache.remove(&ctx.index, &split_id);
    }
    if committed.as_ref().is_err_and(|failed| !failed.uncertain) {
        publisher.discard(&split_id).await;
    }
    report.publish = started.elapsed();
    report.split_id = Some(split_id);
    report.num_docs = meta.num_docs;
    report.source_bytes = source_bytes;
    report.split_bytes = meta.size_bytes;
    committed.map_err(|failed| failed.error)
}
