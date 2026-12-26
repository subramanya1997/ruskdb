//! Partial updates and conditional writes: working out what a document
//! becomes, and publishing it only if nobody changed the document meanwhile.
//!
//! What they lead to depends on the document there is, which is only known
//! when their batch is committed. So for each id an update names, a
//! commit takes everything the batch does with that id, in order, applies it
//! to the live document, and publishes the result on the condition that the
//! same document is still the live one. If it is not, another commit got in
//! between, here or on another node, and the same is done again with what
//! there is now. Nothing is ever lost or applied to an old version, and any
//! number of updates of one document in one batch cost one new document.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::StreamExt;
use parking_lot::Mutex;
use ruskdb_common::{Error, Problem, Result, Routing};
use ruskdb_split::{
    Built, ChosenTemplates, DocMapper, DocNumbers, Names, ROUTING_FIELD, ScriptClock, SourceVectors, Tally,
    read_error,
};
use tantivy::indexer::UserOperation;
use tantivy::{DocAddress, Searcher, TantivyDocument};
use tokio::sync::{Semaphore, oneshot};

use crate::growth::{Brought, MAX_GROWTHS, What, grow, never_settled};
use crate::ids::Opened;
use crate::indexer::{self, Document, Done, Draft, IndexerContext, Ready, SeqNo, merge_time_range};
use crate::patch::merge;
use crate::publish::{
    Change, Expected, KNOWN_FOR, NewVersion, Place, WrittenIds, conflict, in_index, live_places, recreated,
};
use crate::scripted::{ScriptTime, Subject, Verdict};
use crate::{
    Action, Condition, DocInput, Finished, MAX_RETURNED_BYTES, NewRouting, Outcome, PRIMARY_TERM, Unfinished,
    Update, Upsert, build, check_versions,
};

/// How often the documents may turn out to have changed before the updates
/// are reported as conflicts.
const MAX_ROUNDS: usize = 32;

/// Documents read and rewritten one after the other.
const CHUNK: usize = 32;

/// Bytes of documents a chunk may hold back until those before it are
/// written. Equally good hits come in the order of the request, but not if
/// that needs more memory than this.
const HELD_BYTES: usize = 1 << 20;

/// Documents read at once from splits this node has no copy of. Each read
/// then mostly waits for the bucket.
const READS_AT_ONCE: usize = 32;

/// Something a batch does with an id, and whom to tell what came of it.
pub(crate) struct Step {
    pub inputs: Arc<Vec<DocInput>>,
    pub input: usize,
    pub waiter: usize,
    pub place: usize,
    /// The document it writes, if that has been made. The first round takes
    /// it, and any other makes it again.
    pub ready: Mutex<Option<Box<Ready>>>,
    /// Whether a document it writes brought fields when it was first read.
    pub brings: bool,
}

/// The caller of a step, and its place among what that asked for.
type Turn = (usize, usize);

impl Step {
    fn turn(&self) -> Turn {
        (self.waiter, self.place)
    }
}

/// Everything a batch does with one id, in order.
pub(crate) struct Chain {
    pub id: String,
    pub steps: Vec<Step>,
}

/// What a chain comes to, given the documents that were live.
struct Worked {
    done: Vec<Done>,
    /// What it leaves. `None` if everything stays as it is.
    change: Option<Change>,
    /// What its steps have to do with fields that the mapping lacks. Any that
    /// can be added have to be before.
    brought: Vec<(Turn, What)>,
}

impl Worked {
    fn lacks_fields(&self) -> bool {
        self.brought.iter().any(|(_, what)| what.is_fields())
    }
}

/// What came of a round.
enum Round {
    Published {
        /// The chains, in their order.
        worked: Vec<Worked>,
        /// The ids whose documents had changed by then, for which nothing was
        /// done.
        refused: HashSet<String>,
        first_seq_no: u64,
    },
    /// Nothing: the documents had changed before they could be read.
    Outrun,
    /// Nothing, for want of fields that these steps bring, in their order.
    Lacking(Vec<Turn>, Vec<Brought>),
}

/// What came of each step: the waiter, the place among its documents, and
/// the result.
pub(crate) type Results = Vec<(usize, usize, Result<Done, Arc<Error>>)>;

/// The updates of an index that wait to be committed. Whatever gathers here
/// while earlier ones are worked on becomes one commit.
pub(crate) struct Updates {
    waiting: Mutex<Vec<Job>>,
    /// Bounds the commits in flight.
    turns: Semaphore,
}

/// The updates of one batch.
struct Job {
    chains: Vec<Chain>,
    /// How many callers the batch has.
    waiters: usize,
    tell: oneshot::Sender<Results>,
}

impl Updates {
    pub fn new(at_once: usize) -> Self {
        Self { waiting: Mutex::default(), turns: Semaphore::new(at_once) }
    }

    /// Carries out the updates of a batch with this many `waiters`.
    pub async fn commit(&self, ctx: &Arc<IndexerContext>, chains: Vec<Chain>, waiters: usize) -> Results {
        if chains.is_empty() {
            return Results::new();
        }
        let steps: Vec<(usize, usize)> =
            chains.iter().flat_map(|chain| &chain.steps).map(|step| (step.waiter, step.place)).collect();
        let (tell, told) = oneshot::channel();
        self.waiting.lock().push(Job { chains, waiters, tell });
        let turn = self.turns.acquire().await.expect("semaphore is never closed");
        // Nothing, if another took these along.
        let jobs = std::mem::take(&mut *self.waiting.lock());
        if !jobs.is_empty() {
            commit_together(ctx, jobs).await;
        }
        drop(turn);
        told.await.unwrap_or_else(|_| {
            let error = Arc::new(Error::internal("an update was abandoned"));
            steps.into_iter().map(|(waiter, place)| (waiter, place, Err(error.clone()))).collect()
        })
    }
}

