//! `percentiles`, `percentile_ranks`, `median_absolute_deviation` and
//! `boxplot`.

use ruskdb_common::{Problem, Result};
use serde_json::{Map, Value};

use super::digest::Digest;
use super::hdr::{self, Histogram};
use super::{by_number, grow, put};
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Owners, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, no_number, refused};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};
use crate::aggs::value::{Held, NumberMap, java_double, number_json};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Method {
    /// With this compression.
    Digest(f64),
    /// Keeping this many significant digits.
    Hdr(u32),
}

#[derive(Debug, Clone, PartialEq)]
enum Asked {
    /// The numbers at these percentages.
    Percents(Vec<f64>),
    /// The percentages these numbers are at.
    Ranks(Vec<f64>),
    Deviation,
    Boxplot,
}

pub(crate) struct Percentiles {
    source: Source,
    asked: Asked,
    method: Method,
    keyed: bool,
}

const PERCENTS: &[f64] = &[1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0];

fn late(options: &Options<'_>, reason: String) -> ruskdb_common::Error {
    let kind = options.kind();
    Problem::bad(
        "x_content_parse_exception",
        format!("Failed to build [{kind}] after last required field arrived"),
    )
    .because(Problem::bad("illegal_argument_exception", reason))
    .into()
}

fn compression(options: &Options<'_>) -> Result<f64> {
    if let Some(hint) = options.text("execution_hint")?
        && !matches!(hint, "default" | "high_accuracy")
    {
        let reason = format!("Invalid execution_hint [{hint}], valid values are [default, high_accuracy]");
        return Err(options.failed("execution_hint", refused(reason)));
    }
    Ok(options.number("compression")?.unwrap_or(100.0))
}

impl Percentiles {
    pub fn parse(kind: &str, name: &str, options: &Options<'_>) -> Result<Self> {
        let source = Source::parse(options)?;
        if kind == "median_absolute_deviation" || kind == "boxplot" {
            let compression = compression(options)?;
            if compression <= 0.0 || compression.is_nan() {
                let reason =
                    format!("[compression] must be greater than 0. Found [{compression:?}] in [{name}]");
                return Err(options.failed("compression", refused(reason)));
            }
            let asked = if kind == "boxplot" { Asked::Boxplot } else { Asked::Deviation };
            return Ok(Self { source, asked, method: Method::Digest(compression), keyed: true });
        }
        let ranks = kind == "percentile_ranks";
        let key = if ranks { "values" } else { "percents" };
        let digest = match options.object("tdigest")? {
            None => None,
            Some(inner) => {
                let compression = compression(&inner).map_err(|e| options.failed("tdigest", e))?;
                if compression < 0.0 || compression.is_nan() {
                    let reason =
                        format!("[compression] must be greater than or equal to 0. Found [{compression:?}]");
                    return Err(options.failed("tdigest", inner.failed("compression", refused(reason))));
                }
                inner.done()?;
                Some(Method::Digest(compression))
            }
        };
        let hdr = match options.object("hdr")? {
            None => None,
            Some(inner) => {
                const DIGITS: &str = "number_of_significant_value_digits";
                let digits = inner.whole(DIGITS)?.unwrap_or(3);
                let digits = u32::try_from(digits).ok().filter(|digits| *digits <= 5).ok_or_else(|| {
                    let reason = refused("[numberOfSignificantValueDigits] must be between 0 and 5");
                    options.failed("hdr", inner.failed(DIGITS, reason))
                })?;
                inner.done()?;
                Some(Method::Hdr(digits))
            }
        };
        let mut numbers = match options.get(key) {
            None if ranks => return Err(late(options, format!("[values] must not be null: [{name}]"))),
            None => PERCENTS.to_vec(),
            Some(value @ Value::String(text)) => match text.parse() {
                Ok(number) => vec![number],
                Err(_) => return Err(options.failed(key, no_number(value))),
            },
            Some(Value::Number(number)) => vec![number.as_f64().unwrap_or_default()],
            _ => options.numbers(key)?.unwrap_or_default(),
        };
        if numbers.is_empty() {
            let what = if ranks { "an empty array" } else { "empty" };
            return Err(late(options, format!("[{key}] must not be {what}: [{name}]")));
        }
        if let Some(wrong) = numbers.iter().find(|n| !ranks && !(0.0..=100.0).contains(*n)) {
            return Err(late(options, format!("percent must be in [0,100], got [{wrong:?}]: [{name}]")));
        }
        numbers.sort_unstable_by(f64::total_cmp);
        numbers.dedup();
        if digest.is_some() && hdr.is_some() {
            return Err(late(options, "Only one percentiles method should be declared.".into()));
        }
        Ok(Self {
            source,
            asked: if ranks { Asked::Ranks(numbers) } else { Asked::Percents(numbers) },
            method: hdr.or(digest).unwrap_or(Method::Digest(100.0)),
            keyed: options.flag("keyed")?.unwrap_or(true),
        })
    }

