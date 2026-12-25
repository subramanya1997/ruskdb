//! Aggregations with one bucket: `filter`, `global` and `missing`.

use ruskdb_common::{Problem, Result};
use serde_json::Value;

use super::matcher::Matcher;
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, NOWHERE, Subs};
use crate::aggs::column::Column;
use crate::aggs::metric::grow;
use crate::aggs::options::{Options, refused, unparsable};
use crate::aggs::partial::{Group, Partial, join_group};
use crate::aggs::source::{Accepts, Binding, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::leaf::SplitStats;

pub(crate) enum Single {
    Filter(Value),
    Global,
    Missing(Source),
}

impl Single {
    pub fn filter(options: &Options<'_>) -> Self {
        Single::Filter(Value::Object(options.all().clone()))
    }

    pub fn global(name: &str, options: &Options<'_>) -> Result<Self> {
        match options.all().is_empty() {
            true => Ok(Single::Global),
            false => Err(unparsable(format!(
                "Expected [FIELD_NAME] under a [START_OBJECT], but got options for the global aggregation in [{name}]"
            ))),
        }
    }

    pub fn missing(options: &Options<'_>) -> Result<Self> {
        Ok(Single::Missing(Source::parse(options)?))
    }

    fn kind(&self) -> &'static str {
        match self {
            Single::Filter(_) => "filter",
            Single::Global => "global",
            Single::Missing(_) => "missing",
        }
    }
}

/// The answer of an aggregation whose partial result is a [`Group`].
pub(crate) fn finish_group(
    kind: &'static str,
    part: Partial,
    agg: &Agg,
    finishing: &Finishing<'_>,
) -> Result<Answer> {
    let group = if let Partial::Group(group) = part { *group } else { Group::default() };
    finishing.add_buckets(1)?;
    Ok(Answer::single(kind, group.count, agg.subs.finish(group.subs, finishing)?))
}

impl Aggregation for Single {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        Ok(match self {
            Single::Filter(dsl) => Box::new(BoundFilter(Matcher::bind(dsl, binding)?)),
            Single::Global => Box::new(BoundGlobal),
            Single::Missing(source) => {
                Box::new(BoundMissing(source.bind(binding, Accepts::Presence, "missing")?))
            }
        })
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        join_group(parts, subs)
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        finish_group(self.kind(), part, agg, finishing)
    }

    fn is_single_bucket(&self) -> bool {
        true
    }

    fn is_global(&self) -> bool {
        matches!(self, Single::Global)
    }

    fn check(&self, agg: &Agg, above: &[&Agg]) -> Result<()> {
        match above.last() {
            Some(parent) if self.is_global() => Err(refused(format!(
                "Aggregation [{}] cannot have a global sub-aggregation [{}]. Global aggregations can only be defined \
                 as top level aggregations",
                parent.name, agg.name
            ))),
            _ => Ok(()),
        }
    }
}

struct BoundFilter(Matcher);

struct BoundGlobal;

struct BoundMissing(Values);

impl Bound for BoundFilter {
    fn prepare(&self, split: &SplitStats) -> Result<()> {
        self.0.prepare(split)
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let mut matches = self.0.open(segment)?;
        Ok(OneBucket::boxed(subs, move |block, buckets| {
            matches.mark(block.docs, |at, matched| {
                if !matched {
                    buckets[at] = NOWHERE;
                }
            });
        }))
    }
}

impl Bound for BoundGlobal {
    fn collector(&self, _: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        Ok(OneBucket::boxed(subs, |_, _| {}))
    }
}

impl Bound for BoundMissing {
    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let column: Column = self.0.open(segment)?;
        Ok(OneBucket::boxed(subs, move |block, buckets| {
            column.check(block.docs);
            for (doc, bucket) in block.docs.iter().zip(buckets) {
                if column.has(*doc) {
                    *bucket = NOWHERE;
                }
            }
        }))
    }
}

/// Has one bucket for each of the parent, with the same number.
pub(crate) struct OneBucket<F> {
    subs: Subs,
    counts: Vec<u64>,
    buckets: Vec<u32>,
    /// Takes documents out of the block by setting their bucket to
    /// [`NOWHERE`].
    sift: F,
}

impl<F: FnMut(&Block<'_>, &mut [u32]) + Send + 'static> OneBucket<F> {
    pub fn boxed(subs: Subs, sift: F) -> Box<dyn Collector> {
        Box::new(Self { subs, counts: Vec::new(), buckets: Vec::new(), sift })
    }
}

impl<F: FnMut(&Block<'_>, &mut [u32]) + Send> Collector for OneBucket<F> {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        grow(&mut self.counts, block.buckets);
        self.buckets.clear();
        self.buckets.extend((0..block.docs.len()).map(|at| block.owners.of(at)));
        (self.sift)(block, &mut self.buckets);
        let mut any = false;
        for (at, &bucket) in self.buckets.iter().enumerate() {
            if bucket != NOWHERE {
                self.counts[bucket as usize] += block.weight(at);
                any = true;
            }
        }
        if any { self.subs.pass(block, None, &self.buckets, block.buckets) } else { Ok(()) }
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let count = |owner: &u32| self.counts.get(*owner as usize).copied().unwrap_or(0);
        let counts: Vec<u64> = owners.iter().map(count).collect();
        let subs = self.subs.finish(owners)?;
        let group = |(count, subs)| Partial::Group(Box::new(Group { count, subs }));
        Ok(counts.into_iter().zip(subs).map(group).collect())
    }

    fn peek(&mut self, owners: &[u32], steps: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        if !steps.is_empty() {
            return self.subs.peek(owners, steps, property);
        }
        let count = |owner: &u32| self.counts.get(*owner as usize).copied().unwrap_or(0) as f64;
        Ok(owners.iter().map(count).collect())
    }
}

/// The error for a query that has nothing in it.
pub(crate) fn empty_query() -> ruskdb_common::Error {
    Problem::bad("illegal_argument_exception", "query malformed, empty clause found").into()
}