/// Commits several batches as if they had been one, in their order.
async fn commit_together(ctx: &Arc<IndexerContext>, jobs: Vec<Job>) {
    // The waiters are numbered through. This is where those of a job start.
    let mut starts = Vec::with_capacity(jobs.len());
    let mut tell = Vec::with_capacity(jobs.len());
    let mut next = 0;
    let mut chains: Vec<Chain> = Vec::new();
    let mut known: HashMap<String, usize> = HashMap::new();
    for job in jobs {
        for mut chain in job.chains {
            chain.steps.iter_mut().for_each(|step| step.waiter += next);
            match known.get(&chain.id) {
                Some(place) => chains[*place].steps.append(&mut chain.steps),
                None => {
                    known.insert(chain.id.clone(), chains.len());
                    chains.push(chain);
                }
            }
        }
        starts.push(next);
        tell.push((job.tell, Results::new()));
        next += job.waiters;
    }
    for (waiter, place, result) in commit(ctx, chains).await {
        let job = starts.partition_point(|start| *start <= waiter) - 1;
        tell[job].1.push((waiter - starts[job], place, result));
    }
    for (tell, results) in tell {
        let _ = tell.send(results);
    }
}

async fn commit(ctx: &Arc<IndexerContext>, chains: Vec<Chain>) -> Results {
    fn tell(results: &mut Results, chain: &Chain, done: Vec<Result<Done, Arc<Error>>>) {
        let steps = chain.steps.iter().zip(done);
        results.extend(steps.map(|(step, done)| (step.waiter, step.place, done)));
    }
    let mut results = Results::new();
    let mut chains: Vec<Arc<Chain>> = chains.into_iter().map(Arc::new).collect();
    // A document stands where it was written last.
    chains.sort_by_key(|chain| chain.steps.last().map(|step| (step.waiter, step.place)));
    let (mut growths, mut refused_steps) = (0, Arc::new(HashMap::new()));
    let script_time = ScriptTime::new(chains.iter().flat_map(|chain| &chain.steps).map(|step| step.waiter));
    let script_time = Arc::new(script_time);
    for round in 0..MAX_ROUNDS {
        if chains.is_empty() {
            break;
        }
        let returned = Returned::so_far(&chains, &results);
        let limits = Allowances { returned, script_time: script_time.clone() };
        let mut ran = run_round(ctx, chains.clone(), limits, refused_steps.clone(), round > 0).await;
        if let Ok(Round::Lacking(turns, brought)) = &ran {
            growths += 1;
            match map_fields(ctx, brought, growths).await {
                Ok(refused) => Arc::make_mut(&mut refused_steps)
                    .extend(refused.into_iter().map(|(number, why)| (turns[number], why))),
                Err(error) => ran = Err(error),
            }
        }
        match ran {
            Ok(Round::Published { worked, refused, first_seq_no }) => {
                let mut left = Vec::new();
                for (chain, worked) in chains.into_iter().zip(worked) {
                    if refused.contains(&chain.id) {
                        left.push(chain);
                    } else {
                        let known = |done: Done| Done {
                            seq_no: SeqNo::Known(done.seq_no.after(first_seq_no)),
                            ..done
                        };
                        tell(
                            &mut results,
                            &chain,
                            worked.done.into_iter().map(|done| Ok(known(done))).collect(),
                        );
                    }
                }
                chains = left;
            }
            Ok(Round::Outrun | Round::Lacking(..)) => {}
            Err(error) => {
                let error = Arc::new(error);
                for chain in chains {
                    tell(&mut results, &chain, chain.steps.iter().map(|_| Err(error.clone())).collect());
                }
                return results;
            }
        }
        if !chains.is_empty() {
            tracing::debug!(index = %ctx.index, round, documents = chains.len(), "changed meanwhile, once more");
        }
    }
    for chain in chains {
        let error = conflict(&ctx.index, &ctx.uuid, &chain.id, "others kept changing the document");
        let conflict = || Done { error: Some(error.clone()), ..Outcome::Conflict.into() };
        tell(&mut results, &chain, chain.steps.iter().map(|_| Ok(conflict())).collect());
    }
    results
}

/// Adds to the mapping what was brought. Returns what cannot be added, by its
/// number, and why.
async fn map_fields(
    ctx: &IndexerContext,
    brought: &[Brought],
    growths: usize,
) -> Result<HashMap<usize, Error>> {
    if growths > MAX_GROWTHS {
        let fields = brought.iter().enumerate().filter(|(_, brought)| brought.what.is_fields());
        return Ok(fields.map(|(number, _)| (number, never_settled())).collect());
    }
    let last_rounds = growths > MAX_GROWTHS / 2;
    let grown = grow(&ctx.metastore, &ctx.index, &ctx.uuid, brought, last_rounds).await?;
    let manifest = match grown.manifest {
        Some(manifest) => manifest,
        None => ctx.metastore.manifest(&ctx.index, KNOWN_FOR).await?,
    };
    if manifest.uuid == ctx.uuid {
        ctx.mappers.follow(&manifest)?;
    }
    Ok(grown.refused)
}

