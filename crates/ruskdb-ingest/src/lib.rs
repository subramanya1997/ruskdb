//! The write path: group commit, split building, publishing, compaction.

mod compactor;
mod growth;
mod ids;
mod indexer;
mod merge_policy;
mod patch;
mod publish;
mod rehearsal;
mod scripted;
mod update;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use ruskdb_common::{Error, Mapping, NewFields, Problem, Result};
use ruskdb_metastore::{Access, Manifest, Metastore, SplitMeta};
pub use ruskdb_split::ChosenTemplates;
use ruskdb_split::{Built, DocMapper, Identity, SplitCache, Tally};
use ruskdb_storage::Storage;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use growth::{Brought, What};

pub use compactor::{MergeOptions, MergeReport, collect_garbage, merge_splits};
pub use ids::SplitLookup;
pub use indexer::CommitReport;
pub use merge_policy::MergePolicy;
pub use publish::conflict;
pub use rehearsal::Rehearsal;
pub use scripted::{Found, Place, Rewriter, Rewrites, Rewritten, Scripted};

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

/// Most bytes of documents that one request may have returned. A document can
/// be asked for many times in one request.
pub const MAX_RETURNED_BYTES: usize = 128 << 20;

/// One operation on one document, as it arrived.
#[derive(Debug, Clone, Default)]
pub struct DocInput {
    /// Made up if there is none, which only a new document can do without.
    pub id: Option<String>,
    /// The JSON of the document, or for an update of the fields to change.
    /// Not used if a script changes them.
    pub raw: String,
    pub action: Action,
    /// What has to be so for it to be carried out.
    pub condition: Option<Condition>,
    /// Kept with the document. It has no bearing on where that is.
    pub routing: Option<String>,
    /// What new fields are to come from. Not for updates.
    pub templates: ChosenTemplates,
}

/// What has to be so for an operation to be carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    /// The document there is has these numbers.
    SeqNo { seq_no: u64, primary_term: u64 },
    /// The same asked by the node itself, about a document it has just read.
    Unchanged { seq_no: u64 },
    /// The document there is, or its deletion if that was a moment ago, has a
    /// lower version than this one, which the new one is to have.
    External {
        version: u64,
        /// The same version is fine as well.
        or_equal: bool,
    },
    /// The document there is has this version.
    Current(u64),
}

/// Refuses what goes by sequence numbers where they are not told.
fn check_without_numbers(input: &DocInput) -> Result<()> {
    let (kind, what) = match (&input.action, input.condition) {
        (Action::Update(_), _) => ("update_not_supported_exception", "Updates are"),
        (_, Some(Condition::SeqNo { .. })) => {
            ("o_c_c_not_supported_exception", "Optimistic concurrency control is")
        }
        _ => return Ok(()),
    };
    let reason = format!("{what} not supported on indices with sequence numbers disabled");
    Err(Problem::bad(kind, reason).into())
}

/// The primary term of every document. It would go up with each change of
/// the node that decides on the order of writes, and there is none.
pub const PRIMARY_TERM: u64 = 1;

/// What to do with a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Action {
    /// Write it, in place of the one that has its id.
    #[default]
    Index,
    /// Write it, unless its id exists.
    Create,
    Delete,
    /// Change some fields of the document there is.
    Update(Box<Update>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    /// Says what becomes of the document, in place of the fields to change.
    pub script: Option<Scripted>,
    pub upsert: Upsert,
    /// Write nothing if the document says the same already.
    pub detect_noop: bool,
    /// Return the document as it then is, in [`ItemResult::source`].
    pub return_source: bool,
    /// The condition for writing a document if there is none yet.
    pub insert_if: Option<Condition>,
    /// What is done to the document it leaves before that is written.
    pub finish: Option<Finish>,
    /// The routing value of the document once its fields are changed.
    pub routing: NewRouting,
}

/// Which routing value a document has after an update without a script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NewRouting {
    /// That of the request, or else the one it had.
    #[default]
    Asked,
    /// The one it had, or else that of the request.
    Held,
    /// This one, which came with the changes, as far as the document can
    /// still be found by the one it had. Otherwise as with `Held`.
    Given(String),
}

