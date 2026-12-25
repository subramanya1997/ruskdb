//! `min`, `max`, `sum`, `avg`, `value_count`, `stats` and `extended_stats`.

use ruskdb_common::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tantivy::columnar::MonotonicallyMappableToU64;

use super::{as_text, grow, or_null, put};
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Owners, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Partial, parts, scaled};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::{Format, Held, Sum, number_json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    Count,
    Min,
    Max,
    Sum,
    Avg,
    Stats,
    Extended,
}

impl Want {
    fn name(self) -> &'static str {
        match self {
            Want::Count => "value_count",
            Want::Min => "min",
            Want::Max => "max",
            Want::Sum => "sum",
            Want::Avg => "avg",
            Want::Stats => "stats",
            Want::Extended => "extended_stats",
        }
    }
}

pub(crate) struct StatsAgg {
    want: Want,
    source: Source,
    sigma: f64,
}

/// What is known of the values seen. Only what was asked for is right.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Stats {
    pub count: u64,
    pub min: f64,
    pub max: f64,
    pub sum: Sum,
    pub squares: Sum,
    /// How many documents each one stands for.
    pub factor: f64,
}

impl Default for Stats {
    fn default() -> Self {
        let (sum, squares) = Default::default();
        Self { count: 0, min: f64::INFINITY, max: f64::NEG_INFINITY, sum, squares, factor: 1.0 }
    }
}

impl Stats {
    pub fn add(&mut self, number: f64) {
        self.count += 1;
        self.min = self.min.min(number);
        self.max = self.max.max(number);
        self.sum.add(number);
        self.squares.add(number * number);
    }

    fn merge(&mut self, other: &Stats) {
        self.count += other.count;
        // The lesser of two is never the one that is no number.
        let any_is_none = [self.min, self.max, other.min, other.max].iter().any(|number| number.is_nan());
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        if any_is_none {
            self.has_no_number();
        }
        self.sum.merge(other.sum);
        self.squares.merge(other.squares);
    }

    /// Among other values, one that is no number is both the least and the
    /// greatest.
    fn has_no_number(&mut self) {
        (self.min, self.max) = (f64::NAN, f64::NAN);
    }

    pub fn scale(&mut self, by: f64) {
        self.factor *= by;
    }

    fn shown_count(&self) -> u64 {
        scaled(self.count, self.factor)
    }

    fn avg(&self) -> f64 {
        self.sum.get() / self.count as f64
    }

    fn variance(&self, degrees: f64) -> f64 {
        let (sum, count) = (self.sum.get(), self.count as f64);
        let variance = (self.squares.get() - sum * sum / count) / degrees;
        // Rounding may take it below zero.
        if variance < 0.0 { 0.0 } else { variance }
    }

    /// Everything `extended_stats` says, by name.
    pub fn number(&self, name: &str, sigma: f64) -> Option<f64> {
        let count = self.count as f64;
        let population = || self.variance(count);
        let sampling = || self.variance(count - 1.0);
        let bound = |deviation: f64, side: f64| self.avg() + side * sigma * deviation;
        Some(match name {
            "count" => self.shown_count() as f64,
            "min" => self.min,
            "max" => self.max,
            "avg" => self.avg(),
            "sum" => self.sum.get() * self.factor,
            "sum_of_squares" => self.squares.get() * self.factor,
            "variance" | "variance_population" => population(),
            "variance_sampling" => sampling(),
            "std_deviation" | "std_deviation_population" => population().sqrt(),
            "std_deviation_sampling" => sampling().sqrt(),
            "std_upper" | "std_upper_population" => bound(population().sqrt(), 1.0),
            "std_lower" | "std_lower_population" => bound(population().sqrt(), -1.0),
            "std_upper_sampling" => bound(sampling().sqrt(), 1.0),
            "std_lower_sampling" => bound(sampling().sqrt(), -1.0),
            _ => return None,
        })
    }