/// The place of each step among all of them, which is that of the operation in
/// its request, chain by chain. And where the steps of each chain begin.
fn places_of_steps(chains: &[Arc<Chain>]) -> (Vec<u64>, Vec<usize>) {
    let steps = || chains.iter().flat_map(|chain| &chain.steps).map(|step| (step.waiter, step.place));
    let mut in_order: Vec<(usize, (usize, usize))> = steps().enumerate().collect();
    in_order.sort_unstable_by_key(|(_, asked)| *asked);
    let mut places = vec![0; in_order.len()];
    for (place, (step, _)) in (0..).zip(in_order) {
        places[step] = place;
    }
    let mut firsts = Vec::with_capacity(chains.len());
    let mut next = 0;
    for chain in chains {
        firsts.push(next);
        next += chain.steps.len();
    }
    (places, firsts)
}

/// Works out the chains and publishes what comes of them. The documents of
/// `refused_steps` are not to be written, for the fields they bring.
async fn run_round(
    ctx: &Arc<IndexerContext>,
    chains: Vec<Arc<Chain>>,
    limits: Allowances,
    refused_steps: Arc<HashMap<Turn, Error>>,
    look_again: bool,
) -> Result<Round> {
    // An old manifest will do for a start: using one is noticed.
    let max_age = if look_again { Duration::ZERO } else { KNOWN_FOR };
    let base = ctx.metastore.manifest(&ctx.index, max_age).await?;
    if base.uuid != ctx.uuid {
        return Err(recreated(&ctx.index));
    }
    let publisher = ctx.publisher();
    let mut ids: Vec<String> = chains.iter().map(|chain| chain.id.clone()).collect();
    // Lookups want them so.
    ids.sort_unstable();
    let ids = Arc::new(ids);
    let mut found = HashMap::new();
    publisher.look_up(&base, &ids, &mut found).await?;
    let Some(deleted) = publisher.deleted_of(&base, &found).await? else { return Ok(Round::Outrun) };
    let mut live = live_places(&found, &deleted, |_| true);
    let places: Vec<Vec<Place>> =
        chains.iter().map(|chain| live.remove(chain.id.as_str()).unwrap_or_default()).collect();
    drop(live);
    let deleted_versions: Vec<Option<u64>> = match base.tombstones.is_empty() {
        true => vec![None; chains.len()],
        false => chains.iter().map(|chain| base.deleted_version(&chain.id)).collect(),
    };
    let expected = places
        .iter()
        .zip(&deleted_versions)
        .map(|(places, version)| Expected { places: places.clone(), deleted_version: Some(*version) });
    let expected: HashMap<String, Expected> =
        chains.iter().map(|chain| chain.id.clone()).zip(expected).collect();
    let (step_places, first_steps) = places_of_steps(&chains);
    let operations = step_places.len() as u64;

    let waiters: HashSet<usize> = chains.iter().flat_map(|c| &c.steps).map(|step| step.waiter).collect();
    let at_once = ctx.config.writer_threads.max(1);
    let at_once = match deleted.iter().all(|(split, _)| ctx.lookup.is_local(&ctx.index, split)) {
        true => at_once,
        false => at_once.max(READS_AT_ONCE),
    };
    let working = async {
        let mut splits = HashMap::new();
        for (split, _) in &deleted {
            splits.insert(split.id.clone(), ctx.lookup.opened(&ctx.index, split).await?);
        }
        let (ctx, draft) = (ctx.clone(), Mutex::default());
        let worker = Arc::new(Worker {
            mapper: ctx.mappers.now(),
            ctx,
            chains: chains.clone(),
            places,
            deleted_versions,
            step_places,
            first_steps,
            splits,
            vectors: Mutex::default(),
            limits,
            refused_steps,
            clock: Arc::default(),
            draft,
        });
        let chunks =
            (0..worker.chains.len()).step_by(CHUNK).map(|start| {
                let worker = worker.clone();
                async move {
                    tokio::task::spawn_blocking(move || worker.run(start)).await.map_err(Error::internal)?
                }
            });
        let mut chunks = futures::stream::iter(chunks).buffered(at_once).enumerate();
        let (mut all, mut held, mut outcome) =
            (Vec::with_capacity(worker.chains.len()), Held::default(), Ok(()));
        // All of them, also if one fails: none may still be writing then.
        while let Some((number, chunk)) = chunks.next().await {
            let written = match chunk {
                _ if outcome.is_err() => continue,
                Err(error) => Err(error),
                Ok((worked, more)) => {
                    all.extend(worked);
                    held.extend(more);
                    let is_last = (number + 1) * CHUNK >= worker.chains.len();
                    if held.is_full() || is_last {
                        let (worker, held) = (worker.clone(), std::mem::take(&mut held));
                        let writing = tokio::task::spawn_blocking(move || worker.write(held));
                        writing.await.map_err(Error::internal).flatten()
                    } else {
                        Ok(())
                    }
                }
            };
            outcome = outcome.and(written);
        }
        outcome?;
        let draft = worker.draft.lock().take();
        Ok::<_, Error>((all, draft))
    };
    let (mut worked, draft): (Vec<Worked>, _) = match working.await {
        Ok(done) => done,
        // The splits may have been removed, by a merge or with the index.
        Err(_) if publisher.is_outdated(&base).await? => return Ok(Round::Outrun),
        Err(e) => return Err(e),
    };
    if worked.iter().any(Worked::lacks_fields) {
        let brought = worked.iter_mut().map(|worked| std::mem::take(&mut worked.brought)).enumerate();
        let mut brought: Vec<(Turn, Brought)> = brought
            .flat_map(|(by, all)| all.into_iter().map(move |(turn, what)| (turn, Brought { by, what })))
            .collect();
        brought.sort_by_key(|(turn, _)| *turn);
        let (turns, brought) = brought.into_iter().unzip();
        return Ok(Round::Lacking(turns, brought));
    }
    let changes = chains.iter().zip(&worked);
    let changes = changes.filter_map(|(chain, worked)| Some((chain.id.clone(), worked.change?)));
    let written = WrittenIds { expected, changes: changes.collect(), ids, operations };
    let published = indexer::publish(ctx, draft, &written, found, waiters.len()).await?;
    Ok(Round::Published { worked, refused: published.refused, first_seq_no: published.first_seq_no })
}

