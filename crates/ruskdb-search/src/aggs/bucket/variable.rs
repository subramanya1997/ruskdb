//! `variable_width_histogram`: buckets of numbers that are close to each
//! other.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use ruskdb_common::Result;

use super::counter::Counter;
use super::include::Allowed;
use crate::aggs::answer::{Answer, Bucket, Finishing};
use crate::aggs::block::{Block, Collector, Subs};
use crate::aggs::metric::put;
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Cluster, Group, Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Held, Key, Real};

/// Different numbers of a segment up to which each is a cluster to begin
/// with. If there are more, close ones start out together.
const MOST: usize = 50_000;

pub(crate) struct VariableHistogram {
    source: Source,
    wanted: usize,
    /// Buckets that are left before those of other segments are joined.
    kept: usize,
}

impl VariableHistogram {
    pub fn parse(name: &str, options: &Options<'_>) -> Result<Self> {
        let more_than = |key: &'static str, least: i64| -> Result<Option<usize>> {
            match options.whole(key)? {
                Some(n) if n <= least => {
                    let reason = format!("{key} must be greater than [{least}] for [{name}]");
                    Err(options.failed(key, refused(reason)))
                }
                n => Ok(n.map(|n| usize::try_from(n).unwrap_or(usize::MAX))),
            }
        };
        let wanted = more_than("buckets", 0)?.unwrap_or(10);
        let kept = more_than("shard_size", 1)?.unwrap_or(wanted.saturating_mul(50));
        // All numbers are looked at together, so there is nothing to it.
        let first = more_than("initial_buffer", 0)?.unwrap_or(kept.saturating_mul(10).min(MOST));
        if first < wanted {
            return Err(refused(format!(
                "initial_buffer must be at least buckets but was [{first}<{wanted}] for [{name}]"
            )));
        }
        Ok(Self { source: Source::parse(options)?, wanted, kept: kept.clamp(wanted, MOST) })
    }
}

/// Which numbers in a row belong together, so that there are no more than
/// `most` sets: again and again the two whose means are closest are joined.
/// The same number twice always is. Each number comes with how often it is there, the least first. Returns
/// where each set begins.
fn gather(numbers: &[(f64, u64)], most: usize) -> Vec<usize> {
    struct Set {
        mean: f64,
        count: f64,
        before: usize,
        after: usize,
        /// How often it was joined with others.
        version: u32,
    }
    let mut sets: Vec<Set> = numbers
        .iter()
        .enumerate()
        .map(|(at, (mean, count))| Set {
            mean: *mean,
            count: *count as f64,
            before: at.wrapping_sub(1),
            after: at + 1,
            version: 0,
        })
        .collect();
    let pair = |sets: &[Set], at: usize| {
        let (one, other) = (&sets[at], sets.get(sets[at].after)?);
        Some(Reverse((Real::new(other.mean - one.mean), at, one.version, other.version)))
    };
    let mut pairs: BinaryHeap<_> = (0..sets.len()).filter_map(|at| pair(&sets, at)).collect();
    let mut left = sets.len();
    while let Some(Reverse((gap, at, own, version))) = pairs.pop() {
        if left <= most.max(1) && gap != Real::new(0.0) {
            break;
        }
        let other = sets[at].after;
        if sets[at].version != own || sets.get(other).is_none_or(|other| other.version != version) {
            continue;
        }
        let (mean, count, after) = (sets[other].mean, sets[other].count, sets[other].after);
        let set = &mut sets[at];
        let sum = set.count + count;
        set.mean += (mean - set.mean) * (count / sum);
        (set.count, set.after, set.version) = (sum, after, set.version + 1);
        // Nobody finds this one again.
        sets[other].version = u32::MAX;
        if let Some(after) = sets.get_mut(after) {
            after.before = at;
        }
        pairs.extend(pair(&sets, at));
        if let Some(before) = sets.get(sets[at].before).map(|_| sets[at].before) {
            pairs.extend(pair(&sets, before));
        }
        left -= 1;
    }
    (0..sets.len()).filter(|at| sets[*at].version != u32::MAX).collect()
}

