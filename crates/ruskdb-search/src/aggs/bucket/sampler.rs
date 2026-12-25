//! `sampler` and `diversified_sampler`: the best documents of each segment.
//! `random_sampler`: some of all documents.

use std::cmp::Ordering;
use std::hash::{BuildHasher, RandomState};

use ruskdb_common::{Problem, Result};
use tantivy::DocId;

use super::single::{OneBucket, finish_group};
use crate::aggs::answer::{Answer, Answers, Finishing};
use crate::aggs::block::{BLOCK, Block, Collector, Lease, NOWHERE, Owners, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::doc_counts::DocCounts;
use crate::aggs::metric::grow;
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Group, Partial, join_group};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Held, NumberMap, hash_bytes, mix};

pub(crate) struct Sampler {
    size: usize,
    diverse: Option<Diverse>,
}

/// How many documents of a sample may have the same value.
struct Diverse {
    source: Source,
    most: u32,
}

impl Sampler {
    pub fn parse(name: &str, options: &Options<'_>, diverse: bool) -> Result<Self> {
        let size = options.count(name, "shard_size", 1)?.unwrap_or(100);
        if !diverse {
            return Ok(Self { size, diverse: None });
        }
        let hint = options.text("execution_hint")?;
        if let Some(hint) = hint.filter(|hint| !["map", "bytes_hash", "global_ordinals"].contains(hint)) {
            return Err(refused(format!(
                "Unknown `execution_hint`: [{hint}], expected any of [map, bytes_hash, global_ordinals]"
            )));
        }
        let most = options.count(name, "max_docs_per_value", 0)?.unwrap_or(1) as u32;
        let source = Source::parse(options)?;
        Ok(Self { size, diverse: Some(Diverse { source, most }) })
    }
}

/// That what an aggregation does is of no use without others inside.
fn check_not_empty(agg: &Agg, reason: impl FnOnce() -> String) -> Result<()> {
    if agg.subs.aggs.is_empty() { Err(refused(reason())) } else { Ok(()) }
}

impl Aggregation for Sampler {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let diverse = match &self.diverse {
            None => None,
            Some(Diverse { source, most }) => {
                let values = source.bind(binding, Accepts::Anything, "diversified_sampler")?;
                if values.held == Held::Address && !values.is_unmapped() {
                    return Err(refused(format!(
                        "Field [{}] of type [ip] is not supported for aggregation [diversified_sampler]",
                        source.field.as_deref().unwrap_or_default()
                    )));
                }
                Some((values, *most))
            }
        };
        Ok(Box::new(BoundSampler { size: self.size, diverse }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        join_group(parts, subs)
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        if self.diverse.is_some() && finishing.shape(agg).held.is_none() {
            return Ok(Answer::single("sampler", 0, Answers::default()));
        }
        finish_group("sampler", part, agg, finishing)
    }

    fn fields(&self) -> usize {
        0
    }

    fn is_single_bucket(&self) -> bool {
        true
    }

    fn check(&self, agg: &Agg, _: &[&Agg]) -> Result<()> {
        check_not_empty(agg, || "Sampler aggregation must be used with child aggregations.".into())
    }
}

struct BoundSampler {
    size: usize,
    diverse: Option<(Values, u32)>,
}

impl Bound for BoundSampler {
    fn shape(&self) -> Shape {
        self.diverse.as_ref().map(|(values, _)| values.shape()).unwrap_or_default()
    }

    fn needs_scores(&self) -> bool {
        true
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let diverse = match &self.diverse {
            // Without the field there is no telling documents apart.
            Some((values, _)) if values.is_unmapped() => return Ok(OneBucket::boxed(subs, nothing)),
            Some((values, most)) => Some((values.open(segment.reader)?, *most)),
            None => None,
        };
        Ok(Box::new(SampleCollector {
            most: diverse.as_ref().map(|(_, most)| *most),
            column: diverse.map(|(column, _)| column),
            size: self.size,
            samples: Vec::new(),
            held: 0,
            subs,
            doc_counts: segment.doc_counts.cloned(),
            fetched: Fetched::default(),
            lease: Lease::new(segment.budget),
        }))
    }
}

fn nothing(_: &Block<'_>, buckets: &mut [u32]) {
    buckets.fill(NOWHERE);
}

/// A document that may become part of a sample.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Picked {
    score: f32,
    doc: DocId,
    /// The raw value it has, if that matters.
    value: Option<u64>,
}

impl Picked {
    /// The better ones first.
    fn compare(&self, other: &Self) -> Ordering {
        other.score.total_cmp(&self.score).then(self.doc.cmp(&other.doc))
    }
}

#[derive(Default, Clone)]
struct Sample {
    picked: Vec<Picked>,
    /// The last of a full sample. None after it can become part of it.
    last: Option<Picked>,
}