/// The bytes of documents that each caller gets back, by its number. One
/// large document updated over and over adds up quickly.
struct Returned(HashMap<usize, AtomicUsize>);

impl Returned {
    /// What those with `chains` left get back according to `results`.
    fn so_far(chains: &[Arc<Chain>], results: &Results) -> Self {
        let waiters = chains.iter().flat_map(|chain| &chain.steps).map(|step| step.waiter);
        let mut returned: HashMap<usize, AtomicUsize> =
            waiters.map(|waiter| (waiter, AtomicUsize::new(0))).collect();
        for (waiter, _, result) in results {
            let source = result.as_ref().ok().and_then(|done| done.source.as_ref());
            if let (Some(source), Some(bytes)) = (source, returned.get_mut(waiter)) {
                *bytes.get_mut() += source.len();
            }
        }
        Self(returned)
    }

    fn add(&self, waiter: usize, bytes: usize) -> Result<()> {
        if self.0[&waiter].fetch_add(bytes, Ordering::Relaxed) + bytes > MAX_RETURNED_BYTES {
            self.0[&waiter].fetch_sub(bytes, Ordering::Relaxed);
            return Err(Error::invalid(format!(
                "not updated: the documents to return would exceed {} MiB; ask for less of them as [_source]",
                MAX_RETURNED_BYTES >> 20
            )));
        }
        Ok(())
    }
}

/// How much more each caller may ask for.
struct Allowances {
    returned: Returned,
    script_time: Arc<ScriptTime>,
}

/// The part of a round that keeps cores busy.
struct Worker {
    ctx: Arc<IndexerContext>,
    mapper: Arc<DocMapper>,
    chains: Vec<Arc<Chain>>,
    /// Where the live documents of each chain's id are.
    places: Vec<Vec<Place>>,
    /// The versions of the deletions that are remembered of each.
    deleted_versions: Vec<Option<u64>>,
    /// The places of all steps among the operations of the commit, chain by
    /// chain, and where those of each chain begin.
    step_places: Vec<u64>,
    first_steps: Vec<usize>,
    splits: HashMap<String, Opened>,
    /// The vectors of those of their segments, by split and segment, that
    /// have been needed for documents whose source lacks them.
    vectors: Mutex<HashMap<(String, String), Arc<SourceVectors>>>,
    limits: Allowances,
    /// Steps whose documents are refused for the fields they bring, and why.
    refused_steps: Arc<HashMap<Turn, Error>>,
    /// For scripts that make fields.
    clock: Arc<ScriptClock>,
    /// The new documents. `None` as long as there are none.
    draft: Mutex<Option<Draft>>,
}

/// New documents that are to be written, in this order.
#[derive(Default)]
struct Held {
    documents: Vec<(Option<u64>, Document)>,
    source_bytes: usize,
    time_range: Option<(i64, i64)>,
    multi_valued: BTreeSet<String>,
}

impl Held {
    fn extend(&mut self, more: Self) {
        self.documents.extend(more.documents);
        self.source_bytes += more.source_bytes;
        self.time_range = merge_time_range(self.time_range, more.time_range);
        self.multi_valued.extend(more.multi_valued);
    }

    fn is_full(&self) -> bool {
        self.documents.len() >= indexer::TOGETHER || self.source_bytes >= HELD_BYTES
    }
}