/// Joins clusters until there are no more than `most`, in the order of
/// their means.
fn join(mut clusters: Vec<Cluster>, most: usize, subs: &Level) -> Result<Vec<Cluster>> {
    clusters.sort_by(|a, b| a.mean.total_cmp(&b.mean));
    let numbers: Vec<(f64, u64)> =
        clusters.iter().map(|cluster| (cluster.mean, cluster.group.count)).collect();
    let mut starts = gather(&numbers, most).into_iter().skip(1).peekable();
    let mut joined = Vec::with_capacity(most.min(clusters.len()));
    let mut same: Vec<Cluster> = Vec::new();
    for (at, cluster) in clusters.into_iter().enumerate() {
        if starts.next_if_eq(&at).is_some() {
            joined.extend(one(std::mem::take(&mut same), subs)?);
        }
        same.push(cluster);
    }
    joined.extend(one(same, subs)?);
    Ok(joined)
}

/// The mean of numbers that come with how often they are there.
fn mean(numbers: impl Iterator<Item = (f64, u64)> + Clone) -> f64 {
    let (first, _) = numbers.clone().next().unwrap_or_default();
    if numbers.clone().all(|(number, _)| number == first) {
        // Which a sum of many might not give back.
        return first;
    }
    let (sum, count) = numbers.fold((0.0, 0.0), |(sum, count), (number, times)| {
        (sum + number * times as f64, count + times as f64)
    });
    sum / count
}

fn one(mut same: Vec<Cluster>, subs: &Level) -> Result<Option<Cluster>> {
    if same.len() <= 1 {
        return Ok(same.pop());
    }
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for cluster in &same {
        (min, max) = (cluster.min.min(min), cluster.max.max(max));
    }
    let mean = mean(same.iter().map(|cluster| (cluster.mean, cluster.group.count)));
    let group = Group::join(same.into_iter().map(|cluster| cluster.group).collect(), subs)?;
    Ok(Some(Cluster { min, max, mean, group }))
}

impl Aggregation for VariableHistogram {
    fn has_buckets(&self) -> bool {
        true
    }

    fn check(&self, _: &Agg, above: &[&Agg]) -> Result<()> {
        match above.iter().all(|agg| agg.what.is_single_bucket()) {
            true => Ok(()),
            false => Err(refused(
                "[variable_width_histogram] cannot be nested inside an aggregation that collects more than a \
                 single bucket.",
            )),
        }
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Quantities, "variable_width_histogram")?;
        Ok(Box::new(BoundVariable { values, kept: self.kept }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        let clusters = parts!(parts, Clusters).flatten().collect();
        Ok(Partial::Clusters(join(clusters, self.kept, subs)?))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let format = &finishing.shape(agg).format;
        let clusters = if let Partial::Clusters(clusters) = part { clusters } else { Vec::new() };
        let mut clusters = join(clusters, self.wanted, &agg.subs)?;
        // Clusters of several segments may reach into each other.
        clusters.sort_by(|a, b| a.min.total_cmp(&b.min));
        for at in 1..clusters.len() {
            if let [before, after] = &mut clusters[at - 1..=at]
                && before.max > after.min
            {
                let middle = before.max / 2.0 + after.min / 2.0;
                (before.max, after.min) = (middle, middle);
            }
        }
        finishing.add_buckets(clusters.len())?;
        let mut list = Vec::with_capacity(clusters.len());
        for Cluster { min, max, mean, group } in clusters {
            let subs = agg.subs.finish(group.subs, finishing)?;
            let mut bucket = Bucket::with_key(Key::Double(Real::new(mean)), format, group.count, subs);
            put(&mut bucket.json, "min", min, format);
            put(&mut bucket.json, "max", max, format);
            list.push(bucket);
        }
        Ok(Answer::buckets("variable_width_histogram", list, false))
    }
}

struct BoundVariable {
    values: Values,
    kept: usize,
}

impl Bound for BoundVariable {
    fn joins_buckets(&self) -> bool {
        true
    }

    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, mut subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        // Which buckets there will be is clear only at the end.
        subs.defer(segment.budget);
        let held = column.held();
        let counter = Counter::new(column, Allowed::All, subs, segment.budget);
        Ok(Box::new(VariableCollector { counter, held, kept: self.kept }))
    }
}

