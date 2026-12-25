//! `histogram` and `date_histogram`: buckets that follow each other at
//! intervals.

use ruskdb_common::{Problem, Result};
use ruskdb_dates::{Interval, Rounding, parse_offset};
use serde_json::Value;
use tantivy::columnar::MonotonicallyMappableToU64;

use super::spans::BoundSpans;
use super::tally::{Codes, Tally};
use super::terms::Sizes;
use crate::aggs::answer::{Answer, Answers, Bucket, Finishing};
use crate::aggs::block::{Block, Collector, MAX_BUCKETS, Subs, check_buckets};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::order::{self, By, Order, sort_by};
use crate::aggs::partial::{Group, Keyed, Partial, join_keyed};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values, parse_number, time_zone};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Format, Held, Key, Real, java_double};

/// How values are put into buckets.
#[derive(Debug, Clone)]
pub(crate) enum Steps {
    Numbers { interval: f64, offset: f64 },
    Dates(Rounding),
}

pub(crate) struct Histogram {
    source: Source,
    how: Steps,
    least: u64,
    order: order::Asked,
    keyed: bool,
    /// From where to where there are buckets even if they are empty, and
    /// outside of what there are none.
    extended: Asked,
    hard: Asked,
}

/// Limits as written.
#[derive(Debug, Clone, Default)]
struct Asked {
    min: Option<Value>,
    max: Option<Value>,
}

/// The same as numbers.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Limits {
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl Asked {
    fn parse(key: &'static str, options: &Options<'_>) -> Result<Self> {
        let Some(limits) = options.object(key)? else { return Ok(Self::default()) };
        let asked =
            Self { min: limits.get_nullable("min").cloned(), max: limits.get_nullable("max").cloned() };
        limits.done().map_err(|e| options.failed(key, e))?;
        Ok(asked)
    }

    fn resolve(&self, values: &Values, now: i128) -> Result<Limits> {
        let number = |value: &Option<Value>| -> Result<Option<f64>> {
            let Some(value) = value else { return Ok(None) };
            if let (Format::Date(date), Value::String(text)) = (&values.format, value) {
                let nanos = date.format.date_math(text, now, date.zone.as_ref(), false);
                let nanos = nanos.map_err(|e| Problem::bad("parse_exception", e.to_string()))?;
                return Ok(Some(nanos.div_euclid(1_000_000) as f64));
            }
            parse_number(value, &values.format).map(Some)
        };
        Ok(Limits { min: number(&self.min)?, max: number(&self.max)? })
    }
}

impl Histogram {
    pub fn numbers(name: &str, options: &Options<'_>) -> Result<Self> {
        let interval = options.number("interval")?;
        if interval.is_some_and(|interval| interval.is_nan() || interval <= 0.0) {
            let reason = format!("[interval] must be >0 for histogram aggregation [{name}]");
            return Err(options.failed("interval", refused(reason)));
        }
        let interval = interval.ok_or_else(|| refused("interval must be positive, got: 0.0"))?;
        let offset = options.number("offset")?.unwrap_or(0.0);
        // Only the part within an interval matters, but it shifts by that.
        let how = Steps::Numbers { interval, offset };
        Self::parse(name, options, how, Source::parse(options)?)
    }

    pub fn dates(name: &str, options: &Options<'_>) -> Result<Self> {
        let source = Source::parse(options)?;
        let how = Steps::of_dates(options, source.zone.as_deref())?;
        Self::parse(name, options, how, source)
    }

    fn parse(name: &str, options: &Options<'_>, how: Steps, source: Source) -> Result<Self> {
        Ok(Self {
            source,
            how,
            least: Sizes::least(name, options, "min_doc_count", "minDocCount")?.unwrap_or(0),
            order: order::parse(options)?.unwrap_or_else(|| vec![("_key".into(), false)]),
            keyed: options.flag("keyed")?.unwrap_or(false),
            extended: Asked::parse("extended_bounds", options)?,
            hard: Asked::parse("hard_bounds", options)?,
        })
    }

    fn kind(&self) -> &'static str {
        match self.how {
            Steps::Numbers { .. } => "histogram",
            Steps::Dates(_) => "date_histogram",
        }
    }
}