impl Worker {
    /// Works out the chains from `start` to the end of the chunk. Returns
    /// the documents that are left to be written as well.
    fn run(&self, start: usize) -> Result<(Vec<Worked>, Held)> {
        let end = (start + CHUNK).min(self.chains.len());
        let mut out = Vec::with_capacity(end - start);
        let (mut tally, mut held) = (Tally::part_of(&self.clock), Held::default());
        for number in start..end {
            let chain = &self.chains[number];
            // Only updates look at what a document says.
            let updates = |step: &Step| matches!(step.inputs[step.input].action, Action::Update(_));
            let read = chain.steps.iter().any(updates);
            // An index from before ids were unique may hold several. The
            // newest counts; writing deletes them all.
            let live = self.places[number].last().map(|place| self.live(place, read)).transpose()?;
            let there = There { live, deleted_version: self.deleted_versions[number] };
            let context = Context {
                index: &self.ctx.index,
                uuid: &self.ctx.uuid,
                mapper: &self.mapper,
                limits: &self.limits,
                refused_steps: &self.refused_steps,
                places: &self.step_places[self.first_steps[number]..],
            };
            let mut brought = Vec::new();
            let (done, end) = work_out(&context, chain, there, &mut tally, &mut brought);
            let change = match &end {
                End::Kept => None,
                End::Removed(change) | End::Written { change, .. } => Some(*change),
            };
            let worked = Worked { done, change, brought };
            if let End::Written { mut document, times, bytes, routing, change } = end
                && !worked.lacks_fields()
            {
                if let Some(place) = change.place {
                    self.mapper.set_place(&mut document.doc, place);
                }
                if let Some(routing) = &routing {
                    self.mapper.set_routing(&mut document.doc, routing);
                }
                held.source_bytes += bytes;
                held.time_range = merge_time_range(held.time_range, times);
                held.documents.push((change.place, document));
                if held.source_bytes >= HELD_BYTES {
                    self.write(std::mem::take(&mut held))?;
                }
            }
            out.push(worked);
        }
        held.multi_valued.extend(tally.multi_valued);
        Ok((out, held))
    }

    fn write(&self, mut held: Held) -> Result<()> {
        let (writer, spool) = {
            let mut draft = self.draft.lock();
            if draft.is_none() && held.documents.is_empty() {
                return Ok(());
            }
            if draft.is_none() {
                *draft = Some(indexer::open(&self.ctx, self.mapper.clone())?);
            }
            let draft = draft.as_mut().expect("opened above");
            draft.source_bytes += held.source_bytes;
            draft.time_range = merge_time_range(draft.time_range, held.time_range);
            draft.multi_valued.extend(held.multi_valued);
            for (place, document) in &mut held.documents {
                if let Some(place) = place.filter(|_| !document.objects.is_empty()) {
                    draft.objects.insert(place, std::mem::take(&mut document.objects));
                }
            }
            (draft.writer.clone(), draft.vectors.clone())
        };
        let mut documents = held.documents;
        // The last step of a chain need not be one that writes.
        documents.sort_by_key(|(place, _)| *place);
        let mut together = Vec::with_capacity(documents.len());
        for (place, Document { doc, vectors, .. }) in documents {
            if let (Some(place), false) = (place, vectors.is_empty()) {
                spool.lock().add(place, vectors)?;
            }
            together.push(UserOperation::Add(doc));
        }
        writer.run(together).map_err(|e| Error::Index(e.to_string()))?;
        Ok(())
    }

    /// What is kept of a document, together with the vectors that its source
    /// lacks. Without them the new document would have none.
    fn source(&self, doc: &TantivyDocument, searcher: &Searcher, place: &Place) -> Result<Option<String>> {
        let open = || {
            let key = (place.split.clone(), place.segment.clone());
            let known = self.vectors.lock().get(&key).cloned();
            Ok(match known {
                Some(vectors) => vectors,
                None => {
                    let vectors = SourceVectors::open(searcher.index().directory(), &place.segment)?;
                    self.vectors.lock().entry(key).or_insert(Arc::new(vectors)).clone()
                }
            })
        };
        let source = self.mapper.source_of(doc, place.doc, |_| true, open)?;
        let Some(source) = source else { return Ok(None) };
        let left_out = self.mapper.left_out();
        if left_out.is_empty() {
            return Ok(Some(source.into_owned()));
        }
        let vectors = open()?;
        let vector = |name: &str| vectors.own().field(name).map_or(Ok(None), |field| field.of(place.doc));
        let source = self.mapper.put_back(&source, self.mapper.held_apart(doc), left_out, vector)?;
        Ok(Some(source.into_owned()))
    }

    /// The document at a place, with its JSON and its routing value if those
    /// are to be `read`.
    fn live(&self, place: &Place, read: bool) -> Result<Now<'static>> {
        let gone = || Error::Index(format!("split {} has no segment {}", place.split, place.segment));
        let Opened { searcher, numbers } = self.splits.get(&place.split).ok_or_else(gone)?;
        let segments = searcher.segment_readers();
        let ordinal =
            segments.iter().position(|s| s.segment_id().uuid_string() == place.segment).ok_or_else(gone)?;
        let segment = &segments[ordinal];
        let DocNumbers { version, seq_no } = numbers.of(segment)?.get(place.doc);
        let mut now = Now { raw: None, version, seq_no: SeqNo::Known(seq_no), routing: None };
        if read {
            let address = DocAddress::new(ordinal as u32, place.doc);
            let doc: TantivyDocument = searcher.doc(address).map_err(read_error)?;
            now.raw = self.source(&doc, searcher, place)?.map(Cow::Owned);
        }
        if read || self.mapper.routing().matters() {
            now.routing = Names::open(segment, ROUTING_FIELD)?.of(place.doc)?.pop();
        }
        Ok(now)
    }
}

/// A document as it is after some of the steps of a chain.
struct Now<'a> {
    /// Its JSON. `None` if the index does not keep it, or if no step looks
    /// at it.
    raw: Option<Cow<'a, str>>,
    version: u64,
    seq_no: SeqNo,
    routing: Option<String>,
}

/// What there is of an id before a chain.
struct There {
    live: Option<Now<'static>>,
    deleted_version: Option<u64>,
}

