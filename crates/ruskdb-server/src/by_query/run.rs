//! Going through the documents that an operation is about.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use parking_lot::Mutex;
use ruskdb_common::{Error, Result};
use ruskdb_ingest::Rewriter;
use ruskdb_search::request::{self, Slice, SortKey};
use ruskdb_search::{Hit, Scope, SearchRequest, Snapshot, TrackTotal};
use serde_json::Value;
use tokio::sync::{OnceCell, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::request::{Kind, Request};
use super::response::{Failure, Of, Response, Status, Tally};
use super::throttle::Throttle;
use super::write::Written;
use crate::Node;
use crate::streams::Purpose;
use crate::tasks::{Progress, Task};

/// Documents in a page once all goes well, unless a page is to have more
/// anyway.
pub(super) const LARGE: usize = 10_000;
/// The sources of a page.
pub(super) const PAGE_BYTES: usize = 8 << 20;
/// Large pages that are written together, in one commit if possible.
const ROUND: u32 = 4;
/// The same for deletions. Their pages hold little, and each commit writes
/// anew which documents of a split are deleted.
const ROUND_OF_DELETIONS: u32 = 10;
/// Rounds of one slice that are being written at once.
const AT_ONCE: usize = 2;
/// Failures that are told one by one, if a page does not have more documents.
const FAILURES: usize = 1000;
/// How long the snapshot is held at a time. Operations that need it for a
/// few minutes only leave nothing behind in the bucket.
const HOLD: Duration = Duration::from_secs(120);

/// An operation, with how far it has come.
pub(super) struct Operation {
    pub request: Request,
    slices: Vec<Part>,
    /// Documents per second of all slices together.
    per_second: Mutex<f32>,
    failures: Mutex<Vec<Failure>>,
    timed_out: AtomicBool,
    pub cancelled: Mutex<Option<&'static str>>,
}

/// A slice of an operation, or all of it.
struct Part {
    slice: Option<Slice>,
    max_docs: Option<u64>,
    tally: Mutex<Tally>,
    throttle: Throttle,
    over: AtomicBool,
}

impl Operation {
    pub fn new(request: Request) -> Self {
        let options = &request.options;
        let max = options.slices.unwrap_or(1);
        let per_second = options.per_second;
        let part = |id: u32| Part {
            slice: match max {
                1 => request.search.slice.clone(),
                // All of one snapshot, so places will do.
                _ => Some(Slice { field: None, id, max }),
            },
            max_docs: options.max_docs.map(|most| {
                let (each, left) = (most / u64::from(max), most % u64::from(max));
                each + u64::from(u64::from(id) < left)
            }),
            tally: Mutex::default(),
            throttle: Throttle::new(per_second / max as f32),
            over: AtomicBool::new(false),
        };
        Self {
            slices: (0..max).map(part).collect(),
            per_second: Mutex::new(per_second),
            failures: Mutex::default(),
            timed_out: AtomicBool::new(false),
            cancelled: Mutex::default(),
            request,
        }
    }

    fn state(&self) -> Status {
        let cancelled = *self.cancelled.lock();
        let of = |part: &Part| {
            let (waited, waits_for) = part.throttle.waits();
            let slice = part.slice.as_ref().map(|slice| slice.id);
            let (tally, per_second) = (*part.tally.lock(), part.throttle.speed());
            Status { slice, tally, waited, waits_for, per_second, cancelled, slices: Vec::new() }
        };
        let mut slices: Vec<Status> = self.slices.iter().map(of).collect();
        if slices.len() == 1 {
            return slices.remove(0);
        }
        let mut tally = Tally::default();
        slices.iter().for_each(|slice| tally.add(&slice.tally));
        let waiting = slices.iter().map(|slice| slice.waits_for).filter(|time| !time.is_zero());
        Status {
            slice: None,
            tally,
            waited: slices.iter().map(|slice| slice.waited).sum(),
            waits_for: waiting.min().unwrap_or_default(),
            per_second: *self.per_second.lock(),
            cancelled,
            slices,
        }
    }

    /// Copies must have somewhere to go, and not end up among what is being
    /// copied. A data stream that is about to roll over counts as what it is
    /// now: nobody wants all its documents twice, in another index of its own.
    async fn check_target(&self, node: &Node, snapshot: &Snapshot) -> Result<()> {
        let Kind::Copy(target) = &self.request.kind else { return Ok(()) };
        match node.index_to_write(&target.index, target.goal(), Purpose::Use).await.map(|to| to.index) {
            Ok(index) if snapshot.indexes().any(|source| source == index) => {
                let reason = format!("reindex cannot write into an index its reading from [{index}]");
                Err(request::failed(&[reason]))
            }
            Err(error) if target.require_alias || node.is_alias(&target.index).await? => Err(error),
            // If there is something wrong with the name, every document will
            // say so.
            _ => Ok(()),
        }
    }

    pub async fn run(self: &Arc<Self>, node: Node, task: Arc<Task>) -> Result<Response> {
        let started = Instant::now();
        let scope = Scope { expression: &self.request.indexes, expand: self.request.expand };
        let snapshot = node.search.snapshot(scope, HOLD).await?;
        self.check_target(&node, &snapshot).await?;
        let search = node.search.for_all_pages(&self.request.search, self.request.expand).await?;
        // As many as there are slices, but half of the cores at most.
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        let run = Arc::new(Run {
            node,
            operation: self.clone(),
            search,
            snapshot,
            task,
            rewriter: OnceCell::new(),
            scripts: Semaphore::new(self.slices.len().min(cores.div_ceil(2))),
            stop_scripts: Arc::default(),
        });
        let parts = futures::future::join_all(self.slices.iter().map(|part| run.go_through(part)));
        let parts = tokio::select! {
            parts = parts => parts,
            never = run.keep_snapshot() => match never {},
        };
        parts.into_iter().collect::<Result<()>>()?;
        Ok(Response {
            took: started.elapsed(),
            timed_out: self.timed_out.load(Relaxed),
            status: self.state(),
            failures: std::mem::take(&mut *self.failures.lock()),
        })
    }
}

impl Progress for Operation {
    fn status(&self) -> Option<Value> {
        Some(self.state().describe(Of::Task).into())
    }

    fn rethrottle(&self, per_second: f32) -> bool {
        let mut all = self.per_second.lock();
        *all = per_second;
        // Those that are done need no share.
        let left: Vec<&Part> = self.slices.iter().filter(|part| !part.over.load(Relaxed)).collect();
        left.iter().for_each(|part| part.throttle.set(per_second / left.len() as f32));
        true
    }
}

/// An operation that is running.
pub(super) struct Run {
    pub node: Node,
    pub operation: Arc<Operation>,
    search: SearchRequest,
    pub snapshot: Snapshot,
    pub task: Arc<Task>,
    /// The script of the operation, once there is a document for it.
    pub rewriter: OnceCell<Arc<Rewriter>>,
    /// Turns at running it.
    pub scripts: Semaphore,
    pub stop_scripts: Arc<AtomicBool>,
}

/// Rounds of a slice that are being written.
#[derive(Default)]
struct UnderWay {
    writes: JoinSet<Result<Written>>,
    docs: u64,
    /// Whether pages have been written without a failure, or with one.
    went_well: bool,
    failed: bool,
}

impl Run {
    async fn go_through(self: &Arc<Self>, part: &Part) -> Result<()> {
        let mut under_way = UnderWay::default();
        let result = self.pages(part, &mut under_way).await;
        // Once this is said to be over, nothing more is written.
        while let Some(Ok(Ok(written))) = under_way.writes.join_next().await {
            self.take_in(part, &mut under_way, written);
        }
        while under_way.writes.join_next().await.is_some() {}
        part.over.store(true, Relaxed);
        result
    }

    async fn pages(self: &Arc<Self>, part: &Part, under_way: &mut UnderWay) -> Result<()> {
        let request = &self.operation.request;
        let mut pages = Pages::new(&self.search, part);
        let page_size = pages.search.size;
        // The page after which there is to be a pause, to keep to the speed.
        let mut last: Option<(usize, Instant)> = None;
        loop {
            let room = part.max_docs.map(|most| most - part.tally.lock().succeeded() - under_way.docs);
            let cancelled = self.task.cancelled();
            let over = pages.over || under_way.failed || cancelled.is_some() || room == Some(0);
            if !over
                && let Some((docs, begun)) = last.take()
                && part.throttle.is_on()
            {
                self.pause(part, docs, begun, under_way).await?;
                continue;
            }
            let at_once = if under_way.went_well && !request.is_in_order() { AT_ONCE } else { 1 };
            if over || under_way.writes.len() >= at_once {
                match under_way.writes.join_next().await {
                    Some(written) => {
                        let written = written.map_err(Error::internal)??;
                        self.take_in(part, under_way, written);
                        continue;
                    }
                    None => {
                        if cancelled.is_some() && !pages.over {
                            *self.operation.cancelled.lock() = cancelled;
                        }
                        return Ok(());
                    }
                }
            }
            let slowed = part.throttle.is_on();
            // At a given speed, commits come often enough by themselves, unless
            // the next page has to wait for this one.
            let promptly = !slowed || request.is_in_order();
            let (size, count) = match &request.kind {
                _ if slowed || !under_way.went_well => (page_size, 1),
                Kind::Delete => (page_size.max(LARGE), ROUND_OF_DELETIONS),
                _ => (page_size.max(LARGE), ROUND),
            };
            let next = async {
                let turns = self.node.pages.clone().acquire_many_owned(count.min(ROUND)).await;
                let begun = Instant::now();
                Ok::<_, Error>((
                    pages.round(self, part, size, count, room).await?,
                    begun,
                    turns.map_err(Error::internal)?,
                ))
            };
            let (hits, begun, turns) = tokio::select! {
                next = next => next?,
                () = self.task.until_cancelled() => continue,
            };
            if hits.is_empty() {
                continue;
            }
            last = Some((hits.len(), begun));
            under_way.docs += hits.len() as u64;
            part.tally.lock().batches += hits.len().div_ceil(page_size) as u64;
            let run = self.clone();
            under_way.writes.spawn(crate::warnings::along(async move {
                let _turns = turns;
                run.write(hits, promptly).await
            }));
        }
    }

    /// Holds on to the snapshot while nothing is read, however long that is.
    async fn keep_snapshot(&self) -> Infallible {
        loop {
            tokio::time::sleep(HOLD / 5).await;
            // Whoever still wants to read is told then.
            let _ = self.node.search.keep_snapshot(&self.snapshot).await;
        }
    }

    /// Lets as much time pass since a page was begun as its documents are to
    /// take, while pages are being written. That ends early if one fails.
    async fn pause(&self, part: &Part, docs: usize, begun: Instant, under_way: &mut UnderWay) -> Result<()> {
        let waiting = part.throttle.wait(docs, begun);
        tokio::pin!(waiting);
        while !under_way.failed {
            tokio::select! {
                () = &mut waiting => return Ok(()),
                () = self.task.until_cancelled() => break,
                Some(written) = under_way.writes.join_next() => {
                    self.take_in(part, under_way, written.map_err(Error::internal)??);
                }
            }
        }
        part.throttle.stop();
        Ok(())
    }

    fn take_in(&self, part: &Part, under_way: &mut UnderWay, written: Written) {
        under_way.docs -= written.docs as u64;
        under_way.failed |= !written.failures.is_empty();
        under_way.went_well = !under_way.failed;
        part.tally.lock().add(&written.tally);
        let mut failures = self.operation.failures.lock();
        let room = FAILURES.max(self.operation.request.search.size).saturating_sub(failures.len());
        failures.extend(written.failures.into_iter().take(room));
    }
}

/// The documents of a slice, page by page.
struct Pages {
    search: SearchRequest,
    seen: u64,
    /// How many there are, once that is known.
    total: Option<u64>,
    /// Documents of each index so far, if there is a limit to that.
    of_index: HashMap<String, u64>,
    over: bool,
}

impl Pages {
    fn new(search: &SearchRequest, part: &Part) -> Self {
        let mut search = search.clone();
        search.slice = part.slice.clone();
        search.page_bytes = Some(PAGE_BYTES);
        // In the order in which documents are held, which finds the next page
        // without looking at those before. After another order it still says
        // where to go on among equals.
        search.sort.retain(|key| !matches!(key.field.as_str(), "_doc" | "_shard_doc"));
        search.sort.push(SortKey::by("_shard_doc", false));
        Self { search, seen: 0, total: None, of_index: HashMap::new(), over: false }
    }

    /// The documents of several pages, but no more than there is `room` for.
    async fn round(
        &mut self,
        run: &Run,
        part: &Part,
        size: usize,
        count: u32,
        room: Option<u64>,
    ) -> Result<Vec<Hit>> {
        let mut round = Vec::new();
        for _ in 0..count {
            let room = room.map_or(size, |room| usize::try_from(room).unwrap_or(size) - round.len());
            if self.over || room == 0 {
                break;
            }
            round.extend(self.next(run, part, size.min(room)).await?);
        }
        Ok(round)
    }

    async fn next(&mut self, run: &Run, part: &Part, size: usize) -> Result<Vec<Hit>> {
        let request = &run.operation.request;
        if self.total.is_some() {
            self.search.size = size;
        }
        let doing = run.node.searching(Scope { expression: &request.indexes, expand: request.expand }).await;
        let found = run.node.search.search_snapshot(&run.snapshot, &self.search).await;
        doing.searched(found.is_ok(), true, &self.search.groups);
        let found = found?;
        if found.timed_out {
            run.operation.timed_out.store(true, Relaxed);
            self.over = true;
            return Ok(Vec::new());
        }
        let total = *self.total.get_or_insert_with(|| {
            part.tally.lock().total = part.max_docs.map_or(found.total, |most| most.min(found.total));
            // It stays the same, so nobody has to count again.
            self.search.track_total = TrackTotal::No;
            self.search.scroll = None;
            found.total
        });
        let mut hits = found.hits;
        hits.truncate(size);
        self.seen += hits.len() as u64;
        self.over = self.seen >= total;
        if hits.is_empty() && !self.over {
            return Err(Error::internal(format!("found {} documents of {total} only", self.seen)));
        }
        if let Some(last) = hits.last() {
            self.search.search_after = Some(last.sort.clone());
        }
        if let Some(first) = request.first {
            hits.retain(|hit| {
                let so_far = self.of_index.entry(hit.index.clone()).or_default();
                *so_far += 1;
                *so_far <= first
            });
            let all = run.snapshot.indexes().count();
            self.over |= self.of_index.len() == all && self.of_index.values().all(|n| *n >= first);
        }
        Ok(hits)
    }
}

impl Kind {
    /// Whether documents are looked at, and not only found.
    pub(super) fn reads_source(&self) -> bool {
        *self != Self::Delete
    }
}
