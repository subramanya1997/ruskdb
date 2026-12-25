//! What a search spent its time on, in Elasticsearch's shape. Splits are
//! searched side by side, so times may add up to more than a search took.
//! Clauses of a query are not timed one by one: that would keep them from
//! being run together, which is what makes them fast.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::describe::Described;

/// A step of loading hits, under the name it has in Elasticsearch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    /// All of them.
    Whole,
    /// Reading a document as it is stored.
    Stored,
    /// Taking its source apart.
    Source,
    Explain,
    Columns,
    Fields,
    Filter,
    Numbers,
    Highlight,
    Named,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Whole => "fetch",
            Self::Stored => "load_stored_fields",
            Self::Source => "load_source",
            Self::Explain => "ExplainPhase",
            Self::Columns => "FetchDocValuesPhase",
            Self::Fields => "FetchFieldsPhase",
            Self::Filter => "FetchSourcePhase",
            Self::Numbers => "FetchVersionPhase",
            Self::Highlight => "HighlightPhase",
            Self::Named => "MatchedQueriesPhase",
        }
    }
}

/// How long something took, and how often it was done.
type Spent = (Duration, usize);

/// Measures the steps of loading the hits of one index.
#[derive(Debug, Default)]
pub(crate) struct Clock(Mutex<BTreeMap<Step, Spent>>);

impl Clock {
    pub fn add(&self, step: Step, time: Duration, times: usize) {
        let mut all = self.0.lock();
        let spent = all.entry(step).or_default();
        spent.0 += time;
        spent.1 += times;
    }

    /// Does something, on the clock if there is one.
    pub fn time<T>(clock: Option<&Self>, step: Step, times: usize, work: impl FnOnce() -> T) -> T {
        let Some(clock) = clock else { return work() };
        let started = Instant::now();
        let done = work();
        clock.add(step, started.elapsed(), times);
        done
    }

    /// `None` if there were no hits to load.
    fn show(&self) -> Option<Value> {
        let all = self.0.lock();
        let (whole, _) = all.get(&Step::Whole)?;
        let mut breakdown = Map::new();
        let mut children = Vec::new();
        for (step, (time, times)) in all.iter().filter(|(step, _)| **step != Step::Whole) {
            let (name, time) = (step.name(), nanos(*time));
            match step {
                Step::Stored | Step::Source => {
                    breakdown.insert(name.into(), time);
                    breakdown.insert(format!("{name}_count"), json!(times));
                }
                _ => children.push(json!({
                    "type": name, "description": "", "time_in_nanos": time,
                    "breakdown": { "process": time, "process_count": times },
                })),
            }
        }
        let mut shown = json!({
            "type": Step::Whole.name(), "description": "", "time_in_nanos": nanos(*whole),
            "breakdown": breakdown, "debug": { "stored_fields": ["_id", "_source"] },
        });
        if !children.is_empty() {
            shown["children"] = children.into();
        }
        Some(shown)
    }
}

/// How long the parts of a search took in one index.
#[derive(Debug, Default)]
pub(crate) struct Times {
    /// Making queries of what was asked.
    pub planning: Duration,
    /// Opening splits, and reading ahead what the query needs of them.
    pub opening: Duration,
    /// Finding and scoring documents, and keeping the best.
    pub matching: Duration,
    /// Going over the matches for the aggregations.
    pub aggregating: Duration,
    /// Putting together what the splits have found.
    pub merging: Duration,
    /// Of each rescorer: scoring, and all of it.
    pub rescoring: Vec<(Duration, Duration)>,
}

/// What a search did in one index.
#[derive(Debug, Default)]
pub(crate) struct Profile {
    pub query: Described,
    /// The query of each rescorer, and how many hits it looks at.
    pub passes: Vec<(Described, usize)>,
    pub times: Times,
    pub splits: usize,
    pub matches: u64,
    pub wants_hits: bool,
    pub aggregates: bool,
}

/// What Elasticsearch times apart for each query. All but opening and
/// matching is 0 here: iterating and scoring are one.
const PARTS: [&str; 11] = [
    "advance",
    "build_scorer",
    "compute_max_score",
    "count_weight",
    "create_weight",
    "into_bit_set",
    "match",
    "next_doc",
    "score",
    "set_min_competitive_score",
    "shallow_advance",
];

fn nanos(time: Duration) -> Value {
    json!(time.as_nanos() as u64)
}

fn timed_query(query: &Described, opening: Spent, matching: Spent) -> Value {
    let mut breakdown = Map::new();
    for part in PARTS {
        let (time, times) = match part {
            "build_scorer" => opening,
            "next_doc" => matching,
            _ => Spent::default(),
        };
        breakdown.insert(part.into(), nanos(time));
        breakdown.insert(format!("{part}_count"), json!(times));
    }
    json!({
        "type": query.kind, "description": query.text, "time_in_nanos": nanos(opening.0 + matching.0),
        "breakdown": breakdown,
    })
}

impl Profile {
    /// An index as the one shard it is, on the node that searched it.
    pub fn show(&self, node: &str, index: &str, fetch: Option<&Clock>) -> Value {
        let times = &self.times;
        let matching = (times.matching, self.matches as usize);
        let mut queries = vec![timed_query(&self.query, (times.opening, self.splits), matching)];
        let mut rescorers = Vec::new();
        for (at, ((query, window), (scoring, whole))) in self.passes.iter().zip(&times.rescoring).enumerate()
        {
            let mut shown = timed_query(query, Spent::default(), (*scoring, *window));
            shown["debug"] = json!({ "rescorer": at });
            queries.push(shown);
            let kind = if query.kind == "ScriptScoreQuery" { "script" } else { "query" };
            rescorers.push(json!({
                "type": kind, "description": query.text, "time_in_nanos": nanos(*whole), "breakdown": {},
                "debug": { "window_size": window },
            }));
        }
        let reason = if self.wants_hits { "search_top_hits" } else { "search_count" };
        let mut collectors =
            vec![json!({ "name": "MergeSplits", "reason": reason, "time_in_nanos": nanos(times.merging) })];
        if self.aggregates {
            let time = nanos(times.aggregating);
            collectors
                .push(json!({ "name": "Aggregations", "reason": "aggregation", "time_in_nanos": time }));
        }
        let mut shard = json!({
            "id": format!("[{node}][{index}][0]"), "node_id": node, "shard_id": 0, "index": index,
            "cluster": "(local)",
            "searches": [{ "query": queries, "rewrite_time": nanos(times.planning), "collector": collectors }],
            "aggregations": [],
        });
        if !rescorers.is_empty() {
            shard["rescore"] = rescorers.into();
        }
        if let Some(fetch) = fetch.and_then(Clock::show) {
            shard["fetch"] = fetch;
        }
        shard
    }
}
