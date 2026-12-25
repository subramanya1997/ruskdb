//! What pipelines have done on this node since it started.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// What was done, how often it failed and how long it took.
#[derive(Debug, Default)]
pub struct Counter {
    count: AtomicU64,
    failed: AtomicU64,
    nanos: AtomicU64,
    current: AtomicU64,
}

/// The same at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counted {
    pub count: u64,
    pub failed: u64,
    pub time: Duration,
    pub current: u64,
}

impl Counter {
    pub fn start(&self) -> Instant {
        self.current.fetch_add(1, Relaxed);
        Instant::now()
    }

    pub fn end(&self, started: Instant, failed: bool) {
        self.current.fetch_sub(1, Relaxed);
        self.count.fetch_add(1, Relaxed);
        self.failed.fetch_add(failed.into(), Relaxed);
        self.nanos.fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    }

    pub fn read(&self) -> Counted {
        Counted {
            count: self.count.load(Relaxed),
            failed: self.failed.load(Relaxed),
            time: Duration::from_nanos(self.nanos.load(Relaxed)),
            current: self.current.load(Relaxed),
        }
    }
}

/// The counters of one pipeline.
#[derive(Debug, Default)]
pub struct PipelineCounters {
    pub all: Counter,
    /// Bytes of the documents that came to this pipeline first, and of what
    /// became of them.
    pub taken: AtomicU64,
    pub made: AtomicU64,
    /// Its processors in their order. What they do about failures is part of
    /// what they do.
    pub steps: Vec<(StepName, Arc<Counter>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepName {
    pub kind: &'static str,
    /// The kind, with the tag and the pipeline that it calls.
    pub label: String,
}

/// The counters of all pipelines of a node.
#[derive(Debug, Default)]
pub struct Stats {
    pub all: Counter,
    /// With the time at which each was made.
    pipelines: Mutex<BTreeMap<String, (u64, Arc<PipelineCounters>)>>,
}

impl Stats {
    /// The counters for a pipeline with these processors. If it is a new
    /// version of one that is known, processors that stayed keep theirs.
    pub fn counters(&self, id: &str, born: u64, steps: Vec<StepName>) -> Arc<PipelineCounters> {
        let mut pipelines = self.pipelines.lock();
        let before = pipelines.get(id).filter(|(known, _)| *known >= born);
        // Someone may still be at work with one that has been deleted.
        let is_gone = before.is_some_and(|(known, _)| *known > born);
        let before = before.map(|(_, counters)| counters).filter(|_| !is_gone);
        if let Some(before) = before
            && before.steps.iter().map(|(name, _)| name).eq(&steps)
        {
            return before.clone();
        }
        let kept = |at: usize, name: &StepName| {
            let (known, counter) = before?.steps.get(at)?;
            (known == name).then(|| counter.clone())
        };
        let steps = steps.into_iter().enumerate();
        let steps = steps.map(|(at, name)| (name.clone(), kept(at, &name).unwrap_or_default())).collect();
        let mut counters = PipelineCounters { steps, ..Default::default() };
        if let Some(before) = before {
            let Counted { count, failed, time, .. } = before.all.read();
            counters.all = Counter {
                count: count.into(),
                failed: failed.into(),
                nanos: (time.as_nanos() as u64).into(),
                current: 0.into(),
            };
            counters.taken = before.taken.load(Relaxed).into();
            counters.made = before.made.load(Relaxed).into();
        }
        let counters = Arc::new(counters);
        if !is_gone {
            pipelines.insert(id.to_string(), (born, counters.clone()));
        }
        counters
    }

    /// The counters of the pipelines that there still are.
    pub fn of(&self, is_there: impl Fn(&str, u64) -> bool) -> Vec<(String, Arc<PipelineCounters>)> {
        let mut pipelines = self.pipelines.lock();
        pipelines.retain(|id, (born, _)| is_there(id, *born));
        pipelines.iter().map(|(id, (_, counters))| (id.clone(), counters.clone())).collect()
    }
}
