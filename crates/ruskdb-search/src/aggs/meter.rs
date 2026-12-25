//! What the aggregations of a search spent their time on, for `profile`.
//! Times are those of all segments together, and those of an aggregation
//! include what is in its buckets.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ruskdb_common::Result;
use serde_json::{Map, Value, json};

use super::block::{Block, Collector};
use super::collect::Bound;
use super::partial::Partial;
use super::tree::{Agg, BoundAgg};
use super::value::Held;

#[derive(Default)]
struct Spent {
    nanos: AtomicU64,
    times: AtomicU64,
}

impl Spent {
    fn add(&self, since: Instant, times: usize) {
        // The clock does not see the shortest of them.
        self.nanos.fetch_add((since.elapsed().as_nanos() as u64).max(1), Relaxed);
        self.times.fetch_add(times as u64, Relaxed);
    }
}

/// Of one aggregation.
#[derive(Default)]
struct Meter {
    binding: Spent,
    opening: Spent,
    collecting: Spent,
    settling: Spent,
    finishing: Spent,
    /// Buckets it had an answer for, and those in its answers.
    owners: AtomicU64,
    buckets: AtomicU64,
    /// What its collectors say about their work, numbers summed up.
    details: Mutex<Map<String, Value>>,
}

/// Of the aggregations of a request in one index, by their numbers.
pub(crate) struct Meters(Vec<Meter>);

impl Meters {
    pub fn new(count: usize) -> Arc<Self> {
        Arc::new(Self((0..count).map(|_| Meter::default()).collect()))
    }

    /// Measures looking up what an aggregation needs from an index.
    pub fn binding<T>(&self, number: usize, bind: impl FnOnce() -> T) -> T {
        let since = Instant::now();
        let bound = bind();
        self.0[number].binding.add(since, 1);
        bound
    }

    /// Measures a collector, the making of which began at `since`.
    pub fn on(
        self: &Arc<Self>,
        number: usize,
        inner: Box<dyn Collector>,
        since: Instant,
    ) -> Box<dyn Collector> {
        self.0[number].opening.add(since, 1);
        Box::new(Timed { inner, meters: self.clone(), number })
    }
}

struct Timed {
    inner: Box<dyn Collector>,
    meters: Arc<Meters>,
    number: usize,
}

impl Collector for Timed {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        let since = Instant::now();
        let done = self.inner.collect(block);
        self.meters.0[self.number].collecting.add(since, block.docs.len());
        done
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let meter = &self.meters.0[self.number];
        let since = Instant::now();
        self.inner.settle(owners)?;
        meter.settling.add(since, 1);
        let since = Instant::now();
        let parts = self.inner.finish(owners)?;
        meter.finishing.add(since, 1);
        let mut details = meter.details.lock().unwrap_or_else(PoisonError::into_inner);
        for (name, value) in self.inner.details() {
            let known = details.entry(name).or_insert(Value::Null);
            *known = match (known.as_u64(), value.as_u64()) {
                (Some(known), Some(more)) => (known + more).into(),
                _ => value,
            };
        }
        meter.owners.fetch_add(owners.len() as u64, Relaxed);
        let mut buckets = 0;
        for part in &parts {
            part.each_group(&mut |_| {
                buckets += 1;
                Ok(())
            })?;
        }
        meter.buckets.fetch_add(buckets, Relaxed);
        Ok(parts)
    }

    fn peek(&mut self, owners: &[u32], steps: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        self.inner.peek(owners, steps, property)
    }
}

/// What Elasticsearch calls the implementation closest to the one here.
fn type_name(kind: &str, held: Option<Held>) -> String {
    let words = matches!(held, Some(Held::Word | Held::Address));
    let known = match kind {
        "terms" | "significant_terms" if words => "GlobalOrdinalsStringTermsAggregator",
        "terms" | "significant_terms" if held.is_none() => "UnmappedTermsAggregator",
        "terms" | "significant_terms" => "NumericTermsAggregator",
        "significant_text" => "MapStringTermsAggregator",
        "rare_terms" if words => "StringRareTermsAggregator",
        "rare_terms" => "LongRareTermsAggregator",
        "cardinality" if words => "GlobalOrdCardinalityAggregator",
        "histogram" => "NumericHistogramAggregator",
        "auto_date_histogram" => "AutoDateHistogramAggregator.FromSingle",
        "range" | "date_range" | "geo_distance" => "RangeAggregator",
        "geohash_grid" => "GeoHashGridAggregator",
        "geotile_grid" => "GeoTileGridAggregator",
        "ip_range" => "BinaryRangeAggregator",
        "filter" => "FilterAggregationBuilder.FilterAggregator",
        "filters" => "FiltersAggregator.Compatible",
        kind => {
            let words = kind.split('_').map(|word| {
                let (first, rest) = word.split_at(word.len().min(1));
                first.to_uppercase() + rest
            });
            return words.collect::<String>() + "Aggregator";
        }
    };
    known.to_string()
}