fn limits_text(limits: &Limits, format: &Format) -> String {
    let one = |limit: Option<f64>| {
        limit.map_or(String::new(), |limit| format.number(limit).unwrap_or_else(|| java_double(limit)))
    };
    format!("[{}--{}]", one(limits.min), one(limits.max))
}

impl Aggregation for Histogram {
    fn bind(&self, binding: &Binding<'_>, agg: &Agg) -> Result<Box<dyn Bound>> {
        Order::resolve(&self.order, &agg.subs)?;
        let accepts = if let Steps::Dates(_) = self.how { Accepts::Dates } else { Accepts::Numbers };
        let (values, ends) = match self.source.bind_spans(binding, accepts)? {
            Some((values, ends)) => (values, Some(ends)),
            None => (self.source.bind(binding, accepts, self.kind())?, None),
        };
        let mut extended = self.extended.resolve(&values, binding.occasion.now)?;
        let mut hard = self.hard.resolve(&values, binding.occasion.now)?;
        for (limits, key) in [(&extended, "extended_bounds"), (&hard, "hard_bounds")] {
            if let (Some(min), Some(max)) = (limits.min, limits.max)
                && min > max
            {
                let text = |n: f64| values.format.number(n).unwrap_or_else(|| java_double(n));
                return Err(refused(format!(
                    "[{key}.min][{}] cannot be greater than [{key}.max][{}] for histogram aggregation [{}]",
                    text(min),
                    text(max),
                    agg.name
                )));
            }
        }
        let below = matches!((extended.min, hard.min), (Some(a), Some(b)) if a < b);
        let above = matches!((extended.max, hard.max), (Some(a), Some(b)) if a > b);
        if below || above {
            return Err(refused(format!(
                "Extended bounds have to be inside hard bounds, hard bounds: {}, extended bounds: {}",
                limits_text(&hard, &values.format),
                limits_text(&extended, &values.format)
            )));
        }
        if let Steps::Dates(rounding) = &self.how {
            // Limits name buckets as they would be without the offset. It then
            // moves those that are to be there at least, but not the limits
            // outside of which there are none.
            let (plain, offset) = rounding.split_offset();
            let round = |limit: f64| plain.round(limit as i64);
            for limit in [&mut hard.min, &mut hard.max] {
                *limit = limit.map(|limit| round(limit) as f64);
            }
            for limit in [&mut extended.min, &mut extended.max] {
                *limit = limit.map(|limit| round(limit).saturating_add(offset) as f64);
            }
        }
        let how = self.how.clone();
        Ok(match ends {
            Some(ends) => Box::new(BoundSpans { values, ends, how, extended, hard }),
            None => Box::new(BoundHistogram { values, how, extended, hard }),
        })
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let shape = finishing.shape(agg);
        let keyed = if let Partial::Keyed(keyed) = part { *keyed } else { Keyed::default() };
        let mut buckets = keyed.buckets;
        if self.least == 0 {
            buckets = self.how.fill(buckets, shape.limits)?;
        } else {
            buckets.retain(|(_, group)| group.count >= self.least);
        }
        finishing.add_buckets(buckets.len())?;
        let mut list = Vec::with_capacity(buckets.len());
        for (key, group) in buckets {
            let subs = agg.subs.finish(group.subs, finishing)?;
            list.push(self.bucket(key, group.count, subs, &shape.format));
        }
        let order = Order::resolve(&self.order, &agg.subs)?;
        match order.0.as_slice() {
            [(By::Key, false), ..] => {}
            [(By::Key, true), ..] => list.reverse(),
            _ => sort_by(&mut list, &order, |b| b.count, |b| &b.subs, |b| &b.key),
        }
        Ok(Answer::buckets(self.kind(), list, self.keyed))
    }

    fn has_buckets(&self) -> bool {
        true
    }

    fn is_histogram(&self) -> bool {
        true
    }

    fn least(&self) -> u64 {
        self.least
    }
}

impl Histogram {
    fn bucket(&self, key: Key, count: u64, subs: Answers, format: &Format) -> Bucket {
        let key = self.how.start(key);
        let mut bucket = Bucket::with_key(key, format, count, subs);
        if self.keyed {
            let name = bucket.json.get("key_as_string").and_then(|text| text.as_str().map(str::to_owned));
            bucket.name = Some(name.unwrap_or_else(|| match &bucket.key {
                Key::Double(number) => java_double(number.get()),
                key => key.to_json().to_string(),
            }));
        }
        bucket
    }
}