/// Changes a document that is about to be written.
#[derive(Clone)]
pub struct Finish(Arc<Finisher>);

type Finisher = dyn Fn(Unfinished) -> Result<Finished> + Send + Sync;

/// A document that an update is about to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    pub id: String,
    pub routing: Option<String>,
    pub raw: String,
    /// Whether it is to replace one that is there.
    pub replaces: bool,
}

/// What a [`Finish`] has made of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished {
    Write {
        raw: String,
        routing: Option<String>,
        condition: Option<Condition>,
    },
    /// It is not to be written.
    Nothing,
    /// It is to be written under another name. An update cannot do that: if
    /// there is a document that it replaces, it is not there.
    Elsewhere,
}

impl Finish {
    pub fn new(change: impl Fn(Unfinished) -> Result<Finished> + Send + Sync + 'static) -> Self {
        Self(Arc::new(change))
    }
}

impl std::fmt::Debug for Finish {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Finish")
    }
}

impl PartialEq for Finish {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Finish {}

impl Default for Update {
    fn default() -> Self {
        Self {
            script: None,
            upsert: Upsert::No,
            detect_noop: true,
            return_source: false,
            insert_if: None,
            finish: None,
            routing: NewRouting::Asked,
        }
    }
}

/// What an update does if there is no document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Upsert {
    #[default]
    No,
    /// Write the changes as a document.
    Changes,
    /// Write this one, given as JSON.
    Document(String),
}

/// What became of an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Its id was new.
    Created,
    /// It replaced or changed the document that had its id.
    Updated,
    /// The document says already what the update asks for, or its script asks
    /// for nothing.
    Unchanged,
    /// There is no document, and the script of the update wants none.
    Declined,
    Deleted,
    /// There is no document to delete or to update.
    Missing,
    /// It was to be created, but its id exists. Nothing was written.
    Exists,
    /// Others kept changing the document. Nothing was written.
    Conflict,
    /// It does not fit the mapping. Nothing was written.
    Invalid,
    /// It could not be written, although others that came with it were.
    Failed,
}

/// The outcome for one operation, in input order.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemResult {
    pub id: String,
    pub outcome: Outcome,
    /// Why nothing was written. Deleting what is not there is no error.
    pub error: Option<Error>,
    /// The document an update left, if that was asked for.
    pub source: Option<String>,
    /// The version and the sequence number of what the operation left, unless
    /// there is an error.
    pub version: u64,
    pub seq_no: u64,
}

/// What else goes for a write.
#[derive(Debug, Clone, Copy, Default)]
pub struct Terms<'a> {
    /// The index it is for, and no other that has got the same name since. It
    /// may well have a document with the same id and the same numbers.
    pub uuid: Option<&'a str>,
    /// Other writes that it belongs to.
    pub together: Option<&'a Together>,
    /// Whether the documents are copies of others. An index of time series
    /// gives them the ids they have there.
    pub copies: bool,
}

/// Writes that are meant for one commit. It begins when the last of them has
/// arrived, without waiting for others that may come within the interval. If
/// one never arrives, the interval ends as usual.
#[derive(Debug, Clone)]
pub struct Together(Arc<AtomicUsize>);

impl Together {
    pub fn of(writes: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(writes)))
    }

    /// Called by the indexer for each as it arrives.
    #[allow(deprecated)] // Later versions of Rust call it `try_update`.
    fn is_complete_with_this(&self) -> bool {
        // One that has to start over is counted again.
        let left = self.0.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1));
        left.is_ok_and(|left| left == 1)
    }
}

/// Parsed, validated operations. Building this is the CPU-heavy part of
/// ingest and holds no locks, so callers should do it on a blocking thread.
pub struct PreparedBatch {
    /// What the documents were built with. They mean nothing to another.
    mapper: Arc<DocMapper>,
    inputs: Arc<Vec<DocInput>>,
    operations: Vec<indexer::Operation>,
    source_bytes: usize,
    time_range: Option<(i64, i64)>,
    tally: Tally,
    /// What the mapping lacks, in the order of the operations. To be added
    /// before the batch is carried out, which else ignores these fields.
    missing: Vec<Brought>,
    pub items: Vec<ItemResult>,
}

