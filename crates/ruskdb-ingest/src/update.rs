//! Partial updates: working out what a document becomes, and publishing it
//! only if nobody changed the document meanwhile.
//!
//! What an update leads to depends on the document there is, which is only
//! known when its batch is committed. So for each id an update names, a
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
use ruskdb_common::{Error, Problem, Result};
use ruskdb_split::{Built, DocMapper, read_error};
use tantivy::schema::Value as _;
use tantivy::{DocAddress, Searcher, TantivyDocument};
use tokio::sync::{Semaphore, oneshot};

use crate::indexer::{self, Done, Draft, IndexerContext, merge_time_range};
use crate::patch::merge;
use crate::publish::{KNOWN_FOR, Place, WrittenIds, live_places, recreated};
use crate::{Action, DocInput, MAX_RETURNED_BYTES, Outcome, Upsert, build};

/// How often the documents may turn out to have changed before the updates
/// are reported as conflicts.
const MAX_ROUNDS: usize = 32;

/// Documents read and rewritten one after the other.
const CHUNK: usize = 32;

/// Documents read at once from splits this node has no copy of. Each read
/// then mostly waits for the bucket.
const READS_AT_ONCE: usize = 32;

/// Something a batch does with an id, and whom to tell what came of it.
pub(crate) struct Step {
    pub inputs: Arc<Vec<DocInput>>,
    pub input: usize,
    pub waiter: usize,
    pub place: usize,
}

/// Everything a batch does with one id, in order.
pub(crate) struct Chain {
    pub id: String,
    pub steps: Vec<Step>,
}

