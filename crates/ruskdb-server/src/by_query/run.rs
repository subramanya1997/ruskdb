//! Going through the documents that an operation is about.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use parking_lot::Mutex;
use ruskdb_common::{Error, Result};
use ruskdb_search::request::{self, Slice, SortKey};
use ruskdb_search::{Hit, Scope, SearchRequest, Snapshot, TrackTotal};
use serde_json::Value;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::request::{Kind, Request};
use super::response::{Failure, Of, Response, Status, Tally};
use super::throttle::Throttle;
use super::write::Written;
use crate::Node;
use crate::tasks::{Progress, Task};

/// Documents in a page once several are under way, unless a page is to have
/// more anyway.
const LARGE: usize = 10_000;
/// The sources of a page.
const PAGE_BYTES: usize = 8 << 20;
/// Pages of one slice that are being written at once.
const AT_ONCE: usize = 8;
/// Failures that are told one by one, if a page does not have more documents.
const FAILURES: usize = 1000;
/// The longest time between two searches before the snapshot is to be held
/// for longer.
const PAUSE: Duration = Duration::from_secs(300);

/// An operation, with how far it has come.
pub(super) struct Operation {
    pub request: Request,
    slices: Vec<Part>,
    /// Documents per second of all slices together.
    per_second: Mutex<f32>,
    failures: Mutex<Vec<Failure>>,
    timed_out: AtomicBool,
    cancelled: Mutex<Option<&'static str>>,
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
        let max = options.slices;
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

    /// Copies must not end up among what is being copied.
    async fn check_target(&self, node: &Node, snapshot: &Snapshot) -> Result<()> {
        let Kind::Copy(target) = &self.request.kind else { return Ok(()) };
        match node.index_to_write(&target.index, target.goal(), false).await.map(|to| to.index) {
            Ok(index) if snapshot.indexes().any(|source| source == index) => {
                let reason = format!("reindex cannot write into an index its reading from [{index}]");
                Err(request::failed(&[reason]))
            }
            Err(error) if target.require_alias => Err(error),
            // If there is something wrong with it, every document will say so.
            _ => Ok(()),
        }
    }

    pub async fn run(self: &Arc<Self>, node: Node, task: Arc<Task>) -> Result<Response> {
        let started = Instant::now();
        let scope = Scope { expression: &self.request.indexes, expand: self.request.expand };
        let snapshot = node.search.snapshot(scope, PAUSE).await?;
        self.check_target(&node, &snapshot).await?;
        let search = node.search.for_all_pages(&self.request.search, self.request.expand).await?;
        let run = Arc::new(Run { node, operation: self.clone(), search, snapshot, task });
        let parts = futures::future::join_all(self.slices.iter().map(|part| run.go_through(part))).await;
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
    task: Arc<Task>,
}

impl Run {
    async fn go_through(self: &Arc<Self>, part: &Part) -> Result<()> {
        let mut writes = JoinSet::new();
        let result = self.pages(part, &mut writes).await;
        // Once this is said to be over, nothing more is written.
        while writes.join_next().await.is_some() {}
        part.over.store(true, Relaxed);
        result
    }

    async fn pages(self: &Arc<Self>, part: &Part, writes: &mut JoinSet<Result<Written>>) -> Result<()> {
        let mut pages = Pages::new(&self.search, part);
        let page_size = pages.search.size;
        // Documents of the pages that are being written.
        let mut under_way = 0;
        let (mut went_well, mut failed) = (false, false);
        // The page that the speed is to be kept to with a pause.
        let mut last: Option<(usize, Instant)> = None;
        loop {
            let room = part.max_docs.map(|most| most - part.tally.lock().succeeded() - under_way);
            let cancelled = self.task.cancelled();
            let over = pages.over || failed || cancelled.is_some() || room == Some(0);
            let fast = went_well && !part.throttle.is_on();
            if over || writes.len() >= if fast { AT_ONCE } else { 1 } {
                let Some(written) = writes.join_next().await else {
                    if cancelled.is_some() && !pages.over {
                        *self.operation.cancelled.lock() = cancelled;
                    }
                    return Ok(());
                };
                let written = written.map_err(Error::internal)??;
                under_way -= written.docs as u64;
                last = Some((written.docs, written.begun));
                failed |= !written.failures.is_empty();
                went_well = !failed;
                self.take_in(part, written);
                continue;
            }
            if let Some((docs, begun)) = last.take()
                && part.throttle.is_on()
            {
                self.pause(part, docs, begun).await?;
                continue;
            }
            let size = if fast { page_size.max(LARGE) } else { page_size };
            let size = room.map_or(size, |room| size.min(usize::try_from(room).unwrap_or(size)));
            let next = async {
                let turn = self.node.pages.clone().acquire_owned().await.map_err(Error::internal)?;
                let begun = Instant::now();
                Ok::<_, Error>((pages.next(self, part, size).await?, begun, turn))
            };
            let (hits, begun, turn) = tokio::select! {
                next = next => next?,
                () = self.task.until_cancelled() => continue,
            };
            if hits.is_empty() {
                continue;
            }
            under_way += hits.len() as u64;
            part.tally.lock().batches += hits.len().div_ceil(page_size) as u64;
            let run = self.clone();
            writes.spawn(async move {
                let _turn = turn;
                run.write(hits, begun).await
            });
        }
    }

    /// Keeps to the speed there is to be, and the snapshot alive meanwhile.
    async fn pause(&self, part: &Part, docs: usize, begun: Instant) -> Result<()> {
        let waiting = part.throttle.wait(docs, begun);
        tokio::pin!(waiting);
        loop {
            tokio::select! {
                () = &mut waiting => return Ok(()),
                () = self.task.until_cancelled() => {
                    part.throttle.stop();
                    return Ok(());
                }
                () = tokio::time::sleep(PAUSE / 5) => self.node.search.keep_snapshot(&self.snapshot).await?,
            }
        }
    }

    fn take_in(&self, part: &Part, written: Written) {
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
        self.over = hits.is_empty() || self.seen >= total;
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