/// What there is to say about a kind besides its times.
fn details(agg: &Agg, held: Option<Held>, meter: &Meter) -> Value {
    let (opened, buckets) = (meter.opening.times.load(Relaxed), meter.buckets.load(Relaxed));
    let words = matches!(held, Some(Held::Word | Held::Address));
    let mut details = meter.details.lock().unwrap_or_else(PoisonError::into_inner).clone();
    details.insert("built_buckets".into(), meter.owners.load(Relaxed).into());
    match agg.kind.as_str() {
        "auto_date_histogram" => {
            details.insert("surviving_buckets".into(), buckets.into());
        }
        "cardinality" => {
            let kinds =
                [("empty", held.is_none()), ("numeric", held.is_some() && !words), ("ordinals", words)];
            for (kind, is_it) in kinds {
                details.insert(format!("{kind}_collectors_used"), if is_it { opened } else { 0 }.into());
            }
            // Words are counted by their numbers, whatever that takes.
            details.insert("ordinals_collectors_overhead_too_high".into(), 0.into());
            details.insert("string_hashing_collectors_used".into(), 0.into());
        }
        _ if agg.what.has_buckets() => {
            details.insert("total_buckets".into(), buckets.into());
        }
        _ => {}
    }
    let strategy = match (agg.kind.as_str(), held) {
        ("significant_terms" | "significant_text", _) => "significant_terms",
        ("terms", Some(Held::Word | Held::Address)) => "terms",
        ("terms", Some(Held::Double)) => "double_terms",
        ("terms", Some(_)) => "long_terms",
        _ => return details.into(),
    };
    details.insert("result_strategy".into(), strategy.into());
    details.into()
}

fn shown(kind: String, name: &str, steps: [(&str, u64, u64); 5], debug: Value) -> Value {
    let mut breakdown = Map::new();
    // Not a step of the search of one index.
    breakdown.insert("reduce".into(), 0.into());
    breakdown.insert("reduce_count".into(), 0.into());
    let mut whole = 0;
    for (step, nanos, times) in steps {
        whole += nanos;
        breakdown.insert(step.into(), nanos.into());
        breakdown.insert(format!("{step}_count"), times.into());
    }
    json!({ "type": kind, "description": name, "time_in_nanos": whole, "breakdown": breakdown, "debug": debug })
}

fn show(meters: &Meters, aggs: &[Agg], bound: &[BoundAgg]) -> Value {
    let one = |(agg, bound): (&Agg, &BoundAgg)| {
        let (meter, held) = (&meters.0[agg.number], bound.what.shape().held);
        let step = |spent: &Spent| (spent.nanos.load(Relaxed), spent.times.load(Relaxed));
        let steps = [
            ("initialize", step(&meter.binding)),
            ("build_leaf_collector", step(&meter.opening)),
            ("collect", step(&meter.collecting)),
            ("post_collection", step(&meter.settling)),
            ("build_aggregation", step(&meter.finishing)),
        ];
        let steps = steps.map(|(name, (nanos, times))| (name, nanos, times));
        let mut shown = shown(type_name(&agg.kind, held), &agg.name, steps, details(agg, held, meter));
        if !agg.subs.aggs.is_empty() {
            shown["children"] = show(meters, &agg.subs.aggs, &bound.subs);
        }
        shown
    };
    aggs.iter().zip(bound).map(one).collect()
}

impl Bound {
    /// What each aggregation did, in Elasticsearch's shape.
    pub fn measured(&self) -> Value {
        match &self.meters {
            Some(meters) => show(meters, &self.request.level.aggs, &self.aggs),
            None => json!([]),
        }
    }

    /// The same where counts of terms were read off the index, all of them
    /// in the time given.
    pub fn counted_in(&self, time: Duration) -> Value {
        let aggs = &self.request.level.aggs;
        let each = time.as_nanos() as u64 / aggs.len().max(1) as u64;
        let one = |agg: &Agg| {
            let meter = self.meters.as_ref().map(|meters| &meters.0[agg.number].binding);
            let bound = meter.map_or((0, 0), |spent| (spent.nanos.load(Relaxed), spent.times.load(Relaxed)));
            let steps = [
                ("initialize", bound.0, bound.1),
                ("build_leaf_collector", 0, 0),
                ("collect", 0, 0),
                ("post_collection", 0, 0),
                ("build_aggregation", each, 1),
            ];
            let debug = json!({ "built_buckets": 1, "result_strategy": "terms" });
            shown("StringTermsAggregatorFromFilters".into(), &agg.name, steps, debug)
        };
        aggs.iter().map(one).collect()
    }
}
