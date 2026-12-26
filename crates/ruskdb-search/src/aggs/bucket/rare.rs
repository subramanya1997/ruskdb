//! `rare_terms`: a bucket for each value that few documents have.

use ruskdb_common::Result;

use super::counter::Counter;
use super::include::Filter;
use super::tally::Counted;
use super::terms::{kind_of, unify_whole};
use crate::aggs::answer::{Answer, Bucket, Finishing};
use crate::aggs::block::{Block, Collector, MAX_BUCKETS, Subs, check_buckets};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Keyed, Partial, join_keyed};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Held, hash_key};

/// The most documents a value may be asked to have.
const MAX_COUNT: i64 = 100;

/// Values a segment may tell of. Some may turn out not to be rare, but not
/// so many that the answer could have the rest.
const MAX_TOLD: usize = 4 * MAX_BUCKETS;

pub(crate) struct RareTerms {
    source: Source,
    filter: Filter,
    /// The most documents a value may have.
    most: u64,
}

impl RareTerms {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let most = options.whole("max_doc_count")?.unwrap_or(1);
        let bound = match most {
            n if n < 1 => Some("greater than 0.".to_owned()),
            n if n > MAX_COUNT => Some(format!("less than or equal to {MAX_COUNT}.")),
            _ => None,
        };
        if let Some(bound) = bound {
            let reason = format!("[max_doc_count] must be {bound} Found [{most}] in [{name}]");
            return Err(options.failed("max_doc_count", refused(reason)));
        }
        // Counts are exact, whatever is asked for.
        if let Some(precision) = options.number("precision")?
            && precision < 0.00001
        {
            let reason = format!("[precision] must be greater than 0.00001 in [{name}]");
            return Err(options.failed("precision", refused(reason)));
        }
        Ok(Self { source: Source::parse(options)?, filter: Filter::parse(options)?, most: most as u64 })
    }
}

impl Aggregation for RareTerms {
    fn has_buckets(&self) -> bool {
        true
    }

    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Anything, "rare_terms")?;
        if values.held == Held::Double && !values.is_unmapped() {
            return Err(refused("RareTerms aggregation does not support floating point fields."));
        }
        self.filter.check(&agg.name, values.held, &values.format)?;
        Ok(Box::new(BoundRare { values, filter: self.filter.clone(), most: self.most }))
    }

    fn merge(&self, mut parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        unify_whole(&mut parts);
        let mut keyed = join_keyed(parts, subs)?;
        let mut gone = Vec::new();
        keyed.buckets.retain(|(key, group)| {
            if keyed.gone.is_empty() && group.count <= self.most {
                return true;
            }
            let hash = hash_key(key);
            if keyed.gone.binary_search(&hash).is_ok() {
                return false;
            }
            if group.count > self.most {
                gone.push(hash);
            }
            group.count <= self.most
        });
        keyed.gone.append(&mut gone);
        keyed.gone.sort_unstable();
        Ok(Partial::Keyed(Box::new(keyed)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let shape = finishing.shape(agg);
        let mut buckets = if let Partial::Keyed(keyed) = part { keyed.buckets } else { Vec::new() };
        finishing.add_buckets(buckets.len())?;
        // Those with as many documents stay in the order of their keys.
        buckets.sort_by_key(|(_, group)| group.count);
        let mut list = Vec::with_capacity(buckets.len());
        for (key, group) in buckets {
            let subs = agg.subs.finish(group.subs, finishing)?;
            list.push(Bucket::with_key(key, &shape.format, group.count, subs));
        }
        let kind = if kind_of(shape) == "sterms" { "srareterms" } else { "lrareterms" };
        Ok(Answer::buckets(kind, list, false))
    }
}

struct BoundRare {
    values: Values,
    filter: Filter,
    most: u64,
}

impl Bound for BoundRare {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, mut subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        let allowed = self.filter.allowed(&column, &self.values.format, segment)?;
        if subs.is_heavy() {
            subs.defer(segment.budget);
        }
        let counter = Counter::new(column, allowed, subs, segment.budget);
        Ok(Box::new(RareCollector { counter, most: self.most, alone: segment.alone }))
    }
}

struct RareCollector {
    counter: Counter,
    most: u64,
    /// Whether nobody else has to know which values are not rare.
    alone: bool,
}

impl Collector for RareCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        self.counter.collect(block)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut rare: Vec<Vec<Counted>> = vec![Vec::new(); owners.len()];
        let mut others: Vec<Vec<u64>> = vec![Vec::new(); owners.len()];
        let mut told = 0;
        self.counter.tally.each(owners, |place, bucket| {
            if bucket.count <= self.most {
                told += 1;
                if told <= MAX_TOLD {
                    rare[place].push(bucket);
                }
            } else if !self.alone {
                others[place].push(bucket.code);
            }
        });
        if told > MAX_TOLD {
            check_buckets(told)?;
        }
        let hashes = others.into_iter().map(|codes| self.counter.hashes(codes));
        let hashes = hashes.collect::<Result<Vec<_>>>()?;
        let groups = self.counter.groups(rare)?;
        Ok(groups
            .into_iter()
            .zip(hashes)
            .map(|(buckets, mut gone)| {
                gone.sort_unstable();
                Partial::Keyed(Box::new(Keyed { buckets, gone, ..Keyed::default() }))
            })
            .collect())
    }
}