/// What a chain comes to, given the documents that were live.
struct Worked {
    done: Vec<Done>,
    /// Where those documents were.
    places: Vec<Place>,
    /// Whether they stay as they are.
    kept: bool,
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

async fn commit(ctx: &Arc<IndexerContext>, mut chains: Vec<Chain>) -> Results {
    fn tell(results: &mut Results, chain: &Chain, done: Vec<Result<Done, Arc<Error>>>) {
        let steps = chain.steps.iter().zip(done);
        results.extend(steps.map(|(step, done)| (step.waiter, step.place, done)));
    }
    let mut results = Results::new();
    // Lookups want them sorted.
    chains.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let mut chains: Vec<Arc<Chain>> = chains.into_iter().map(Arc::new).collect();
    for round in 0..MAX_ROUNDS {
        if chains.is_empty() {
            break;
        }
        let returned = Returned::so_far(&chains, &results);
        match run_round(ctx, chains.clone(), returned, round > 0).await {
            Ok(Some((worked, refused))) => {
                let mut left = Vec::new();
                for (chain, worked) in chains.into_iter().zip(worked) {
                    if refused.contains(&chain.id) {
                        left.push(chain);
                    } else {
                        tell(&mut results, &chain, worked.done.into_iter().map(Ok).collect());
                    }
                }
                chains = left;
            }
            Ok(None) => {}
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
        let error =
            Error::Conflict(format!("[{}]: version conflict, others kept changing the document", chain.id));
        let conflict = || Done { error: Some(error.clone()), ..Outcome::Conflict.into() };
        tell(&mut results, &chain, chain.steps.iter().map(|_| Ok(conflict())).collect());
    }
    results
}

/// Works out the chains and publishes what comes of them. Returns that, and
/// the ids whose documents had changed by then, for which nothing was done.
/// `None` if the documents could not even be read before they changed.
async fn run_round(
    ctx: &Arc<IndexerContext>,
    chains: Vec<Arc<Chain>>,
    returned: Returned,
    look_again: bool,
) -> Result<Option<(Vec<Worked>, HashSet<String>)>> {
    // An old manifest will do for a start: using one is noticed.
    let max_age = if look_again { Duration::ZERO } else { KNOWN_FOR };
    let base = ctx.metastore.manifest(&ctx.index, max_age).await?;
    if base.uuid != ctx.uuid {
        return Err(recreated(&ctx.index));
    }
    let publisher = ctx.publisher();
    let ids: Arc<Vec<String>> = Arc::new(chains.iter().map(|chain| chain.id.clone()).collect());
    let mut found = HashMap::new();
    publisher.look_up(&base, &ids, &mut found).await?;
    let Some(deleted) = publisher.deleted_of(&base, &found).await? else { return Ok(None) };
    let mut live = live_places(&found, &deleted, |_| true);
    let places: Vec<Vec<Place>> =
        chains.iter().map(|chain| live.remove(chain.id.as_str()).unwrap_or_default()).collect();
    drop(live);

    let waiters: HashSet<usize> = chains.iter().flat_map(|c| &c.steps).map(|step| step.waiter).collect();
    let at_once = ctx.config.writer_threads.max(1);
    let at_once = match deleted.iter().all(|(split, _)| ctx.lookup.is_local(&ctx.index, split)) {
        true => at_once,
        false => at_once.max(READS_AT_ONCE),
    };
    let working = async {
        let mut searchers = HashMap::new();
        for (split, _) in &deleted {
            searchers.insert(split.id.clone(), ctx.lookup.searcher(&ctx.index, split).await?);
        }
        let (ctx, draft) = (ctx.clone(), Mutex::default());
        let worker =
            Arc::new(Worker { mapper: ctx.mappers.now(), ctx, chains, places, searchers, returned, draft });
        let chunks =
            (0..worker.chains.len()).step_by(CHUNK).map(|start| {
                let worker = worker.clone();
                async move {
                    tokio::task::spawn_blocking(move || worker.run(start)).await.map_err(Error::internal)?
                }
            });
        // All of them, also if one fails: none may still be writing then.
        let chunks: Vec<Result<Vec<Worked>>> =
            futures::stream::iter(chunks).buffered(at_once).collect().await;
        let chunks = chunks.into_iter().collect::<Result<Vec<_>>>()?;
        let draft = worker.draft.lock().take();
        Ok::<_, Error>((chunks.into_iter().flatten().collect::<Vec<_>>(), draft))
    };
    let (worked, draft) = match working.await {
        Ok(done) => done,
        // The splits may have been removed, by a merge or with the index.
        Err(_) if publisher.is_outdated(&base).await? => return Ok(None),
        Err(e) => return Err(e),
    };
    let written = WrittenIds {
        expected: ids.iter().cloned().zip(worked.iter().map(|worked| worked.places.clone())).collect(),
        kept: ids.iter().zip(&worked).filter(|(_, w)| w.kept).map(|(id, _)| id.clone()).collect(),
        ids,
    };
    let published = indexer::publish(ctx, draft, &written, found, waiters.len()).await?;
    Ok(Some((worked, published.refused)))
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

/// The part of a round that keeps cores busy.
struct Worker {
    ctx: Arc<IndexerContext>,
    mapper: Arc<DocMapper>,
    chains: Vec<Arc<Chain>>,
    /// Where the live documents of each chain's id are.
    places: Vec<Vec<Place>>,
    searchers: HashMap<String, Searcher>,
    returned: Returned,
    /// The new documents. `None` as long as there are none.
    draft: Mutex<Option<Draft>>,
}

impl Worker {
    /// Works out the chains from `start` to the end of the chunk.
    fn run(&self, start: usize) -> Result<Vec<Worked>> {
        let end = (start + CHUNK).min(self.chains.len());
        let mut out = Vec::with_capacity(end - start);
        let (mut multi_valued, mut time_range, mut source_bytes) = (BTreeSet::new(), None, 0);
        for (chain, places) in self.chains[start..end].iter().zip(&self.places[start..end]) {
            // An index from before ids were unique may hold several. The
            // newest counts; writing deletes them all.
            let source = places.last().map(|place| self.source(place)).transpose()?;
            let (done, end) = work_out(&self.mapper, chain, source, &self.returned, &mut multi_valued);
            let kept = matches!(end, End::Kept);
            if let End::Written { doc, timestamp, bytes } = end {
                source_bytes += bytes;
                time_range = merge_time_range(time_range, timestamp.map(|t| (t, t)));
                let writer = {
                    let mut draft = self.draft.lock();
                    if draft.is_none() {
                        *draft = Some(indexer::open(&self.ctx, &self.mapper)?);
                    }
                    draft.as_ref().expect("opened above").writer.clone()
                };
                writer.add_document(doc).map_err(|e| Error::Index(e.to_string()))?;
            }
            out.push(Worked { done, places: places.clone(), kept });
        }
        if let Some(draft) = &mut *self.draft.lock() {
            draft.source_bytes += source_bytes;
            draft.time_range = merge_time_range(draft.time_range, time_range);
            draft.multi_valued.extend(multi_valued);
        }
        Ok(out)
    }

    /// The JSON of a stored document.
    fn source(&self, place: &Place) -> Result<String> {
        let gone = || Error::Index(format!("split {} has no segment {}", place.split, place.segment));
        let searcher = self.searchers.get(&place.split).ok_or_else(gone)?;
        let mut segments = searcher.segment_readers().iter();
        let ordinal =
            segments.position(|s| s.segment_id().uuid_string() == place.segment).ok_or_else(gone)?;
        let address = DocAddress::new(ordinal as u32, place.doc);
        let doc: TantivyDocument = searcher.doc(address).map_err(read_error)?;
        let source = doc.get_first(self.mapper.source_field()).and_then(|v| v.as_str().map(str::to_owned));
        source.ok_or_else(|| Error::Index("a document without its source".into()))
    }
}

/// What a chain leaves behind.
enum End {
    /// The document that was there, or none if none was.
    Kept,
    /// Nothing, where there was a document.
    Removed,
    Written {
        doc: TantivyDocument,
        timestamp: Option<i64>,
        bytes: usize,
    },
}

/// Applies the steps of a chain to the live document, given as `source`.
fn work_out(
    mapper: &DocMapper,
    chain: &Chain,
    source: Option<String>,
    returned: &Returned,
    multi_valued: &mut BTreeSet<String>,
) -> (Vec<Done>, End) {
    let mut build = |raw: &str| build(mapper, &chain.id, raw, multi_valued);
    let existed = source.is_some();
    let mut now: Option<Cow<'_, str>> = source.map(Cow::Owned);
    // The document made of `now`, if that has been necessary already.
    let mut built = None;
    let mut touched = false;
    let mut done = Vec::with_capacity(chain.steps.len());
    for step in &chain.steps {
        let input = &step.inputs[step.input];
        done.push(match &input.action {
            Action::Create if now.is_some() => Outcome::Exists.into(),
            Action::Create | Action::Index => {
                (built, touched) = (None, true);
                match now.replace(Cow::Borrowed(&input.raw)) {
                    Some(_) => Outcome::Updated.into(),
                    None => Outcome::Created.into(),
                }
            }
            Action::Delete => match now.take() {
                Some(_) => {
                    (built, touched) = (None, true);
                    Outcome::Deleted.into()
                }
                None => Outcome::Missing.into(),
            },
            Action::Update(update) => {
                let next = match (&now, &update.upsert) {
                    (None, Upsert::No) => Ok(None),
                    (None, Upsert::Changes) => Ok(Some((input.raw.clone(), Outcome::Created))),
                    (None, Upsert::Document(raw)) => Ok(Some((raw.clone(), Outcome::Created))),
                    (Some(before), _) => merge(before, &input.raw).map(|(merged, changed)| {
                        let outcome = match changed || !update.detect_noop {
                            true => Outcome::Updated,
                            false => Outcome::Unchanged,
                        };
                        Some((merged, outcome))
                    }),
                };
                let next = next.and_then(|next| {
                    let left = match &next {
                        Some((_, Outcome::Unchanged)) => now.as_deref(),
                        Some((raw, _)) => Some(raw.as_str()),
                        None => None,
                    };
                    if let (Some(left), true) = (left, update.return_source) {
                        returned.add(step.waiter, left.len())?;
                    }
                    Ok(next)
                });
                let next = next.and_then(|next| match next {
                    Some((raw, outcome)) if outcome != Outcome::Unchanged => {
                        built = Some(build(&raw)?);
                        (now, touched) = (Some(Cow::Owned(raw)), true);
                        Ok(outcome)
                    }
                    Some((_, outcome)) => Ok(outcome),
                    None => Ok(Outcome::Missing),
                });
                match next {
                    Ok(Outcome::Missing) => {
                        Done { error: Some(missing(&chain.id)), ..Outcome::Missing.into() }
                    }
                    Ok(outcome) => {
                        let source = now.as_deref().filter(|_| update.return_source).map(str::to_owned);
                        Done { source, ..outcome.into() }
                    }
                    Err(e) => Done { error: Some(e), ..Outcome::Invalid.into() },
                }
            }
        });
    }
    let end = match (touched, now) {
        (false, _) => End::Kept,
        (true, None) if existed => End::Removed,
        (true, None) => End::Kept,
        (true, Some(raw)) => match built.map_or_else(|| build(&raw), Ok) {
            // Fields that only the document there was has, and the mapping
            // still lacks, stay unindexed: those of the changes were added
            // when they arrived.
            Ok(Built { doc, timestamp, .. }) => End::Written { doc, timestamp, bytes: raw.len() },
            // Checked before it got here. If it fails all the same, none of
            // it has happened.
            Err(e) => {
                let failed = || Done { error: Some(e.clone()), ..Outcome::Invalid.into() };
                done.iter_mut().for_each(|done| *done = failed());
                End::Kept
            }
        },
    };
    (done, end)
}

fn missing(id: &str) -> Error {
    Problem::new(404, "document_missing_exception", format!("[{id}]: document missing")).into()
}