type Buckets = Vec<(Key, Group)>;

/// The number that is as many steps from the offset.
fn start(interval: f64, offset: f64, steps: Key) -> Key {
    match steps {
        Key::Double(steps) => Key::Double(Real::new(steps.get() * interval + offset)),
        key => key,
    }
}

impl Steps {
    /// Where the bucket with this key begins.
    pub fn start(&self, key: Key) -> Key {
        match self {
            Steps::Numbers { interval, offset } => start(*interval, *offset, key),
            Steps::Dates(_) => key,
        }
    }

    /// Reads the options that say what intervals of time are meant.
    pub fn of_dates(options: &Options<'_>, zone: Option<&str>) -> Result<Self> {
        let failed =
            |key: &'static str, e: ruskdb_dates::DateError| options.failed(key, refused(e.to_string()));
        let interval = match (options.text("calendar_interval")?, options.text("fixed_interval")?) {
            (Some(text), None) => Interval::calendar(text).map_err(|e| failed("calendar_interval", e))?,
            (None, Some(text)) => Interval::fixed(text).map_err(|e| failed("fixed_interval", e))?,
            (Some(_), Some(_)) => {
                let cause = "Cannot use [fixed_interval] with [calendar_interval] configuration option.";
                return Err(options.failed("fixed_interval", refused(cause)));
            }
            (None, None) => {
                return Err(refused("Invalid interval specified, must be non-null and non-empty"));
            }
        };
        let offset = match options.get("offset") {
            Some(Value::Number(millis)) => millis.as_i64().unwrap_or(0),
            Some(_) => {
                let text = options.text("offset")?.unwrap_or_default();
                parse_offset(text).map_err(|e| failed("offset", e))?
            }
            None => 0,
        };
        let zone = time_zone(zone.unwrap_or("UTC"))?;
        Ok(Steps::Dates(Rounding::new(interval, zone, offset).map_err(|e| refused(e.to_string()))?))
    }

    /// The bucket a number is in: how many steps it is away from zero, or
    /// the date it begins.
    pub fn key(&self, number: f64) -> Key {
        match self {
            Steps::Numbers { interval, offset } => {
                Key::Double(Real::new(((number - offset) / interval).floor()))
            }
            Steps::Dates(rounding) => Key::Long(rounding.round(number as i64)),
        }
    }

    pub fn after(&self, key: &Key) -> Key {
        match (self, key) {
            (Steps::Dates(rounding), Key::Long(start)) => Key::Long(rounding.next(*start)),
            (_, Key::Double(step)) => Key::Double(Real::new(step.get() + 1.0)),
            (_, key) => key.clone(),
        }
    }

    /// Adds the buckets no document is in.
    fn fill(&self, buckets: Buckets, limits: Limits) -> Result<Buckets> {
        let first = limits.min.map(|min| self.key(min));
        let last = limits.max.map(|max| self.key(max));
        let own =
            buckets.first().zip(buckets.last()).map(|((first, _), (last, _))| (first.clone(), last.clone()));
        let (first, last) = match (own, first, last) {
            (Some((a, b)), first, last) => {
                (first.map_or(a.clone(), |first| first.min(a)), last.map_or(b.clone(), |last| last.max(b)))
            }
            (None, Some(first), Some(last)) => (first, last),
            (None, ..) => return Ok(buckets),
        };
        check_between(&first, &last)?;
        let mut filled: Buckets = Vec::with_capacity(buckets.len());
        let mut own = buckets.into_iter().peekable();
        let mut next = first;
        while next <= last {
            check_buckets(filled.len() + 1)?;
            // Never past one there is.
            if own.peek().is_some_and(|(key, _)| *key <= next) {
                filled.extend(own.next());
            } else {
                filled.push((next.clone(), Group::default()));
            }
            let after = self.after(&filled[filled.len() - 1].0);
            if after <= next {
                break;
            }
            next = after;
        }
        filled.extend(own);
        Ok(filled)
    }
}