impl PreparedBatch {
    pub fn new(mapper: &Arc<DocMapper>, inputs: impl Into<Arc<Vec<DocInput>>>) -> Self {
        Self::without(mapper, inputs, &HashMap::new(), false)
    }

    /// Leaves out what has been `refused` already. Documents often bring the
    /// same new fields. It takes one of them to have those added, and any that
    /// sees them otherwise, unless they are to be `on_their_own` as there is no
    /// room for all.
    fn without(
        mapper: &Arc<DocMapper>,
        inputs: impl Into<Arc<Vec<DocInput>>>,
        refused: &HashMap<usize, Error>,
        on_their_own: bool,
    ) -> Self {
        let inputs = inputs.into();
        let mut batch = PreparedBatch {
            mapper: mapper.clone(),
            inputs: inputs.clone(),
            operations: Vec::with_capacity(inputs.len()),
            source_bytes: 0,
            time_range: None,
            tally: Tally::default(),
            missing: Vec::new(),
            items: Vec::with_capacity(inputs.len()),
        };
        // Whatever comes with something that depends on the document there is
        // gets committed with it: that keeps the documents of a request in
        // their order, and in one split.
        let updates = inputs.iter().any(|input| matches!(input.action, Action::Update(_)));
        let depends = updates || inputs.iter().any(|input| input.condition.is_some());
        let mut found = Mapping::default();
        for (number, input) in inputs.iter().enumerate() {
            // Documents of time series have ids of their own.
            let made_up = || match mapper.series() {
                Some(_) => String::new(),
                None => ulid::Ulid::new().to_string().to_lowercase(),
            };
            let mut id = input.id.clone().unwrap_or_else(made_up);
            let prepared = match refused.get(&number) {
                Some(error) => Err(error.clone()),
                None => batch.prepare(&id, input, depends),
            };
            let refused_at = batch.tally.refused_at.take();
            // What updates bring is only seen when they are applied. What the
            // others do waits for that, to have its turn among them.
            let prepared = match (prepared, &refused_at) {
                (Err(_), Some(_)) if updates && mapper.series().is_none() => {
                    Ok(Prepared { brings: true, ..indexer::Write::Update.into() })
                }
                (prepared, _) => prepared,
            };
            let (outcome, error) = match prepared {
                Ok(Prepared { write, doc, ready, missing, brings, identity }) => {
                    if let Some(identity) = identity {
                        id = identity.id;
                    }
                    let brings = brings || updates && !missing.is_empty();
                    if !brings && !missing.is_empty() {
                        let is_other = found.contradicts(&missing);
                        if found.add_missing(&missing) || is_other || on_their_own {
                            batch.missing.push(Brought { by: number, what: What::Fields(missing) });
                        }
                    }
                    batch.source_bytes += input.raw.len();
                    let id = id.clone();
                    let input = number;
                    batch.operations.push(indexer::Operation { id, write, input, doc, ready, brings });
                    (Outcome::Created, None)
                }
                Err(e) => {
                    if let (Some(path), false) = (refused_at, batch.missing.is_empty()) {
                        batch.missing.push(Brought { by: number, what: What::Refused(path, e.clone()) });
                    }
                    (Outcome::Invalid, Some(e))
                }
            };
            batch.items.push(ItemResult { id, outcome, error, source: None, version: 0, seq_no: 0 });
        }
        batch
    }