struct Context<'a> {
    index: &'a str,
    uuid: &'a str,
    mapper: &'a DocMapper,
    limits: &'a Allowances,
    /// Steps whose documents are refused for the fields they bring, and why.
    refused_steps: &'a HashMap<Turn, Error>,
    /// Those of its steps among the operations of the commit.
    places: &'a [u64],
}

/// Why something may not be done under a `condition`, given the document
/// there is or else the version of its deletion.
fn violated(condition: Condition, now: Option<&Now<'_>>, deleted_version: Option<u64>) -> Option<String> {
    match condition {
        Condition::Unchanged { seq_no } => {
            violated(Condition::SeqNo { seq_no, primary_term: PRIMARY_TERM }, now, deleted_version)
        }
        Condition::SeqNo { seq_no, primary_term } => {
            let required = format!("required seqNo [{seq_no}], primary term [{primary_term}].");
            match now.map(|now| now.seq_no) {
                None => Some(format!("{required} but no document was found")),
                Some(SeqNo::Known(current)) if (current, PRIMARY_TERM) == (seq_no, primary_term) => None,
                Some(SeqNo::Known(current)) => Some(format!(
                    "{required} current document has seqNo [{current}] and primary term [{PRIMARY_TERM}]"
                )),
                Some(SeqNo::Place(_)) => {
                    Some(format!("{required} current document has been written by the same request"))
                }
            }
        }
        Condition::External { version, or_equal } => {
            let current = now.map(|now| now.version).or(deleted_version)?;
            let how = if or_equal { "higher than" } else { "higher or equal to" };
            let too_high = current > version || current == version && !or_equal;
            too_high.then(|| format!("current version [{current}] is {how} the one provided [{version}]"))
        }
        Condition::Current(version) => match now {
            None => Some(format!("document does not exist (expected version [{version}])")),
            Some(now) if now.version == version => None,
            Some(now) => Some(format!(
                "current version [{}] is different than the one provided [{version}]",
                now.version
            )),
        },
    }
}

/// What a chain leaves behind.
enum End {
    /// The document that was there, or none if none was.
    Kept,
    /// Nothing, but the deletion is to be remembered.
    Removed(Change),
    Written {
        document: Document,
        times: Option<(i64, i64)>,
        bytes: usize,
        routing: Option<String>,
        change: Change,
    },
}

/// What an update makes of a document.
enum Next {
    /// There is none, and none to insert.
    Missing,
    /// There is none, and there is to be none.
    Declined,
    /// It stays as it is.
    Kept,
    Written {
        raw: String,
        routing: Option<String>,
        condition: Option<Condition>,
        outcome: Outcome,
    },
    /// It goes. This is what was left of it, if that is wanted.
    Removed(Option<String>),
    /// Why it cannot be written as it is to be.
    Conflict(String),
}

/// Applies an update to the document there is `now`.
fn what_next(
    context: &Context<'_>,
    id: &str,
    step: &Step,
    update: &Update,
    now: Option<&Now<'_>>,
) -> Result<Next> {
    let changes = &step.inputs[step.input].raw;
    let outcome = if now.is_some() { Outcome::Updated } else { Outcome::Created };
    let insert = match &update.upsert {
        Upsert::No => None,
        Upsert::Changes => Some(changes),
        Upsert::Document(raw) => Some(raw),
    };
    let source = match (now, insert) {
        (Some(now), _) => source_now(context, id, now)?,
        (None, Some(raw)) => raw.into(),
        (None, None) => return Ok(Next::Missing),
    };
    let routing = routing_after(context.mapper.routing(), id, update, &step.inputs[step.input], now);
    let condition = update.insert_if.filter(|_| now.is_none());
    let written = |raw| Next::Written { raw, routing: routing.map(str::to_owned), condition, outcome };
    match &update.script {
        Some(script) if now.is_some() || script.on_insert => {
            let known = now.map(|now| (now.version, routing));
            let returned = update.return_source;
            let subject = Subject { index: context.index, id, source: &source, known, returned };
            Ok(match context.limits.script_time.charge(step.waiter, || script.run(&subject))? {
                Verdict::Write(raw) => written(raw),
                Verdict::Delete(left) => Next::Removed(left),
                Verdict::Nothing if now.is_some() => Next::Kept,
                Verdict::Nothing => Next::Declined,
            })
        }
        None if now.is_some() => match merge(&source, changes)? {
            (_, false) if update.detect_noop => Ok(Next::Kept),
            (merged, _) => Ok(written(merged)),
        },
        _ => Ok(written(source.to_string())),
    }
}