    fn kind(&self) -> &'static str {
        match (&self.asked, self.method) {
            (Asked::Percents(_), Method::Digest(_)) => "tdigest_percentiles",
            (Asked::Percents(_), Method::Hdr(_)) => "hdr_percentiles",
            (Asked::Ranks(_), Method::Digest(_)) => "tdigest_percentile_ranks",
            (Asked::Ranks(_), Method::Hdr(_)) => "hdr_percentile_ranks",
            (Asked::Deviation, _) => "median_absolute_deviation",
            (Asked::Boxplot, _) => "boxplot",
        }
    }

    fn name(&self) -> &'static str {
        match self.asked {
            Asked::Percents(_) => "percentiles",
            Asked::Ranks(_) => "percentile_ranks",
            Asked::Deviation => "median_absolute_deviation",
            Asked::Boxplot => "boxplot",
        }
    }
}

/// One number of an answer.
fn evaluate(part: &Partial, asked: &Asked, at: f64) -> f64 {
    match (part, asked) {
        (Partial::Digest(digest), Asked::Percents(_)) => digest.quantile(at / 100.0),
        (Partial::Digest(digest), Asked::Ranks(_)) => digest.share(at) * 100.0,
        (Partial::Digest(digest), Asked::Deviation) => digest.deviation(),
        (Partial::Hdr(hdr), Asked::Percents(_)) => hdr.percentile(at),
        (Partial::Hdr(hdr), Asked::Ranks(_)) => hdr.rank(at),
        _ => f64::NAN,
    }
}

/// The numbers of a box plot, by name.
fn box_of(part: &Partial) -> [(&'static str, f64); 7] {
    let (mut ends, mut whiskers) = ((f64::INFINITY, f64::NEG_INFINITY), (f64::NAN, f64::NEG_INFINITY));
    let mut quarter = [f64::NAN; 3];
    if let Partial::Digest(digest) = part {
        (ends, whiskers) = (digest.ends(), digest.whiskers());
        quarter = [0.25, 0.5, 0.75].map(|q| digest.quantile(q));
    }
    [
        ("min", ends.0),
        ("max", ends.1),
        ("q1", quarter[0]),
        ("q2", quarter[1]),
        ("q3", quarter[2]),
        ("lower", whiskers.0),
        ("upper", whiskers.1),
    ]
}

impl Aggregation for Percentiles {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let accepts = match self.asked {
            Asked::Deviation | Asked::Boxplot => Accepts::Quantities,
            _ => Accepts::Numbers,
        };
        let values = self.source.bind(binding, accepts, self.name())?;
        Ok(Box::new(BoundPercentiles { values, method: self.method, asked: self.asked.clone() }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        Ok(match self.method {
            Method::Digest(compression) => {
                let mut all = Digest::new(compression);
                parts!(parts, Digest).for_each(|part| all.merge(*part));
                Partial::Digest(Box::new(all))
            }
            Method::Hdr(digits) => {
                let mut all = Histogram::new(digits);
                parts!(parts, Hdr).for_each(|part| all.merge(*part));
                Partial::Hdr(Box::new(all))
            }
        })
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let format = &finishing.shape(agg).format;
        let kind = self.kind();
        let ats = match &self.asked {
            Asked::Deviation => return Ok(Answer::number(kind, evaluate(&part, &self.asked, 0.0), format)),
            Asked::Boxplot => {
                let (mut json, all) = (Map::new(), box_of(&part));
                for (name, number) in all {
                    match number.is_finite() {
                        true => put(&mut json, name, number, format),
                        false => drop(json.insert(name.into(), number_json(number))),
                    }
                }
                let numbers = all.into_iter().map(|(name, number)| (name.to_string(), number)).collect();
                return Ok(Answer::metric(kind, json, numbers));
            }
            Asked::Percents(ats) | Asked::Ranks(ats) => ats,
        };
        let list: Vec<(f64, f64)> = ats.iter().map(|&at| (at, evaluate(&part, &self.asked, at))).collect();
        let json = Map::from_iter([("values".to_string(), by_number(&list, self.keyed, format))]);
        let numbers = list.into_iter().map(|(at, number)| (java_double(at), number)).collect();
        Ok(Answer::metric(kind, json, numbers))
    }

    fn numbers(&self) -> Numbers {
        match &self.asked {
            Asked::Deviation => Numbers::One,
            Asked::Boxplot => {
                Numbers::Named(box_of(&Partial::Nothing).iter().map(|(name, _)| name.to_string()).collect())
            }
            Asked::Percents(ats) | Asked::Ranks(ats) => {
                Numbers::Named(ats.iter().map(|at| java_double(*at)).collect())
            }
        }
    }
}

struct BoundPercentiles {
    values: Values,
    method: Method,
    asked: Asked,
}

impl Bound for BoundPercentiles {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        let (held, lease, asked) = (column.held(), Lease::new(segment.budget), self.asked.clone());
        let fetched = Fetched::default();
        let finite = |raw: u64| held.number(raw).is_finite();
        let all_finite = column.bounds().is_none_or(|(least, most)| finite(least) && finite(most));
        Ok(match self.method {
            Method::Digest(compression) => Box::new(Digests {
                column,
                held,
                compression,
                asked,
                digests: Vec::new(),
                added: 0,
                all_finite,
                fetched,
                lease,
            }),
            Method::Hdr(digits) => {
                let (zeros, steps) = Default::default();
                let bits = hdr::bits_of(digits);
                Box::new(Hdrs { column, held, bits, asked, zeros, steps, all_finite, fetched, lease })
            }
        })
    }
}

/// Refuses what has no place among other numbers.
fn check(raws: &[u64], held: Held) -> Result<()> {
    match raws.iter().map(|raw| held.number(*raw)).find(|number| !number.is_finite()) {
        Some(number) => Err(refused(format!("Invalid value: {}", java_double(number)))),
        None => Ok(()),
    }
}

struct Digests {
    column: Column,
    held: Held,
    compression: f64,
    asked: Asked,
    digests: Vec<Digest>,
    /// How many numbers there were.
    added: usize,
    all_finite: bool,
    fetched: Fetched,
    lease: Lease,
}

impl Digests {
    fn part(&mut self, owner: u32) -> Partial {
        match self.digests.get_mut(owner as usize) {
            Some(digest) if !digest.is_empty() => {
                digest.settle();
                Partial::Digest(Box::new(digest.clone()))
            }
            _ => Partial::Nothing,
        }
    }
}

fn peek(part: &Partial, asked: &Asked, property: Option<&str>) -> f64 {
    let name = property.unwrap_or_default();
    match asked {
        Asked::Boxplot => {
            box_of(part).iter().find(|(known, _)| *known == name).map_or(f64::NAN, |found| found.1)
        }
        _ => evaluate(part, asked, name.parse().unwrap_or(f64::NAN)),
    }
}

impl Collector for Digests {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        if self.digests.len() < block.buckets as usize {
            self.digests.resize(block.buckets as usize, Digest::new(self.compression));
        }
        self.column.fetch(block.docs, &mut self.fetched);
        let (fetched, held) = (&self.fetched, self.held);
        if !self.all_finite {
            check(&fetched.raws, held)?;
        }
        match block.owners {
            Owners::All(owner) => {
                self.digests[owner as usize].add_all(fetched.raws.iter().map(|&raw| held.number(raw)));
            }
            Owners::Each(owners) => {
                for (i, &raw) in fetched.raws.iter().enumerate() {
                    self.digests[owners[fetched.at(i)] as usize].add(held.number(raw));
                }
            }
        }
        // Each keeps the first few thousand as they are, and no more later.
        self.added += fetched.raws.len();
        let most = (self.compression * 40.0) as usize + 10_000;
        let numbers = self.added.min(self.digests.len().saturating_mul(most));
        self.lease.hold(self.digests.len() * size_of::<Digest>() + 16 * numbers)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        Ok(owners.iter().map(|&owner| self.part(owner)).collect())
    }

    fn peek(&mut self, owners: &[u32], _: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        Ok(owners.iter().map(|&owner| peek(&self.part(owner), &self.asked, property)).collect())
    }
}