    /// `depends` is whether what comes of any operation of the batch does so on
    /// the document there is.
    fn prepare(&mut self, id: &str, input: &DocInput, depends: bool) -> Result<Prepared> {
        let mapper = self.mapper.clone();
        if matches!(input.action, Action::Update(_)) {
            mapper.routing().check_update()?;
        }
        if mapper.hides_numbers() {
            check_without_numbers(input)?;
        }
        mapper.routing().check(id, input.routing.as_deref())?;
        let write = match (&input.action, &input.id) {
            (Action::Delete | Action::Update(_), None) => {
                return Err(Error::invalid("an _id is required to delete or update a document"));
            }
            (Action::Index | Action::Create, None) if mapper.series().is_none() => indexer::Write::New,
            (Action::Index, _) => indexer::Write::Replace,
            (Action::Create, _) => indexer::Write::Create,
            (Action::Delete, _) => {
                mapper.routing().check_known(id)?;
                indexer::Write::Delete
            }
            (Action::Update(update), _) => {
                if update.script.is_none() {
                    patch::check(&input.raw)?;
                }
                // Which fields that brings is seen when it is applied.
                return Ok(indexer::Write::Update.into());
            }
        };
        check_versions(&mapper, input.condition)?;
        if write == indexer::Write::Delete {
            // It may take a look at the document.
            let plain = !depends && !mapper.routing().matters();
            return Ok(if plain { write } else { indexer::Write::Update }.into());
        }
        if depends {
            let mut tally = self.tally.part();
            let built = build(&self.mapper, id, &input.raw, &input.templates, &mut tally);
            self.tally.refused_at = tally.refused_at;
            let Built { doc, vectors, times, missing, objects, identity } = built?;
            let document = indexer::Document { doc, vectors, objects };
            let ready = indexer::Ready { document, times, multi_valued: tally.multi_valued };
            let ready = missing.is_empty().then(|| ready.into());
            return Ok(Prepared { ready, missing, identity, ..indexer::Write::Update.into() });
        }
        let Built { mut doc, vectors, times, missing, objects, identity } =
            build(&self.mapper, id, &input.raw, &input.templates, &mut self.tally)?;
        if let Some(routing) = &input.routing {
            self.mapper.set_routing(&mut doc, routing);
        }
        self.time_range = indexer::merge_time_range(self.time_range, times);
        let doc = Some(indexer::Document { doc, vectors, objects });
        Ok(Prepared { doc, missing, identity, ..write.into() })
    }

    /// Operations left after refusing those that cannot be carried out.
    pub fn num_valid(&self) -> usize {
        self.operations.len()
    }
}

/// Refuses to write a version of the caller's where none are kept.
fn check_versions(mapper: &DocMapper, condition: Option<Condition>) -> Result<()> {
    if !matches!(condition, Some(Condition::External { .. })) || mapper.system_fields().is_some() {
        return Ok(());
    }
    let reason = "an index created by an earlier version of RuskDB does not keep versions: it has to be created \
                  again for them to be given";
    Err(Error::invalid(reason))
}

fn parse(raw: &str) -> Result<serde_json::Value> {
    serde_json::from_str(raw).map_err(|e| {
        let cause = Problem::bad("x_content_parse_exception", format!("malformed JSON: {e}"));
        let reason = format!("failed to parse: malformed JSON: {e}");
        Problem::bad("document_parsing_exception", reason).because(cause).into()
    })
}

/// What is to be done for an operation.
struct Prepared {
    write: indexer::Write,
    doc: Option<indexer::Document>,
    ready: Option<Box<indexer::Ready>>,
    /// What the mapping lacks of the document.
    missing: NewFields,
    /// Whether it is to be read again before anything is said of it.
    brings: bool,
    identity: Option<Identity>,
}

impl From<indexer::Write> for Prepared {
    fn from(write: indexer::Write) -> Self {
        let missing = NewFields::default();
        Self { write, doc: None, ready: None, missing, brings: false, identity: None }
    }
}

/// What is indexed for a JSON text.
fn build(
    mapper: &DocMapper,
    id: &str,
    raw: &str,
    chosen: &ChosenTemplates,
    tally: &mut Tally,
) -> Result<Built> {
    mapper.build_tracking(id, raw, &parse(raw)?, chosen, tally)
}

/// Times documents are prepared for an index that is deleted and recreated
/// under them before that is reported.
const MAX_PREPARATIONS: usize = 4;

/// Merges started over in one compaction before it gives up.
const MAX_MERGE_CONFLICTS: usize = 5;