/// The same once the document has been given its finish.
fn finished(
    context: &Context<'_>,
    id: &str,
    step: &Step,
    update: &Update,
    now: Option<&Now<'_>>,
    next: Next,
) -> Result<Next> {
    let (raw, routing, outcome, finish) = match (next, &update.finish) {
        (Next::Written { raw, routing, outcome, .. }, Some(finish)) => (raw, routing, outcome, finish),
        (next, _) => return Ok(next),
    };
    let unfinished = Unfinished { id: id.to_owned(), routing, raw, replaces: now.is_some() };
    let finished = context.limits.script_time.charge(step.waiter, || finish.0(unfinished))?;
    let (raw, routing, condition) = match finished {
        Finished::Write { raw, routing, condition } => (raw, routing, condition),
        Finished::Elsewhere if now.is_some() => {
            let why = "its pipelines send it elsewhere, where there is no such document";
            return Ok(Next::Conflict(why.to_owned()));
        }
        _ => return Ok(if now.is_some() { Next::Kept } else { Next::Declined }),
    };
    check_versions(context.mapper, condition)?;
    let places = context.mapper.routing();
    places.check(id, routing.as_deref())?;
    match now {
        Some(now) if !places.leads_to(id, now.routing.as_deref(), routing.as_deref()) => {
            let routing = routing.as_deref().unwrap_or(id);
            Ok(Next::Conflict(format!(
                "its pipelines route it to [{routing}], where there is no such document"
            )))
        }
        _ => Ok(Next::Written { raw, routing, condition, outcome }),
    }
}

/// What a search would return of a document with its vectors, also if it has
/// only just been written.
fn source_now<'a>(context: &Context<'_>, id: &str, now: &'a Now<'_>) -> Result<Cow<'a, str>> {
    let source = now.raw.as_deref().map(|raw| context.mapper.keep_for_update(raw.into())).transpose()?;
    source.flatten().ok_or_else(|| {
        let reason = format!("[{id}]: document source missing");
        in_index(Problem::bad("document_source_missing_exception", reason), context.index, context.uuid)
    })
}

/// The routing value of a document once it is updated. A script leaves it the
/// one it has, whatever the request says.
fn routing_after<'a>(
    places: &Routing,
    id: &str,
    update: &'a Update,
    input: &'a DocInput,
    now: Option<&'a Now<'_>>,
) -> Option<&'a str> {
    let asked = input.routing.as_deref();
    let Some(now) = now else { return asked };
    let held = now.routing.as_deref();
    match &update.routing {
        _ if update.script.is_some() => held.or(asked),
        NewRouting::Given(given) if places.leads_to(id, held, Some(given)) => Some(given),
        NewRouting::Asked => asked.or(held),
        _ => held.or(asked),
    }
}