    pub fn answer(&self, kind: &'static str, extended: Option<f64>, format: &Format) -> Answer {
        let mut json = Map::new();
        json.insert("count".into(), self.shown_count().into());
        let sigma = extended.unwrap_or_default();
        let mut all = |names: &[&str]| {
            for name in names {
                let number = self.number(name, sigma).unwrap_or(f64::NAN);
                if self.count == 0 {
                    json.insert(name.to_string(), or_null(number));
                    continue;
                }
                put(&mut json, name, number, format);
                if name.starts_with("std_")
                    && let Some(text) = as_text(number, format)
                {
                    json.insert(format!("{name}_as_string"), text);
                }
            }
        };
        all(&["min", "max", "avg", "sum"]);
        if extended.is_some() {
            all(EXTENDED);
            if self.count == 0 {
                json.insert("sum_of_squares".into(), Value::Null);
            }
            let mut bounds = Map::new();
            let mut texts = Map::new();
            for name in BOUNDS {
                let number = self.number(&format!("std_{name}"), sigma).unwrap_or(f64::NAN);
                let shown = if self.count == 0 { or_null(number) } else { number_json(number) };
                bounds.insert(name.to_string(), shown);
                if let Some(text) = as_text(number, format).filter(|_| self.count > 0) {
                    texts.insert(name.to_string(), text);
                }
            }
            json.insert("std_deviation_bounds".into(), Value::Object(bounds));
            if !texts.is_empty() {
                json.insert("std_deviation_bounds_as_string".into(), Value::Object(texts));
            }
        }
        let names = PLAIN.iter().chain(if extended.is_some() { EXTENDED } else { &[] });
        let bounds = BOUNDS.iter().filter(|_| extended.is_some()).map(|name| format!("std_{name}"));
        let numbers = names.map(|name| name.to_string()).chain(bounds);
        let numbers = numbers.filter_map(|name| Some((name.clone(), self.number(&name, sigma)?)));
        let numbers = numbers.collect();
        Answer::metric(kind, json, numbers)
    }
}

const PLAIN: &[&str] = &["count", "min", "max", "avg", "sum"];
const EXTENDED: &[&str] = &[
    "sum_of_squares",
    "variance",
    "variance_population",
    "variance_sampling",
    "std_deviation",
    "std_deviation_population",
    "std_deviation_sampling",
];
const BOUNDS: &[&str] =
    &["upper", "lower", "upper_population", "lower_population", "upper_sampling", "lower_sampling"];

impl StatsAgg {
    pub fn parse(want: Want, name: &str, options: &Options<'_>) -> Result<Self> {
        let sigma = match want {
            Want::Extended => options.number("sigma")?.unwrap_or(2.0),
            _ => 2.0,
        };
        if sigma < 0.0 || sigma.is_nan() {
            let reason = format!("[sigma] must be greater than or equal to 0. Found [{sigma:?}] in [{name}]");
            return Err(options.failed("sigma", refused(reason)));
        }
        Ok(Self { want, source: Source::parse(options)?, sigma })
    }
}