struct IndexerHandle {
    /// Which index of this name it writes to.
    uuid: String,
    mappers: Arc<indexer::Mappers>,
    tx: mpsc::Sender<indexer::Batch>,
    task: JoinHandle<()>,
}

struct Inner {
    storage: Storage,
    metastore: Metastore,
    config: IngestConfig,
    indexers: Mutex<HashMap<String, Arc<IndexerHandle>>>,
    lookup: Arc<SplitLookup>,
    commits: mpsc::UnboundedSender<CommitReport>,
    compacting: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Per index, with the uuid of the one they are of.
    merges: Mutex<HashMap<String, (String, Merges)>>,
    /// When a batch last arrived, on any index.
    last_ingest: Mutex<std::time::Instant>,
}

/// The merges of splits this node has carried out for an index since it
/// started, and those it is at. Documents and bytes are those of the splits
/// that went in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Merges {
    pub done: u64,
    pub docs: u64,
    pub bytes: u64,
    pub elapsed: Duration,
    pub running: u64,
    pub running_docs: u64,
    pub running_bytes: u64,
}

/// A merge that is counted as running until this is dropped.
struct Running<'a> {
    inner: &'a Inner,
    index: &'a str,
    uuid: String,
    docs: u64,
    bytes: u64,
}

impl<'a> Running<'a> {
    fn new(inner: &'a Inner, index: &'a str, uuid: &str, inputs: &[SplitMeta]) -> Self {
        let docs = inputs.iter().map(|split| split.num_docs).sum();
        let bytes = inputs.iter().map(|split| split.size_bytes).sum();
        let mut all = inner.merges.lock();
        let entry = all.entry(index.to_string()).or_default();
        if entry.0 != uuid {
            *entry = (uuid.to_string(), Merges::default());
        }
        let merges = &mut entry.1;
        merges.running += 1;
        merges.running_docs += docs;
        merges.running_bytes += bytes;
        Self { inner, index, uuid: uuid.to_string(), docs, bytes }
    }

    fn change(&self, change: impl FnOnce(&mut Merges)) {
        let mut all = self.inner.merges.lock();
        // The index may have been deleted, and even created again.
        if let Some((uuid, merges)) = all.get_mut(self.index)
            && *uuid == self.uuid
        {
            change(merges);
        }
    }

    fn done(self, elapsed: Duration) {
        self.change(|merges| {
            merges.done += 1;
            merges.docs += self.docs;
            merges.bytes += self.bytes;
            merges.elapsed += elapsed;
        });
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.change(|merges| {
            merges.running -= 1;
            merges.running_docs -= self.docs;
            merges.running_bytes -= self.bytes;
        });
    }
}

#[derive(Clone)]
pub struct IngestService {
    inner: Arc<Inner>,
}