/// Applies the steps of a chain to what is `there`. If fields that they have
/// `brought` are missing from the mapping, it is to be done again once those
/// are there.
fn work_out(
    context: &Context<'_>,
    chain: &Chain,
    there: There,
    tally: &mut Tally,
    brought: &mut Vec<(Turn, What)>,
) -> (Vec<Done>, End) {
    let Context { index, uuid, mapper, limits, refused_steps, places } = *context;
    // An index from before versions were kept has only first ones.
    let versioned = mapper.system_fields().is_some();
    let mut build = |step: &Step, raw: &str, chosen: &ChosenTemplates| {
        if let Some(why) = refused_steps.get(&step.turn()) {
            return Err(why.clone());
        }
        let built = build(mapper, &chain.id, raw, chosen, tally);
        let Built { doc, vectors, objects, times, missing, .. } = built.inspect_err(|why| {
            let refused_at = tally.refused_at.take();
            brought.extend(refused_at.map(|path| (step.turn(), What::Refused(path, why.clone()))));
        })?;
        if !missing.is_empty() {
            brought.push((step.turn(), What::Fields(missing)));
        }
        Ok((Document { doc, vectors, objects }, times))
    };
    let (mut now, mut deleted_version) = (there.live, there.deleted_version);
    // The document made of `now`, if that has been necessary already.
    let mut built = None;
    // The step that wrote it, if it wrote just what it was given.
    let mut given: Option<&Step> = None;
    let mut touched = false;
    let missing = |context: &Context<'_>| {
        let reason = format!("[{}]: document missing", chain.id);
        let problem = Problem::new(404, "document_missing_exception", reason);
        let error = in_index(problem, context.index, context.uuid);
        Done { error: Some(error), ..Outcome::Missing.into() }
    };
    let mut done = Vec::with_capacity(chain.steps.len());
    for (&place, step) in places.iter().zip(&chain.steps) {
        let input = &step.inputs[step.input];
        // The mapping grows before anything else is looked at.
        let first = step.brings.then(|| build(step, &input.raw, &input.templates)).transpose();
        let first = match first {
            Ok(first) => first,
            Err(error) => {
                done.push(Done { error: Some(error), ..Outcome::Invalid.into() });
                continue;
            }
        };
        // A document routed elsewhere is not there for whoever wants to do
        // something to it. Written again, it is replaced all the same: there
        // is only one with an id.
        let is_hidden = |now: &Now<'_>| {
            matches!(input.action, Action::Update(_) | Action::Delete)
                && !mapper.routing().leads_to(&chain.id, now.routing.as_deref(), input.routing.as_deref())
        };
        if now.as_ref().is_some_and(is_hidden) {
            done.push(match input.action {
                Action::Delete => Done { version: 1, seq_no: SeqNo::Place(place), ..Outcome::Missing.into() },
                _ => missing(context),
            });
            continue;
        }
        let refused = input.condition.and_then(|condition| {
            // An update looks for the document first.
            let missing = now.is_none() && matches!(input.action, Action::Update(_));
            if missing { None } else { violated(condition, now.as_ref(), deleted_version) }
        });
        if let Some(why) = refused {
            let error = Some(conflict(index, uuid, &chain.id, why));
            done.push(Done { error, ..Outcome::Conflict.into() });
            continue;
        }
        let last = now.as_ref().map(|now| now.version).or(deleted_version).unwrap_or(0);
        let version = match input.condition {
            Some(Condition::External { version, .. }) => version,
            _ if versioned => last.saturating_add(1),
            _ => 1,
        };
        let seq_no = SeqNo::Place(place);
        let as_new = |outcome: Outcome| Done { version, seq_no, ..outcome.into() };
        done.push(match &input.action {
            Action::Create if now.is_some() => Done { version: last, ..Outcome::Exists.into() },
            Action::Create | Action::Index => {
                (built, given, touched) = (first, Some(step), true);
                let routing = input.routing.clone();
                let raw = Some(Cow::Borrowed(input.raw.as_str()));
                match now.replace(Now { raw, version, seq_no, routing }) {
                    Some(_) => as_new(Outcome::Updated),
                    None => as_new(Outcome::Created),
                }
            }
            Action::Delete => {
                deleted_version = Some(version);
                match now.take() {
                    Some(_) => {
                        (built, touched) = (None, true);
                        as_new(Outcome::Deleted)
                    }
                    None => {
                        touched |= matches!(input.condition, Some(Condition::External { .. }));
                        as_new(Outcome::Missing)
                    }
                }
            }
            Action::Update(update) => {
                let (mut refusal, mut removed) = (None, None);
                let next = what_next(context, &chain.id, step, update, now.as_ref())
                    .and_then(|next| finished(context, &chain.id, step, update, now.as_ref(), next));
                let next = next.map(|next| match next {
                    Next::Written { condition: Some(condition), .. } => {
                        violated(condition, now.as_ref(), deleted_version).map_or(next, Next::Conflict)
                    }
                    next => next,
                });
                let next = next.and_then(|next| {
                    let left = match &next {
                        Next::Kept => now.as_ref().and_then(|now| now.raw.as_deref()),
                        Next::Written { raw, .. } => Some(raw.as_str()),
                        Next::Removed(left) => left.as_deref(),
                        Next::Missing | Next::Declined | Next::Conflict(_) => None,
                    };
                    if let (Some(left), true) = (left, update.return_source) {
                        limits.returned.add(step.waiter, left.len())?;
                    }
                    Ok(next)
                });
                let next = next.and_then(|next| match next {
                    Next::Written { raw, routing, condition, outcome } => {
                        let version = match condition {
                            Some(Condition::External { version, .. }) => version,
                            _ => version,
                        };
                        built = Some(build(step, &raw, &ChosenTemplates::new())?);
                        touched = true;
                        now = Some(Now { raw: Some(raw.into()), version, seq_no, routing });
                        Ok(outcome)
                    }
                    Next::Removed(left) => {
                        (built, now, touched) = (None, None, true);
                        removed = left;
                        deleted_version = Some(version);
                        Ok(Outcome::Deleted)
                    }
                    Next::Kept => Ok(Outcome::Unchanged),
                    Next::Declined => Ok(Outcome::Declined),
                    Next::Missing => Ok(Outcome::Missing),
                    Next::Conflict(why) => {
                        refusal = Some(conflict(index, uuid, &chain.id, why));
                        Ok(Outcome::Conflict)
                    }
                });
                match (next, &now) {
                    (Ok(Outcome::Conflict), _) => Done { error: refusal, ..Outcome::Conflict.into() },
                    (Ok(Outcome::Deleted), _) => Done { source: removed, ..as_new(Outcome::Deleted) },
                    (Ok(Outcome::Declined), _) => Outcome::Declined.into(),
                    (Ok(outcome), Some(now)) if outcome != Outcome::Missing => {
                        let source =
                            now.raw.as_ref().filter(|_| update.return_source).map(|raw| raw.to_string());
                        Done { source, version: now.version, seq_no: now.seq_no, ..outcome.into() }
                    }
                    (Ok(_), _) => missing(context),
                    (Err(e), _) => Done { error: Some(e), ..Outcome::Invalid.into() },
                }
            }
        });
    }
    let end = match (touched, now) {
        (false, _) => End::Kept,
        (true, None) => {
            let version = NewVersion::Exactly(deleted_version.unwrap_or(1));
            End::Removed(Change { place: None, version, remember: true })
        }
        (true, Some(now)) => {
            let made = match (built, given) {
                (Some(built), _) => Ok(built),
                (None, Some(step)) => match step.ready.lock().take() {
                    Some(ready) => {
                        tally.multi_valued.extend(ready.multi_valued);
                        Ok((ready.document, ready.times))
                    }
                    None => {
                        let input = &step.inputs[step.input];
                        build(step, &input.raw, &input.templates)
                    }
                },
                (None, None) => Err(Error::internal("nothing has written the document")),
            };
            match made {
                Ok((document, times)) => {
                    let place = match now.seq_no {
                        SeqNo::Place(place) => Some(place),
                        SeqNo::Known(_) => None,
                    };
                    let version = NewVersion::Exactly(now.version);
                    let change = Change { place, version, remember: false };
                    let bytes = now.raw.map_or(0, |raw| raw.len());
                    End::Written { document, times, bytes, routing: now.routing, change }
                }
                // Checked before it got here. If it fails all the same, none of
                // it has happened.
                Err(e) => {
                    let failed = || Done { error: Some(e.clone()), ..Outcome::Invalid.into() };
                    done.iter_mut().for_each(|done| *done = failed());
                    End::Kept
                }
            }
        }
    };
    (done, end)
}