/// Refuses numbers of steps that are too far apart for a bucket at each.
pub(super) fn check_between(first: &Key, last: &Key) -> Result<()> {
    if let (Key::Double(first), Key::Double(last)) = (first, last)
        && first != last
    {
        // Far from zero, one step more may be no step at all.
        let steps = last.get() - first.get();
        let few = steps < MAX_BUCKETS as f64 && first.get() + 1.0 > first.get();
        check_buckets(if few { steps as usize + 1 } else { usize::MAX })?;
    }
    Ok(())
}

struct BoundHistogram {
    values: Values,
    how: Steps,
    extended: Limits,
    hard: Limits,
}

impl Bound for BoundHistogram {
    fn shape(&self) -> Shape {
        Shape { limits: self.extended, ..self.values.shape() }
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment)?;
        let coder = Coder::new(&self.how, &column);
        Ok(Box::new(HistogramCollector {
            tally: Tally::new(coder.width, subs, segment.budget),
            coder,
            column,
            hard: self.hard,
            fetched: Fetched::default(),
        }))
    }
}

/// The bucket of raw values in a segment.
pub(crate) struct Coder {
    how: How,
    /// Codes are less than this.
    pub width: u64,
}

enum How {
    /// Steps from the first, which is `first` away from zero.
    Numbers { interval: f64, offset: f64, first: f64, held: Held },
    /// The same, too far apart to count: the bits of the step.
    FarNumbers { interval: f64, offset: f64, held: Held },
    /// Raw values at the same distance.
    Even { first: u64, length: u64, start: i64, millis: i64 },
    /// The first raw value of each bucket, and when it begins.
    Listed(Vec<(u64, i64)>),
    /// Milliseconds since the first.
    Each { rounding: Rounding, first: i64, held: Held },
}

/// Buckets of a segment up to which their beginnings are listed.
const LISTED: usize = 4096;

impl Coder {
    pub fn new(how: &Steps, column: &Column) -> Self {
        let held = column.held();
        let Some((least, most)) = column.bounds() else {
            // One that no document is in.
            let how = match how {
                &Steps::Numbers { interval, offset } => How::Numbers { interval, offset, first: 0.0, held },
                Steps::Dates(_) => How::Listed(vec![(0, 0)]),
            };
            return Self { how, width: 1 };
        };
        let rounding = match how {
            Steps::Numbers { interval, offset } => {
                let (interval, offset) = (*interval, *offset);
                let step = |raw: u64| ((held.number(raw) - offset) / interval).floor();
                let (first, last) = (step(least), step(most));
                return match last - first < 1e15 && first.abs() < 1e15 {
                    true => Self {
                        how: How::Numbers { interval, offset, first, held },
                        width: (last - first) as u64 + 1,
                    },
                    false => Self { how: How::FarNumbers { interval, offset, held }, width: u64::MAX },
                };
            }
            Steps::Dates(rounding) => rounding,
        };
        let (least, most) = (held.whole(least), held.whole(most));
        let first = rounding.round(least);
        // From one end of time to the other is more than an `i64` holds.
        let apart = first <= least && most.checked_sub(first).is_some();
        if let (true, Some(millis)) = (held.is_date() && apart, rounding.even())
            && let (Some(raw), Some(length)) =
                (held.raw_of_millis(first), millis.checked_mul(held.per_milli()))
        {
            let how = How::Even { first: raw, length: length as u64, start: first, millis };
            return Self { how, width: ((most - first) / millis) as u64 + 1 };
        }
        // The least raw value of a moment or later.
        let raw = |millis: i64| match held {
            held if held.is_date() => held.raw_of_millis(millis),
            Held::Long => Some(millis.to_u64()),
            _ => None,
        };
        let mut starts = Vec::new();
        let mut start = first;
        while starts.len() < LISTED {
            let Some(raw) = raw(start).or(starts.is_empty().then_some(0)) else { break };
            starts.push((raw, start));
            start = rounding.next(start);
            if start > most {
                let width = starts.len() as u64;
                return Self { how: How::Listed(starts), width };
            }
        }
        let width = rounding.round(most).wrapping_sub(first) as u64 + 1;
        Self { how: How::Each { rounding: rounding.clone(), first, held }, width }
    }