struct VariableCollector {
    counter: Counter,
    held: Held,
    kept: usize,
}

impl VariableCollector {
    fn clusters(&mut self, owner: u32) -> Result<Partial> {
        let mut values = Vec::new();
        self.counter.tally.each(&[owner], |_, bucket| values.push(bucket));
        if values.is_empty() {
            return Ok(Partial::Nothing);
        }
        values.sort_unstable_by_key(|bucket| bucket.code);
        let mut numbers: Vec<(f64, u64)> = values
            .iter()
            .map(|bucket| (self.held.number(self.counter.raw(bucket.code)), bucket.count))
            .collect();
        // Where each set of values begins.
        let mut starts: Vec<usize> = (0..values.len()).collect();
        if numbers.len() > MOST {
            let (first, last) = (numbers[0].0, numbers[numbers.len() - 1].0);
            let step = |number: f64| ((number - first) / (last - first) * MOST as f64) as usize;
            starts.retain(|&at| at == 0 || step(numbers[at].0) != step(numbers[at - 1].0));
            numbers = sets(&starts, numbers.len())
                .map(|set| {
                    let numbers = numbers[set].iter().copied();
                    (mean(numbers.clone()), numbers.map(|(_, count)| count).sum())
                })
                .collect();
        }
        let starts: Vec<usize> = gather(&numbers, self.kept).into_iter().map(|at| starts[at]).collect();
        let own = |set: std::ops::Range<usize>| values[set].iter().map(|bucket| bucket.number).collect();
        let subs =
            self.counter.tally.subs.finish_sets(&sets(&starts, values.len()).map(own).collect::<Vec<_>>())?;
        let number = |at: usize| self.held.number(self.counter.raw(values[at].code));
        let cluster = |(set, subs): (std::ops::Range<usize>, Vec<Partial>)| {
            let count: u64 = values[set.clone()].iter().map(|bucket| bucket.count).sum();
            Cluster {
                min: number(set.start),
                max: number(set.end - 1),
                mean: mean(set.map(|at| (number(at), values[at].count))),
                group: Group { count, subs },
            }
        };
        Ok(Partial::Clusters(sets(&starts, values.len()).zip(subs).map(cluster).collect()))
    }
}

/// The sets of `count` things that begin at these places.
fn sets(starts: &[usize], count: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    let ends = starts.iter().skip(1).copied().chain([count]);
    starts.iter().zip(ends).map(|(start, end)| *start..end)
}

impl Collector for VariableCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        self.counter.collect(block)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        // There is but one, see `check`.
        owners.iter().map(|owner| self.clusters(*owner)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggs::value::mix;

    /// The same as going through all pairs each time.
    #[test]
    fn the_closest_are_joined_first() {
        fn slowly(numbers: &[(f64, u64)], most: usize) -> Vec<usize> {
            let mut sets: Vec<(usize, f64, f64)> =
                numbers.iter().enumerate().map(|(at, (mean, count))| (at, *mean, *count as f64)).collect();
            while sets.len() > most {
                let gap = |at: &usize| Real::new(sets[at + 1].1 - sets[*at].1);
                let at = (0..sets.len() - 1).min_by_key(gap).unwrap();
                let (_, mean, count) = sets.remove(at + 1);
                let sum = sets[at].2 + count;
                sets[at].1 += (mean - sets[at].1) * (count / sum);
                sets[at].2 = sum;
            }
            sets.iter().map(|set| set.0).collect()
        }
        let mut seed = 11u64;
        let mut random = |below: u64| {
            seed = mix(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
            seed % below
        };
        for _ in 0..300 {
            let mut numbers: Vec<(f64, u64)> =
                (0..1 + random(60)).map(|_| (random(500) as f64 / 4.0, 1 + random(5))).collect();
            numbers.sort_by(|a, b| a.0.total_cmp(&b.0));
            numbers.dedup_by_key(|number| number.0);
            let most = 1 + random(20) as usize;
            assert_eq!(gather(&numbers, most), slowly(&numbers, most), "{numbers:?} {most}");
        }
    }
}