impl Sample {
    /// Leaves the best `size` documents, up to `most` with the same value.
    /// What does not make it now never would: for each document that takes
    /// the place of a better one, that one has the same value.
    fn choose(&mut self, size: usize, most: Option<u32>) {
        self.picked.sort_unstable_by(Picked::compare);
        if let Some(most) = most {
            let mut seen: NumberMap<Option<u64>, u32> = NumberMap::default();
            self.picked.retain(|picked| {
                let seen = seen.entry(picked.value).or_default();
                *seen += 1;
                *seen <= most
            });
        }
        self.picked.truncate(size);
        if self.picked.len() == size {
            self.last = self.picked.last().copied();
        }
    }
}

struct SampleCollector {
    size: usize,
    column: Option<Column>,
    most: Option<u32>,
    /// By bucket of the parent.
    samples: Vec<Sample>,
    held: usize,
    subs: Subs,
    doc_counts: Option<DocCounts>,
    fetched: Fetched,
    lease: Lease,
}

impl Collector for SampleCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        grow(&mut self.samples, block.buckets);
        let mut values: Vec<Option<u64>> = Vec::new();
        if let Some(column) = &self.column {
            column.fetch(block.docs, &mut self.fetched);
            values.resize(block.docs.len(), None);
            for (i, &raw) in self.fetched.raws.iter().enumerate() {
                if values[self.fetched.at(i)].replace(raw).is_some() {
                    return Err(refused("Sample diversifying key must be a single valued-field"));
                }
            }
        }
        for (at, &doc) in block.docs.iter().enumerate() {
            let score = block.scores.map_or(1.0, |scores| scores[at]);
            let picked = Picked { score, doc, value: values.get(at).copied().flatten() };
            let sample = &mut self.samples[block.owners.of(at) as usize];
            if sample.last.is_some_and(|last| last.compare(&picked).is_le()) {
                continue;
            }
            sample.picked.push(picked);
            self.held += 1;
            if sample.picked.len() >= self.size.saturating_mul(2).max(256) {
                self.held -= sample.picked.len();
                sample.choose(self.size, self.most);
                self.held += sample.picked.len();
            }
        }
        let each = size_of::<Picked>();
        self.lease.hold(2 * each * self.held + size_of::<Sample>() * self.samples.len())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut counts = Vec::with_capacity(owners.len());
        let mut all: Vec<(DocId, u32, f32)> = Vec::new();
        for (place, owner) in (0..).zip(owners) {
            let Some(sample) = self.samples.get_mut(*owner as usize) else {
                counts.push(0);
                continue;
            };
            sample.choose(self.size, self.most);
            counts.push(sample.picked.len() as u64);
            all.extend(sample.picked.drain(..).map(|picked| (picked.doc, place, picked.score)));
        }
        all.sort_unstable_by_key(|(doc, place, _)| (*doc, *place));
        let mut weights = Vec::new();
        for some in all.chunks(BLOCK) {
            let docs: Vec<DocId> = some.iter().map(|(doc, ..)| *doc).collect();
            let places: Vec<u32> = some.iter().map(|(_, place, _)| *place).collect();
            let scores: Vec<f32> = some.iter().map(|(.., score)| *score).collect();
            if let Some(counts) = &self.doc_counts {
                counts.of(&docs, &mut weights);
            }
            self.subs.collect(&Block {
                docs: &docs,
                owners: Owners::Each(&places),
                buckets: owners.len() as u32,
                scores: Some(&scores),
                weights: self.doc_counts.is_some().then_some(&weights[..]),
            })?;
        }
        let places: Vec<u32> = (0..owners.len() as u32).collect();
        let subs = self.subs.finish(&places)?;
        let group = |(count, subs)| Partial::Group(Box::new(Group { count, subs }));
        Ok(counts.into_iter().zip(subs).map(group).collect())
    }
}

pub(crate) struct RandomSampler {
    share: f64,
    seed: i32,
    /// Whether the seed was asked for.
    given: bool,
    shard_seed: Option<i32>,
}

/// What can be told from some of the documents.
const SAMPLED: &[&str] = &[
    "adjacency_matrix",
    "auto_date_histogram",
    "avg",
    "cardinality",
    "composite",
    "date_histogram",
    "date_range",
    "extended_stats",
    "filter",
    "filters",
    "geo_bounds",
    "geo_centroid",
    "geo_distance",
    "geohash_grid",
    "geotile_grid",
    "histogram",
    "ip_range",
    "matrix_stats",
    "max",
    "median_absolute_deviation",
    "min",
    "multi_terms",
    "percentile_ranks",
    "percentiles",
    "range",
    "rare_terms",
    "scripted_metric",
    "significant_terms",
    "significant_text",
    "stats",
    "sum",
    "terms",
    "top_hits",
    "top_metrics",
    "value_count",
    "weighted_avg",
];