impl Aggregation for StatsAgg {
    fn fields(&self) -> usize {
        0
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let accepts = if self.want == Want::Count { Accepts::Anything } else { Accepts::Numbers };
        let values = self.source.bind(binding, accepts, self.want.name())?;
        Ok(Box::new(BoundStats { want: self.want, values, sigma: self.sigma }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let mut all = Stats::default();
        parts!(parts, Stats).for_each(|part| all.merge(&part));
        Ok(Partial::Stats(Box::new(all)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let stats = match part {
            Partial::Stats(stats) => *stats,
            _ => Stats::default(),
        };
        let format = &finishing.shape(agg).format;
        if let (Want::Stats | Want::Extended, Format::Date(date), true) = (self.want, format, stats.count > 0)
        {
            for name in ["min", "max", "avg", "sum"] {
                date.check(name, stats.number(name, self.sigma).unwrap_or(f64::NAN))?;
            }
        }
        let kind = self.want.name();
        Ok(match self.want {
            Want::Count => {
                let count = stats.shown_count();
                let json = Map::from_iter([("value".to_string(), count.into())]);
                Answer::metric(kind, json, vec![("value".into(), count as f64)])
            }
            // Infinite is what the least and greatest of nothing are.
            Want::Min => Answer::number_if(!stats.min.is_infinite(), kind, stats.min, format),
            Want::Max => Answer::number_if(!stats.max.is_infinite(), kind, stats.max, format),
            Want::Avg => Answer::number_if(stats.count > 0, kind, stats.avg(), format),
            Want::Sum => Answer::number_if(true, kind, stats.sum.get() * stats.factor, format),
            Want::Stats => stats.answer(kind, None, format),
            Want::Extended => stats.answer(kind, Some(self.sigma), format),
        })
    }

    fn numbers(&self) -> Numbers {
        let names = |lists: &[&[&str]]| lists.concat().iter().map(|name| name.to_string()).collect();
        match self.want {
            Want::Stats => Numbers::Named(names(&[PLAIN])),
            Want::Extended => {
                let mut all: Vec<String> = names(&[PLAIN, EXTENDED]);
                all.extend(BOUNDS.iter().map(|name| format!("std_{name}")));
                Numbers::Named(all)
            }
            _ => Numbers::One,
        }
    }
}

struct BoundStats {
    want: Want,
    values: Values,
    sigma: f64,
}

impl Bound for BoundStats {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn is_heavy(&self) -> bool {
        false
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        let held = column.held();
        fn boxed<T: Tally + 'static>(
            column: Column,
            segment: &Segment<'_>,
            want: Want,
            sigma: f64,
        ) -> Box<dyn Collector> {
            let (held, lease) = (column.held(), Lease::new(segment.budget));
            let (tallies, fetched) = Default::default();
            Box::new(StatsCollector::<T> { column, held, want, sigma, tallies, fetched, lease })
        }
        let (want, sigma) = (self.want, self.sigma);
        Ok(match want {
            Want::Count => boxed::<Counted>(column, segment, want, sigma),
            Want::Min | Want::Max => boxed::<Ranged>(column, segment, want, sigma),
            Want::Sum | Want::Avg if held.adds_up() => boxed::<Added>(column, segment, want, sigma),
            Want::Sum | Want::Avg if held == Held::Double => boxed::<Summed>(column, segment, want, sigma),
            Want::Stats if held.adds_up() => boxed::<Pair<Added, Ranged>>(column, segment, want, sigma),
            Want::Stats if held == Held::Double => {
                boxed::<Pair<Summed, Ranged>>(column, segment, want, sigma)
            }
            _ => boxed::<Squared>(column, segment, want, sigma),
        })
    }
}

/// What is kept for each bucket, in raw values.
trait Tally: Clone + Default + Send {
    fn add(&mut self, raw: u64, held: Held);

    fn add_all(&mut self, raws: &[u64], held: Held) {
        raws.iter().for_each(|&raw| self.add(raw, held));
    }

    fn count(&self) -> u64;

    /// Fills in what it knows.
    fn tell(&self, held: Held, stats: &mut Stats);
}

#[derive(Clone, Default)]
struct Counted(u64);

impl Tally for Counted {
    #[inline(always)]
    fn add(&mut self, _: u64, _: Held) {
        self.0 += 1;
    }

    fn add_all(&mut self, raws: &[u64], _: Held) {
        self.0 += raws.len() as u64;
    }

    fn count(&self) -> u64 {
        self.0
    }

    fn tell(&self, _: Held, stats: &mut Stats) {
        stats.count = self.0;
    }
}

#[derive(Clone)]
struct Ranged {
    lo: u64,
    hi: u64,
}

impl Default for Ranged {
    fn default() -> Self {
        Self { lo: u64::MAX, hi: 0 }
    }
}

impl Tally for Ranged {
    #[inline(always)]
    fn add(&mut self, raw: u64, _: Held) {
        self.lo = self.lo.min(raw);
        self.hi = self.hi.max(raw);
    }

    fn add_all(&mut self, raws: &[u64], held: Held) {
        let mut range = Ranged::default();
        raws.iter().for_each(|&raw| range.add(raw, held));
        self.lo = self.lo.min(range.lo);
        self.hi = self.hi.max(range.hi);
    }

    /// Not how many, only whether any.
    fn count(&self) -> u64 {
        u64::from(self.lo <= self.hi)
    }

    fn tell(&self, held: Held, stats: &mut Stats) {
        stats.count = stats.count.max(self.count());
        if self.lo <= self.hi {
            (stats.min, stats.max) = (held.number(self.lo), held.number(self.hi));
            if stats.max.is_nan() {
                stats.has_no_number();
            }
        }
    }
}

/// The exact sum of whole numbers, as raw values.
#[derive(Clone, Default)]
struct Added {
    count: u64,
    /// The lower and upper half of the sum.
    sum: [u64; 2],
}

impl Added {
    #[inline(always)]
    fn plus(&mut self, low: u64, high: u64) {
        let (sum, carry) = self.sum[0].overflowing_add(low);
        self.sum = [sum, self.sum[1] + high + u64::from(carry)];
    }
}

impl Tally for Added {
    #[inline(always)]
    fn add(&mut self, raw: u64, _: Held) {
        self.count += 1;
        self.plus(raw, 0);
    }

    fn add_all(&mut self, raws: &[u64], _: Held) {
        // Halves cannot overflow, which lets several be added at once.
        let (mut low, mut high) = (0u64, 0u64);
        for raw in raws {
            low += raw & 0xffff_ffff;
            high += raw >> 32;
        }
        let sum = u128::from(low) + (u128::from(high) << 32);
        self.count += raws.len() as u64;
        self.plus(sum as u64, (sum >> 64) as u64);
    }

    fn count(&self) -> u64 {
        self.count
    }

    fn tell(&self, held: Held, stats: &mut Stats) {
        stats.count = self.count;
        let raws = u128::from(self.sum[0]) | u128::from(self.sum[1]) << 64;
        stats.sum = Sum::from(held.sum(raws, self.count));
    }
}

#[derive(Clone, Default)]
struct Summed {
    count: u64,
    sum: Sum,
}

impl Tally for Summed {
    #[inline(always)]
    fn add(&mut self, raw: u64, _: Held) {
        self.count += 1;
        self.sum.add(f64::from_u64(raw));
    }

    fn add_all(&mut self, raws: &[u64], _: Held) {
        let mut sum = self.sum;
        raws.iter().for_each(|&raw| sum.add(f64::from_u64(raw)));
        self.sum = sum;
        self.count += raws.len() as u64;
    }

    fn count(&self) -> u64 {
        self.count
    }

    fn tell(&self, _: Held, stats: &mut Stats) {
        stats.count = self.count;
        stats.sum = self.sum;
    }
}

#[derive(Clone, Default)]
struct Pair<A, B>(A, B);

impl<A: Tally, B: Tally> Tally for Pair<A, B> {
    #[inline(always)]
    fn add(&mut self, raw: u64, held: Held) {
        self.0.add(raw, held);
        self.1.add(raw, held);
    }

    fn add_all(&mut self, raws: &[u64], held: Held) {
        self.0.add_all(raws, held);
        self.1.add_all(raws, held);
    }

    fn count(&self) -> u64 {
        self.0.count()
    }

    fn tell(&self, held: Held, stats: &mut Stats) {
        self.0.tell(held, stats);
        self.1.tell(held, stats);
    }
}

/// All there is, for any column.
#[derive(Clone, Default)]
struct Squared(Stats);

impl Tally for Squared {
    #[inline(always)]
    fn add(&mut self, raw: u64, held: Held) {
        self.0.add(held.number(raw));
    }

    fn count(&self) -> u64 {
        self.0.count
    }

    fn tell(&self, _: Held, stats: &mut Stats) {
        *stats = self.0;
        // Of numbers it would be infinite at most.
        if stats.squares.get().is_nan() {
            stats.has_no_number();
        }
    }
}

struct StatsCollector<T> {
    column: Column,
    held: Held,
    want: Want,
    sigma: f64,
    tallies: Vec<T>,
    fetched: Fetched,
    lease: Lease,
}

impl<T: Tally> StatsCollector<T> {
    fn stats(&self, owner: u32) -> Stats {
        let mut stats = Stats::default();
        if let Some(tally) = self.tallies.get(owner as usize).filter(|tally| tally.count() > 0) {
            tally.tell(self.held, &mut stats);
        }
        stats
    }
}

impl<T: Tally> Collector for StatsCollector<T> {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        grow(&mut self.tallies, block.buckets);
        self.lease.hold(self.tallies.capacity() * size_of::<T>())?;
        let (tallies, held) = (&mut self.tallies[..], self.held);
        if self.want == Want::Count && self.column.is_full() {
            // One value each, whatever it is.
            match block.owners {
                Owners::All(owner) => {
                    let tally = &mut tallies[owner as usize];
                    block.docs.iter().for_each(|_| tally.add(0, held));
                }
                Owners::Each(owners) => owners.iter().for_each(|&owner| tallies[owner as usize].add(0, held)),
            }
            return Ok(());
        }
        self.fetched.only_values = matches!(block.owners, Owners::All(_));
        // A set of strings has each once; numbers are a list.
        match held {
            Held::Word | Held::Address => self.column.fetch_kept(block.docs, &mut self.fetched),
            _ => self.column.fetch(block.docs, &mut self.fetched),
        }
        let fetched = &self.fetched;
        match block.owners {
            Owners::All(owner) => tallies[owner as usize].add_all(&fetched.raws, held),
            Owners::Each(owners) if fetched.aligned => {
                for (&raw, &owner) in fetched.raws.iter().zip(owners) {
                    tallies[owner as usize].add(raw, held);
                }
            }
            Owners::Each(owners) => {
                for (&raw, &at) in fetched.raws.iter().zip(&fetched.at) {
                    tallies[owners[at as usize] as usize].add(raw, held);
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |&owner: &u32| match self.stats(owner) {
            Stats { count: 0, .. } => Partial::Nothing,
            stats => Partial::Stats(Box::new(stats)),
        };
        Ok(owners.iter().map(part).collect())
    }

    fn peek(&mut self, owners: &[u32], _: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        let name = match self.want {
            Want::Count => "count",
            Want::Min => "min",
            Want::Max => "max",
            Want::Sum => "sum",
            Want::Avg => "avg",
            Want::Stats | Want::Extended => property.unwrap_or_default(),
        };
        let number = |&owner: &u32| self.stats(owner).number(name, self.sigma).unwrap_or(f64::NAN);
        Ok(owners.iter().map(number).collect())
    }
}