impl IngestService {
    pub fn new(storage: Storage, metastore: Metastore, config: IngestConfig) -> Self {
        let (commits, mut commit_rx) = mpsc::unbounded_channel::<CommitReport>();
        let lookup =
            Arc::new(SplitLookup::new(storage.clone(), metastore.clone(), config.split_cache.clone()));
        let inner = Arc::new(Inner {
            storage,
            metastore,
            config,
            indexers: Mutex::default(),
            lookup,
            commits,
            compacting: Mutex::default(),
            merges: Mutex::default(),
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
        Ok(self.indexer(index).await?.mappers.now())
    }

    /// Writes, deletes and updates documents, in any number, and returns what
    /// became of each once that is durable and visible to search.
    pub async fn write(&self, index: &str, docs: Vec<DocInput>) -> Result<Vec<ItemResult>> {
        self.write_on(index, docs, Terms::default()).await
    }

    pub async fn write_on(
        &self,
        index: &str,
        docs: impl Into<Arc<Vec<DocInput>>>,
        terms: Terms<'_>,
    ) -> Result<Vec<ItemResult>> {
        let docs = docs.into();
        // Looked up afresh before saying no: it may be allowed again.
        if let Some(known) = self.inner.metastore.cached(index).filter(|known| !known.deleted)
            && known.check(Access::Write).is_err()
        {
            self.inner.metastore.refresh(index).await?.check(Access::Write)?;
        }
        for last in (0..MAX_PREPARATIONS).rev().map(|left| left == 0) {
            let (mapper, batch) = self.prepare(index, terms, &docs).await?;
            // Refused by the mapping, which may be that of an index deleted
            // and recreated through another node a moment ago.
            if !last && batch.num_valid() < docs.len() {
                self.inner.metastore.refresh(index).await?;
                if !Arc::ptr_eq(&self.mapper(index).await?, &mapper) {
                    continue;
                }
            }
            match self.carry_out(index, batch, terms.together).await {
                Err(Error::Unavailable(_)) if !last && !Arc::ptr_eq(&self.mapper(index).await?, &mapper) => {}
                result => return result,
            }
        }
        Err(publish::recreated(index))
    }

    /// Prepares documents, after adding to the mapping what they bring that
    /// is new.
    async fn prepare(
        &self,
        index: &str,
        terms: Terms<'_>,
        docs: &Arc<Vec<DocInput>>,
    ) -> Result<(Arc<DocMapper>, PreparedBatch)> {
        let (mut docs, mut refused) = (docs.clone(), Arc::new(HashMap::new()));
        let mut on_their_own = false;
        for growths in 0.. {
            let handle = self.indexer(index).await?;
            let (uuid, mapper) = (handle.uuid.clone(), handle.mappers.now());
            drop(handle);
            if terms.uuid.is_some_and(|meant| meant != uuid) {
                return Err(Error::NotFound(format!("index [{index}]")));
            }
            if growths == 0 && terms.copies && mapper.series().is_some() {
                let written = Arc::make_mut(&mut docs).iter_mut();
                written.filter(|doc| doc.action != Action::Delete).for_each(|doc| doc.id = None);
            }
            // Parsing and analysis are CPU-bound; keep them off the reactor.
            let batch = {
                let (mapper, docs, refused) = (mapper.clone(), docs.clone(), refused.clone());
                let prepare = move || PreparedBatch::without(&mapper, docs, &refused, on_their_own);
                tokio::task::spawn_blocking(prepare).await.map_err(Error::internal)?
            };
            if batch.missing.is_empty() {
                return Ok((mapper, batch));
            }
            let mut more = HashMap::new();
            if growths < growth::MAX_GROWTHS {
                let last_rounds = growths >= growth::MAX_GROWTHS / 2;
                let grown =
                    growth::grow(&self.inner.metastore, index, &uuid, &batch.missing, last_rounds).await?;
                more = grown.refused.into_iter().map(|(at, why)| (batch.missing[at].by, why)).collect();
            } else {
                let fields = batch.missing.iter().filter(|brought| brought.what.is_fields());
                more.extend(fields.map(|brought| (brought.by, growth::never_settled())));
            }
            on_their_own |= !more.is_empty();
            // What was refused before anything new came stays so: documents are
            // taken in order.
            let before = batch.items.iter().take(batch.missing[0].by).enumerate();
            more.extend(before.filter_map(|(number, item)| Some((number, item.error.clone()?))));
            Arc::make_mut(&mut refused).extend(more);
        }
        unreachable!("there are only so many documents to refuse")
    }

    /// Carries out a batch and returns once that is durable and searchable.
    pub async fn ingest(&self, index: &str, batch: PreparedBatch) -> Result<Vec<ItemResult>> {
        self.carry_out(index, batch, None).await
    }

    async fn carry_out(
        &self,
        index: &str,
        batch: PreparedBatch,
        together: Option<&Together>,
    ) -> Result<Vec<ItemResult>> {
        let PreparedBatch { mapper, inputs, operations, source_bytes, time_range, tally, mut items, .. } =
            batch;
        if operations.is_empty() {
            return Ok(items);
        }
        *self.inner.last_ingest.lock() = std::time::Instant::now();
        let (ack, done) = oneshot::channel();
        // Hold only a sender, and only while sending: a caller waiting for
        // its commit must not keep the indexer from being shut down, since
        // shutting down is what flushes it.
        let handle = self.indexer(index).await?;
        if !handle.mappers.include(&mapper) {
            return Err(publish::recreated(index));
        }
        let (tx, uuid) = (handle.tx.clone(), handle.uuid.clone());
        let given = mapper.series().is_some().then(|| (mapper.clone(), inputs.clone()));
        drop(handle);
        let batch = indexer::Batch {
            mapper,
            operations,
            inputs,
            source_bytes,
            time_range,
            multi_valued: tally.multi_valued,
            together: together.cloned(),
            ack,
        };
        tx.send(batch).await.map_err(|_| Error::Internal(format!("indexer for [{index}] has stopped")))?;
        drop(tx);
        let done =
            done.await.map_err(|_| Error::Internal(format!("indexer for [{index}] dropped the batch")))?;
        // Nothing was written, so the caller may try all of it again.
        if let Some(Err(error)) = done.first()
            && done.iter().all(|done| done.is_err())
        {
            return Err((**error).clone());
        }
        let valid = items.iter_mut().enumerate().filter(|(_, item)| item.error.is_none());
        for ((number, item), done) in valid.zip(done) {
            let done = done.unwrap_or_else(|error| indexer::Done {
                error: Some((*error).clone()),
                ..Outcome::Failed.into()
            });
            item.outcome = done.outcome;
            item.source = done.source;
            item.version = done.version;
            item.seq_no = done.seq_no.after(0);
            item.error = match done.outcome {
                Outcome::Exists => {
                    let why = format!("document already exists (current version [{}])", done.version);
                    // Ids of time series say little to who reads the error.
                    let known_as = given.as_ref().and_then(|(mapper, inputs)| {
                        let built = build(
                            mapper,
                            &item.id,
                            &inputs[number].raw,
                            &ChosenTemplates::new(),
                            &mut Tally::default(),
                        );
                        Some(format!("{}][{}", item.id, built.ok()?.identity?.name()))
                    });
                    Some(publish::conflict(index, &uuid, known_as.as_deref().unwrap_or(&item.id), why))
                }
                _ => done.error,
            };
        }
        Ok(items)
    }

    async fn indexer(&self, index: &str) -> Result<Arc<IndexerHandle>> {
        // An indexer outlives its index when documents arrive while it is
        // being deleted, here or on another node. It is only good for the
        // index it was started for, not for a later one of the same name.
        let known = |manifest: &Manifest| {
            let indexers = self.inner.indexers.lock();
            indexers.get(index).filter(|handle| handle.uuid == manifest.uuid).cloned()
        };
        if let Some(manifest) = self.inner.metastore.cached(index).filter(|manifest| !manifest.deleted)
            && let Some(handle) = known(&manifest)
        {
            handle.mappers.follow(&manifest)?;
            return Ok(handle);
        }
        let manifest = self.inner.metastore.manifest(index, Duration::from_secs(1)).await?;
        let mappers = Arc::new(indexer::Mappers::new(&manifest)?);
        let mut indexers = self.inner.indexers.lock();
        if let Some(handle) = indexers.get(index)
            && handle.uuid == manifest.uuid
        {
            handle.mappers.follow(&manifest)?;
            return Ok(handle.clone());
        }
        let (tx, rx) = mpsc::channel(64);
        let ctx = indexer::IndexerContext {
            index: index.to_string(),
            uuid: manifest.uuid.clone(),
            mappers: mappers.clone(),
            lookup: self.inner.lookup.clone(),
            storage: self.inner.storage.clone(),
            metastore: self.inner.metastore.clone(),
            config: self.inner.config.clone(),
            on_commit: self.inner.commits.clone(),
        };
        let handle = Arc::new(IndexerHandle {
            uuid: manifest.uuid.clone(),
            mappers,
            tx,
            task: tokio::spawn(indexer::run(ctx, rx)),
        });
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
        self.inner.merges.lock().remove(index);
        self.inner.lookup.close_all().await;
    }

    /// What this node has merged of an index.
    pub fn merges(&self, manifest: &Manifest) -> Merges {
        let all = self.inner.merges.lock();
        let of_index = all.get(&manifest.config.name).filter(|(uuid, _)| *uuid == manifest.uuid);
        of_index.map(|(_, merges)| *merges).unwrap_or_default()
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
    /// policy's target size allows, whatever the tiers say, and drops deleted
    /// documents. For an explicit request to compact. What is written after
    /// the call is left alone, or it would not end while documents arrive.
    pub async fn force_merge(&self, index: &str) -> Result<Vec<MergeReport>> {
        let Some(policy) = self.inner.config.compaction.clone() else {
            return Ok(Vec::new());
        };
        let slot = self.compaction_slot(index);
        let _held = slot.lock().await;
        let manifest = self.inner.metastore.manifest(index, Duration::ZERO).await?;
        let present = manifest.splits.iter().map(|s| s.id.clone()).collect();
        self.compact_with(index, &policy, MergePolicy::plan_all, Some(present)).await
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
        self.compact_with(index, &policy, MergePolicy::plan_quiet, None).await.map(|_| ())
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
        self.compact_with(index, policy, MergePolicy::plan, None).await
    }

    /// Runs the merges `plan` asks for until it asks for none. With `only`,
    /// just these splits and what they are merged into are considered, and
    /// what was merged is not rewritten for the sake of later deletions: so
    /// every merge leaves fewer to do.
    async fn compact_with(
        &self,
        index: &str,
        policy: &MergePolicy,
        plan: fn(&MergePolicy, &[SplitMeta]) -> Vec<Vec<SplitMeta>>,
        mut only: Option<HashSet<String>>,
    ) -> Result<Vec<MergeReport>> {
        let inner = &self.inner;
        let mut reports = Vec::new();
        let mut conflicts = 0;
        let mut made: HashSet<String> = HashSet::new();
        'planning: loop {
            let manifest = inner.metastore.manifest(index, Duration::ZERO).await?;
            let mut splits = manifest.splits.clone();
            splits.retain(|s| only.as_ref().is_none_or(|only| only.contains(&s.id)));
            let mut plans = plan(policy, &splits);
            if only.is_some() {
                plans.retain(|inputs| inputs.len() > 1 || inputs.iter().any(|s| !made.contains(&s.id)));
            }
            if plans.is_empty() {
                break;
            }
            for inputs in plans {
                let running = Running::new(inner, index, &manifest.uuid, &inputs);
                let merged = merge_splits(
                    &inner.storage,
                    &inner.metastore,
                    index,
                    &inputs,
                    &inner.config.data_dir,
                    MergeOptions {
                        segment_target_docs: policy.segment_target_docs,
                        concurrent_merges: self.concurrent_merges(),
                        split_cache: inner.config.split_cache.as_deref(),
                        lookup: Some(&inner.lookup),
                    },
                )
                .await;
                let report = match merged {
                    Ok(report) => report,
                    // The index changed too much under the merge. Look at
                    // what it is now.
                    Err(Error::Conflict(_) | Error::Unavailable(_)) if conflicts < MAX_MERGE_CONFLICTS => {
                        conflicts += 1;
                        continue 'planning;
                    }
                    // Someone else is merging or replacing all of it. That is
                    // nothing the caller could put right.
                    Err(Error::Conflict(_) | Error::Unavailable(_)) => break 'planning,
                    Err(e) => {
                        // Its files may have been removed under it, by
                        // deleting the index or by a merge on another node.
                        let now = inner.metastore.refresh(index).await?;
                        let is_there = |i: &SplitMeta| now.splits.iter().any(|s| s.view() == i.view());
                        if conflicts < MAX_MERGE_CONFLICTS && !inputs.iter().all(is_there) {
                            conflicts += 1;
                            continue 'planning;
                        }
                        return Err(e);
                    }
                };
                running.done(report.elapsed);
                if let Some(only) = &mut only {
                    inputs.iter().for_each(|input| _ = only.remove(&input.id));
                    only.insert(report.split_id.clone());
                    made.insert(report.split_id.clone());
                }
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