impl RandomSampler {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let seed = |key| -> Result<Option<i32>> { Ok(options.whole(key)?.map(|seed| seed as i32)) };
        let (given, shard_seed) = (seed("seed")?, seed("shard_seed")?);
        let share = options.number("probability")?;
        let share = share.ok_or_else(|| {
            refused(format!("[random_sampler] aggregation [{name}] must have [probability] set"))
        })?;
        let wrong = match share {
            share if share.is_nan() || share <= 0.0 => "greater than 0.0",
            share if share > 0.5 && share != 1.0 => "between 0.0 and 0.5 or exactly 1.0",
            _ => "",
        };
        if !wrong.is_empty() {
            let reason = refused(format!("[probability] must be {wrong}, was [{share:?}]"));
            return Err(options.failed("probability", reason));
        }
        let seed = given.unwrap_or_else(|| (RandomState::new().hash_one(name) >> 33) as i32);
        Ok(Self { share, seed, given: given.is_some(), shard_seed })
    }

    fn check_inside(name: &str, level: &Level) -> Result<()> {
        for agg in &level.aggs {
            if !SAMPLED.contains(&agg.kind.as_str()) {
                return Err(refused(format!(
                    "[random_sampler] aggregation [{name}] does not support sampling [{}] aggregation [{}]",
                    agg.kind, agg.name
                )));
            }
            let least = agg.what.least();
            if least > 1 {
                let reason = format!(
                    "aggregation [{}] is within a sampling context; min_doc_count, provided [{least}], cannot be \
                     greater than 1",
                    agg.name
                );
                return Err(Problem::bad("status_exception", reason).into());
            }
            Self::check_inside(name, &agg.subs)?;
        }
        Ok(())
    }
}

impl Aggregation for RandomSampler {
    fn bind(&self, _: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let seed = mix(self.seed as u64) ^ self.shard_seed.unwrap_or_default() as u64;
        Ok(Box::new(BoundRandom { share: self.share, seed }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        join_group(parts, subs)
    }

    fn finish(&self, mut part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        if let (Partial::Group(group), true) = (&mut part, self.share < 1.0) {
            group.subs.iter_mut().for_each(|part| part.scale(1.0 / self.share));
        }
        let mut answer = finish_group("random_sampler", part, agg, finishing)?;
        answer.json.insert("seed".into(), self.seed.into());
        if let Some(seed) = self.shard_seed {
            answer.json.insert("shard_seed".into(), seed.into());
        }
        answer.json.insert("probability".into(), self.share.into());
        Ok(answer)
    }

    fn is_single_bucket(&self) -> bool {
        true
    }

    fn is_tied_to_place(&self) -> bool {
        // Nobody could tell what the seed was.
        !self.given
    }

    fn check(&self, agg: &Agg, above: &[&Agg]) -> Result<()> {
        check_not_empty(agg, || {
            format!("[random_sampler] aggregation [{}] must have sub-aggregations", agg.name)
        })?;
        if !above.is_empty() {
            let reason =
                format!("[random_sampler] aggregation [{}] cannot have a parent aggregation", agg.name);
            return Err(refused(reason));
        }
        Self::check_inside(&agg.name, &agg.subs)
    }
}

struct BoundRandom {
    share: f64,
    seed: u64,
}

impl Bound for BoundRandom {
    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        if self.share >= 1.0 {
            return Ok(OneBucket::boxed(subs, |_, _| {}));
        }
        // The same documents each time, for as long as the segment is there.
        let id = segment.reader.segment_id().uuid_string();
        let seed = mix(self.seed ^ hash_bytes(id.as_bytes()));
        let bar = (self.share * u64::MAX as f64) as u64;
        Ok(OneBucket::boxed(subs, move |block, buckets| {
            for (doc, bucket) in block.docs.iter().zip(buckets) {
                if mix(seed ^ u64::from(*doc)) > bar {
                    *bucket = NOWHERE;
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Choosing again and again leaves the same as choosing once.
    #[test]
    fn a_sample_can_be_chosen_step_by_step() {
        let mut seed = 3u64;
        let mut random = |below: u64| {
            seed = mix(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
            seed % below
        };
        for round in 0..200 {
            let (size, most) = (1 + random(20) as usize, 1 + random(3) as u32);
            let most = (round % 3 > 0).then_some(most);
            let all: Vec<Picked> = (0..random(400) as u32)
                .map(|doc| {
                    let value = Some(random(12)).filter(|value| *value > 0);
                    Picked { score: random(9) as f32, doc, value }
                })
                .collect();
            let mut steps = Sample::default();
            for some in all.chunks(1 + random(50) as usize) {
                let last = steps.last;
                steps.picked.extend(some.iter().filter(|p| last.is_none_or(|last| p.compare(&last).is_lt())));
                steps.choose(size, most);
            }
            let mut once = Sample { picked: all.clone(), last: None };
            once.choose(size, most);
            assert_eq!(steps.picked, once.picked, "{size} {most:?}");
            // One by one, the best first.
            let mut sorted = all;
            sorted.sort_by(Picked::compare);
            let mut wanted: Vec<Picked> = Vec::new();
            for picked in sorted {
                let same = wanted.iter().filter(|other| other.value == picked.value).count() as u32;
                if wanted.len() < size && most.is_none_or(|most| same < most) {
                    wanted.push(picked);
                }
            }
            assert_eq!(once.picked, wanted);
        }
    }
}