struct Hdrs {
    column: Column,
    held: Held,
    bits: u32,
    asked: Asked,
    zeros: Vec<u64>,
    /// Numbers by bucket and step.
    steps: NumberMap<(u32, u32), u64>,
    all_finite: bool,
    fetched: Fetched,
    lease: Lease,
}

impl Hdrs {
    fn parts(&self, owners: &[u32]) -> Vec<Partial> {
        let mut steps: NumberMap<u32, Vec<(u32, u64)>> =
            owners.iter().map(|owner| (*owner, Vec::new())).collect();
        for ((owner, step), count) in &self.steps {
            if let Some(steps) = steps.get_mut(owner) {
                steps.push((*step, *count));
            }
        }
        let part = |owner: &u32| {
            let zeros = self.zeros.get(*owner as usize).copied().unwrap_or(0);
            let all = Histogram::of(self.bits, zeros, steps.remove(owner).unwrap_or_default());
            if all.is_empty() { Partial::Nothing } else { Partial::Hdr(Box::new(all)) }
        };
        owners.iter().map(part).collect()
    }
}

impl Collector for Hdrs {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        grow(&mut self.zeros, block.buckets);
        self.column.fetch(block.docs, &mut self.fetched);
        if !self.all_finite {
            check(&self.fetched.raws, self.held)?;
        }
        for (i, &raw) in self.fetched.raws.iter().enumerate() {
            let (number, owner) = (self.held.number(raw), block.owners.of(self.fetched.at(i)));
            if number < 0.0 {
                return Err(refused("Negative values are not supported by HDR aggregation"));
            }
            match number == 0.0 {
                true => self.zeros[owner as usize] += 1,
                false => *self.steps.entry((owner, hdr::step_of(number, self.bits))).or_default() += 1,
            }
        }
        self.lease.hold(8 * self.zeros.capacity() + 20 * self.steps.capacity())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        Ok(self.parts(owners))
    }

    fn peek(&mut self, owners: &[u32], _: &[usize], property: Option<&str>) -> Result<Vec<f64>> {
        Ok(self.parts(owners).iter().map(|part| peek(part, &self.asked, property)).collect())
    }
}