    /// The code of a raw value.
    pub fn code(&self, raw: u64) -> u64 {
        let step = |held: Held, interval: f64, offset: f64| ((held.number(raw) - offset) / interval).floor();
        match &self.how {
            How::Numbers { interval, offset, first, held } => {
                (step(*held, *interval, *offset) - first) as u64
            }
            How::FarNumbers { interval, offset, held } => Real::new(step(*held, *interval, *offset)).0,
            How::Even { first, length, .. } => (raw - first) / length,
            How::Listed(starts) => starts.partition_point(|start| start.0 <= raw).saturating_sub(1) as u64,
            How::Each { rounding, first, held } => {
                rounding.round(held.whole(raw)).wrapping_sub(*first) as u64
            }
        }
    }

    /// Where a bucket begins.
    pub fn start(&self, code: u64) -> Key {
        match (&self.how, self.key(code)) {
            (How::Numbers { interval, offset, .. } | How::FarNumbers { interval, offset, .. }, key) => {
                start(*interval, *offset, key)
            }
            (_, key) => key,
        }
    }

    pub fn key(&self, code: u64) -> Key {
        match &self.how {
            How::Numbers { first, .. } => Key::Double(Real::new(first + code as f64)),
            How::FarNumbers { .. } => Key::Double(Real(code)),
            How::Even { start, millis, .. } => Key::Long(start + millis * code as i64),
            How::Listed(starts) => Key::Long(starts[code as usize].1),
            How::Each { first, .. } => Key::Long(first.wrapping_add(code as i64)),
        }
    }
}

struct HistogramCollector {
    tally: Tally,
    coder: Coder,
    column: Column,
    hard: Limits,
    fetched: Fetched,
}

impl Collector for HistogramCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        self.fetched.only_values = !self.tally.needs_places(block);
        self.column.fetch_sorted(block.docs, &mut self.fetched);
        let (tally, fetched) = (&mut self.tally, &self.fetched);
        let codes =
            if fetched.aligned || !self.column.is_multivalued() { Codes::All } else { Codes::Repeated };
        match &self.coder.how {
            How::Numbers { interval, offset, first, held } => {
                let (interval, offset, first) = (*interval, *offset, *first);
                let step = |number: f64| Some((((number - offset) / interval).floor() - first) as u64);
                match held {
                    Held::Long => tally.collect(block, fetched, codes, |raw| step(Held::Long.number(raw))),
                    Held::Double => {
                        tally.collect(block, fetched, codes, |raw| step(Held::Double.number(raw)))
                    }
                    held => tally.collect(block, fetched, codes, |raw| step(held.number(raw))),
                }
            }
            How::FarNumbers { interval, offset, held } => tally.collect(block, fetched, codes, |raw| {
                Some(Real::new(((held.number(raw) - offset) / interval).floor()).0)
            }),
            How::Even { first, length, .. } => {
                let (first, length) = (*first, *length);
                tally.collect(block, fetched, codes, |raw| Some((raw - first) / length))
            }
            How::Listed(starts) => {
                // Documents often come in the order of their dates.
                let last = std::cell::Cell::new(0);
                tally.collect(block, fetched, codes, |raw| {
                    let mut at = last.get();
                    if raw < starts[at].0 || starts.get(at + 1).is_some_and(|next| raw >= next.0) {
                        at = starts.partition_point(|start| start.0 <= raw).saturating_sub(1);
                        last.set(at);
                    }
                    Some(at as u64)
                })
            }
            How::Each { rounding, first, held } => tally.collect(block, fetched, codes, |raw| {
                Some(rounding.round(held.whole(raw)).wrapping_sub(*first) as u64)
            }),
        }
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut wanted = self.tally.counted(owners);
        let hard = self.hard;
        if hard != Limits::default() {
            for buckets in &mut wanted {
                buckets.retain(|bucket| {
                    let begins = self.coder.start(bucket.code);
                    let number = begins.number().unwrap_or(0.0);
                    // Of numbers, the one that begins at the greatest is let in.
                    let inclusive = matches!(begins, Key::Double(_));
                    hard.min.is_none_or(|min| number >= min)
                        && hard.max.is_none_or(|max| number < max || inclusive && number == max)
                });
            }
        }
        self.tally.keyed(wanted, |code| self.coder.key(code))
    }
}
