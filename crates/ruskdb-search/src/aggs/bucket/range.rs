//! `range`, `date_range`, `ip_range` and `geo_distance`: a bucket for each
//! range of values.

use std::net::Ipv6Addr;
use std::sync::Arc;

use ruskdb_common::{Kind, Problem, Result};
use ruskdb_geo::Origin;
use ruskdb_split::{ip_text, parse_ip, to_half};
use serde_json::{Map, Value};
use tantivy::columnar::MonotonicallyMappableToU64;

use crate::aggs::answer::{Answer, Bucket, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Owners, Subs, check_buckets};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, not_yet, refused, token, unparsable};
use crate::aggs::partial::{Group, Partial, join_groups};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values, parse_number};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Format, Held, Key, java_double};
use crate::geo::{asked_point, distance, is_plane, unit};

/// Ranges one aggregation can have.
const MAX_RANGES: usize = 1024;

/// What there is to say about a range.
const OPTIONS: [&str; 4] = ["from", "key", "mask", "to"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Of {
    Numbers,
    Dates,
    Addresses,
    Distances(Distances),
}

/// How far points are from one.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Distances {
    origin: Origin,
    is_plane: bool,
    /// The metres in one of the unit of the ranges.
    unit: f64,
}

pub(crate) struct Ranges {
    of: Of,
    source: Source,
    asked: Vec<Asked>,
    keyed: bool,
}

/// A range as written.
#[derive(Debug, Clone, Default)]
struct Asked {
    key: Option<String>,
    from: Option<Value>,
    to: Option<Value>,
    /// Of addresses: the first, and the first after it.
    network: Option<(u128, Option<u128>)>,
}

/// An end of a range.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub(crate) enum End {
    Number(f64),
    Address(u128),
}

/// From one end up to, but not including, the other.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Range {
    key: Option<String>,
    from: Option<End>,
    to: Option<End>,
}

impl Of {
    fn kind(self) -> &'static str {
        match self {
            Of::Numbers => "range",
            Of::Dates => "date_range",
            Of::Addresses => "ip_range",
            Of::Distances(_) => "geo_distance",
        }
    }
}

/// The addresses of `10.0.0.0/8`.
fn network(mask: &str) -> Result<(u128, Option<u128>)> {
    let bad = || refused(format!("Expected [ip/prefix] but was [{mask}]"));
    let (address, length) = mask.split_once('/').ok_or_else(bad)?;
    let ip = parse_ip(address).ok_or_else(|| refused(format!("'{address}' is not an IP string literal.")))?;
    let most = if address.contains(':') { 128 } else { 32 };
    let length: u32 = length.parse().map_err(|_| bad())?;
    if length > most {
        return Err(refused(format!(
            "Illegal prefix length [{length}] in [{mask}]. Must be 0-32 for IPv4 ranges, 0-128 for IPv6 ranges"
        )));
    }
    // The shorter addresses are held as part of the longer ones.
    let length = length + 128 - most;
    let host = u128::MAX.checked_shr(length).unwrap_or(0);
    let first = u128::from(ip) & !host;
    Ok((first, (first | host).checked_add(1)))
}

impl Ranges {
    pub fn numbers(name: &str, options: &Options<'_>) -> Result<Self> {
        Self::parse(Of::Numbers, name, options)
    }

    pub fn dates(name: &str, options: &Options<'_>) -> Result<Self> {
        Self::parse(Of::Dates, name, options)
    }

    pub fn addresses(name: &str, options: &Options<'_>) -> Result<Self> {
        Self::parse(Of::Addresses, name, options)
    }

    pub fn distances(name: &str, options: &Options<'_>) -> Result<Self> {
        let Some(origin) = options.get("origin") else {
            return Err(refused(format!("Aggregation [{name}] must define an [origin].")));
        };
        let origin = asked_point(origin).map_err(|e| options.failed("origin", e.into()))?;
        let metres = options.text("unit")?.map(unit).transpose();
        let plane = options.text("distance_type")?.map(is_plane).transpose();
        let distances = Distances {
            origin: Origin::new(origin),
            is_plane: plane.map_err(|e| options.failed("distance_type", e))?.unwrap_or(false),
            unit: metres.map_err(|e| options.failed("unit", e))?.unwrap_or(1.0),
        };
        Self::parse(Of::Distances(distances), name, options)
    }

    fn parse(of: Of, name: &str, options: &Options<'_>) -> Result<Self> {
        let ranges = options.array_or_one("ranges", Value::is_object)?.unwrap_or_default();
        if ranges.is_empty() {
            return Err(refused(format!("No [ranges] specified for the [{name}] aggregation")));
        }
        if ranges.len() > MAX_RANGES {
            return Err(refused(format!("[{name}] can have up to [{MAX_RANGES}] ranges")));
        }
        let unknown = |key: &&String| !OPTIONS.contains(&key.as_str());
        let one = |value: &Value| -> Result<Asked> {
            // Whatever the kind, the errors are those of a `range`.
            let range = Options::of("range", value)?;
            if of == Of::Addresses
                && let Some(unknown) = value.as_object().and_then(|range| range.keys().find(unknown))
            {
                return Err(unparsable(format!("Unexpected ip range parameter: [{unknown}]")));
            }
            let end = |key: &'static str| -> Result<Option<Value>> {
                match range.get_nullable(key) {
                    Some(value @ (Value::Array(_) | Value::Object(_) | Value::Bool(_))) => {
                        let reason =
                            format!("[{}] {key} doesn't support values of type: {}", of.kind(), token(value));
                        Err(Problem::bad("x_content_parse_exception", reason).into())
                    }
                    value => Ok(value.cloned()),
                }
            };
            let mut asked = Asked {
                key: range.text("key")?.map(str::to_owned),
                from: end("from")?,
                to: end("to")?,
                network: None,
            };
            if of == Of::Addresses {
                if let Some(mask) = range.text("mask")? {
                    asked.network = Some(network(mask)?);
                    asked.key.get_or_insert_with(|| mask.to_string());
                }
                for end in [&asked.from, &asked.to].into_iter().flatten() {
                    address(end)?;
                }
            }
            range.done()?;
            Ok(asked)
        };
        let one = |value| if let Of::Distances(_) = of { Asked::of_distances(value) } else { one(value) };
        let asked = ranges.iter().map(|value| one(value).map_err(|e| options.failed("ranges", e)));
        Ok(Self {
            of,
            asked: asked.collect::<Result<_>>()?,
            keyed: options.flag("keyed")?.unwrap_or(false),
            source: match of {
                Of::Distances(_) if options.get("script").is_some() => {
                    return Err(not_yet("[script] in [geo_distance]"));
                }
                Of::Distances(_) => Source::of_points(options, "field, script")?,
                Of::Addresses => Source::parse_field(options)?.given()?,
                _ => Source::parse(options)?,
            },
        })
    }

    /// The ranges as numbers, in the order of the answer.
    fn resolve(&self, values: &Values, now: i128) -> Result<Vec<Range>> {
        let number = |value: &Value| -> Result<End> {
            // Read like text, as in `epoch_second` it means something else.
            let text = match value {
                Value::Number(number) if self.of == Of::Dates => {
                    number.as_f64().map(|number| Value::String((number as i64).to_string()))
                }
                _ => None,
            };
            let value = text.as_ref().unwrap_or(value);
            let number = match (&values.format, value) {
                (Format::Date(date), Value::String(text)) => {
                    let nanos = date.format.date_math(text, now, date.zone.as_ref(), false);
                    let nanos = nanos.map_err(|e| Problem::bad("parse_exception", e.to_string()))?;
                    nanos.div_euclid(1_000_000) as f64
                }
                (format, value) => parse_number(value, format)?,
            };
            Ok(End::Number(number))
        };
        let end = |value: &Option<Value>| match (value, self.of) {
            (None, _) => Ok(None),
            (Some(value), Of::Addresses) => address(value).map(Some),
            (Some(value), _) => number(value).map(Some),
        };
        let one = |asked: &Asked| -> Result<Range> {
            let key = asked.key.clone();
            Ok(match asked.network {
                Some((first, after)) => Range {
                    key,
                    from: (first > 0).then_some(End::Address(first)),
                    to: after.map(End::Address),
                },
                None => Range { key, from: end(&asked.from)?, to: end(&asked.to)? },
            })
        };
        let mut ranges = self.asked.iter().map(one).collect::<Result<Vec<_>>>()?;
        if let Of::Distances(_) = self.of {
            ranges.iter_mut().for_each(Range::begin_at_zero);
        }
        let open = |end: &Option<End>, least: bool| match (end, least) {
            (Some(end), _) => (1, Some(*end)),
            (None, true) => (0, None),
            (None, false) => (2, None),
        };
        ranges.sort_by(|a, b| {
            let from = open(&a.from, true).partial_cmp(&open(&b.from, true));
            let to = open(&a.to, false).partial_cmp(&open(&b.to, false));
            let equal = std::cmp::Ordering::Equal;
            from.unwrap_or(equal).then(to.unwrap_or(equal))
        });
        Ok(ranges)
    }
}

impl Distances {
    #[inline]
    fn raw(&self, point: u64) -> u64 {
        (distance(&self.origin, i64::from_u64(point), self.is_plane) / self.unit).to_u64()
    }
}

impl Asked {
    /// These are read by other rules than the ranges of other values.
    fn of_distances(value: &Value) -> Result<Self> {
        let mut asked = Self::default();
        for (name, value) in Options::of("range", value)?.all() {
            match (name.as_str(), value) {
                ("from" | "to", Value::Null) => {}
                ("from", Value::Number(_) | Value::String(_)) => asked.from = Some(value.clone()),
                ("to", Value::Number(_) | Value::String(_)) => asked.to = Some(value.clone()),
                ("key", Value::String(key)) => asked.key = Some(key.clone()),
                (_, Value::Number(_) | Value::String(_)) => {
                    return Err(unparsable(format!("Failed to parse object: unknown field [{name}] found")));
                }
                (_, value) => {
                    return Err(unparsable(format!(
                        "Failed to parse object: unexpected token [{}] found",
                        token(value)
                    )));
                }
            }
        }
        Ok(asked)
    }
}

fn address(value: &Value) -> Result<End> {
    let text = ruskdb_common::java_text(value);
    let ip = parse_ip(&text).ok_or_else(|| refused(format!("'{text}' is not an IP string literal.")))?;
    Ok(End::Address(ip.into()))
}

impl End {
    fn text(self, format: &Format) -> String {
        match self {
            End::Number(number) => format.number(number).unwrap_or_else(|| java_double(number)),
            End::Address(ip) => ip_text(Ipv6Addr::from(ip)).to_string(),
        }
    }

    fn put(self, name: &str, format: &Format, json: &mut Map<String, Value>) {
        match self {
            End::Number(number) => crate::aggs::metric::put(json, name, number, format),
            End::Address(_) => drop(json.insert(name.to_string(), self.text(format).into())),
        }
    }
}

impl Range {
    /// Without another beginning it begins at zero, which keys do not show.
    fn begin_at_zero(&mut self) {
        const ZERO: End = End::Number(0.0);
        let from = *self.from.get_or_insert(ZERO);
        let text = |end: Option<End>| end.map_or_else(|| "*".to_string(), |end| end.text(&Format::Plain));
        let to = text(self.to);
        self.key.get_or_insert_with(|| format!("{}-{to}", text(Some(from).filter(|from| *from != ZERO))));
    }

    fn bucket(&self, format: &Format, count: u64, subs: crate::aggs::answer::Answers) -> Bucket {
        let text = |end: &Option<End>| end.map_or_else(|| "*".to_string(), |end| end.text(format));
        let key = self.key.clone().unwrap_or_else(|| format!("{}-{}", text(&self.from), text(&self.to)));
        let mut bucket = Bucket::new(Key::Text(key.as_str().into()), count, subs);
        if let Some(from) = self.from {
            from.put("from", format, &mut bucket.json);
        }
        if let Some(to) = self.to {
            to.put("to", format, &mut bucket.json);
        }
        bucket.name = Some(key);
        bucket
    }

    /// The least and greatest raw value in it, if the column can have any.
    fn raw(&self, column: &Column, kind: Option<Kind>) -> Option<(u64, u64)> {
        // The first raw value that is not less than an end. `None` if there
        // is none.
        let first = |end: End| -> Option<u64> {
            let end = if let End::Number(number) = end { End::Number(as_held(number, kind)) } else { end };
            match (end, column.held()) {
                (End::Address(ip), _) => Some(column.code_of_address(ip).0),
                (End::Number(number), Held::Double) => {
                    // There are two zeros, and this is the lesser one.
                    Some(if number == 0.0 { (-0.0f64).to_u64() } else { number.to_u64() })
                }
                (End::Number(number), Held::Unsigned | Held::Boolean) => {
                    (number <= u64::MAX as f64).then(|| number.ceil().max(0.0) as u64)
                }
                (End::Number(number), held) if held.is_date() => {
                    let count = number.ceil() * held.per_milli() as f64;
                    (count <= i64::MAX as f64).then(|| match count >= i64::MIN as f64 {
                        true => held.raw_of_millis(number.ceil() as i64).unwrap_or(u64::MAX),
                        false => 0,
                    })
                }
                (End::Number(number), _) => {
                    (number <= i64::MAX as f64).then(|| (number.ceil() as i64).to_u64())
                }
            }
        };
        let from = match self.from {
            None => 0,
            Some(from) => first(from)?,
        };
        let last = match self.to.map(first) {
            // A range without an end is one up to infinity.
            None if column.held() == Held::Double => f64::INFINITY.to_u64() - 1,
            None | Some(None) => u64::MAX,
            Some(Some(end)) => end.checked_sub(1)?,
        };
        (from <= last).then_some((from, last))
    }
}

impl Aggregation for Ranges {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let accepts = match self.of {
            Of::Numbers => Accepts::Numbers,
            Of::Dates => Accepts::Dates,
            Of::Addresses => Accepts::Addresses,
            Of::Distances(_) => Accepts::Points,
        };
        let values = self.source.bind(binding, accepts, self.of.kind())?;
        let ranges = Arc::new(self.resolve(&values, binding.occasion.now)?);
        let distances = if let Of::Distances(distances) = self.of { Some(distances) } else { None };
        Ok(Box::new(BoundRanges { values, ranges, distances }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        join_groups(parts, subs)
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let mut groups = if let Partial::Groups(groups) = part { groups } else { Vec::new() };
        let shape = finishing.shape(agg);
        let ranges = shape.ranges.clone().unwrap_or_default();
        groups.resize_with(ranges.len(), Group::default);
        finishing.add_buckets(ranges.len())?;
        let mut list = Vec::with_capacity(ranges.len());
        for (range, group) in ranges.iter().zip(groups) {
            let subs = agg.subs.finish(group.subs, finishing)?;
            let mut bucket = range.bucket(&shape.format, group.count, subs);
            if !self.keyed {
                bucket.json.insert("key".into(), bucket.name.clone().into());
            }
            list.push(bucket);
        }
        Ok(Answer::buckets(self.of.kind(), list, self.keyed))
    }

    fn has_buckets(&self) -> bool {
        true
    }
}

/// The number a field would hold for this one.
fn as_held(number: f64, kind: Option<Kind>) -> f64 {
    match kind {
        Some(Kind::Float) => f64::from(number as f32),
        Some(Kind::HalfFloat) => to_half(number as f32),
        _ => number,
    }
}

struct BoundRanges {
    values: Values,
    ranges: Arc<Vec<Range>>,
    /// If the ranges are of these, and the values are points.
    distances: Option<Distances>,
}

impl Bound for BoundRanges {
    fn shape(&self) -> Shape {
        Shape { ranges: Some(self.ranges.clone()), ..self.values.shape() }
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let mut column = self.values.open(segment)?;
        if let Some(distances) = self.distances {
            column = column.mapped(Held::Double, (0, u64::MAX), move |point| distances.raw(point));
        }
        let mut found = Vec::new();
        for (place, range) in self.ranges.iter().enumerate() {
            let interval = |(from, last)| Interval { from, last, place: place as u32 };
            found.extend(range.raw(&column, self.values.kind).map(interval));
        }
        found.sort_unstable_by_key(|interval| (interval.from, interval.last));
        let furthest = found
            .iter()
            .scan(0, |furthest, interval| {
                *furthest = interval.last.max(*furthest);
                Some(*furthest)
            })
            .collect();
        Ok(Box::new(RangeCollector {
            intervals: found,
            furthest,
            width: self.ranges.len() as u32,
            column,
            subs,
            counts: Vec::new(),
            fetched: Fetched::default(),
            at: Vec::new(),
            buckets: Vec::new(),
            lease: Lease::new(segment.budget),
        }))
    }
}

/// Raw values, both ends included.
#[derive(Debug, Clone, Copy)]
struct Interval {
    from: u64,
    last: u64,
    place: u32,
}

struct RangeCollector {
    /// In ascending order.
    intervals: Vec<Interval>,
    /// The greatest value of these and those before.
    furthest: Vec<u64>,
    /// Buckets for each of the parent's.
    width: u32,
    column: Column,
    subs: Subs,
    counts: Vec<u64>,
    fetched: Fetched,
    at: Vec<u32>,
    buckets: Vec<u32>,
    lease: Lease,
}

/// Ranges up to which each is compared with all values of a block.
const FEW: usize = 16;

impl Collector for RangeCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        let count = (block.buckets as usize).saturating_mul(self.width as usize);
        if self.counts.len() < count {
            // Every one of them is part of the answer, or could be.
            check_buckets(count / crate::aggs::block::BLOCK)?;
            self.counts.resize(count, 0);
            self.lease.hold(8 * self.counts.capacity())?;
        }
        if self.column.is_empty() || self.intervals.is_empty() {
            return Ok(());
        }
        self.column.fetch_sorted(block.docs, &mut self.fetched);
        let fetched = &self.fetched;
        let single = fetched.aligned || !self.column.is_multivalued();
        if let (Owners::All(owner), None, true, true, true) =
            (block.owners, block.weights, self.subs.is_empty(), single, self.intervals.len() <= FEW)
        {
            for interval in &self.intervals {
                let span = interval.last - interval.from;
                let inside = |raw: &u64| u32::from(raw.wrapping_sub(interval.from) <= span);
                let count: u32 = fetched.raws.iter().map(inside).sum();
                self.counts[(owner * self.width + interval.place) as usize] += u64::from(count);
            }
            return Ok(());
        }
        self.at.clear();
        self.buckets.clear();
        for (i, &raw) in fetched.raws.iter().enumerate() {
            let at = fetched.at(i);
            let first = block.owners.of(at) * self.width;
            // From the last that may have it, down to where none reaches it.
            let mut next = self.intervals.partition_point(|interval| interval.from <= raw);
            let own = self.at.len() - self.at.iter().rev().take_while(|&&other| other == at as u32).count();
            while next > 0 && self.furthest[next - 1] >= raw {
                next -= 1;
                let interval = self.intervals[next];
                if interval.last < raw {
                    continue;
                }
                let bucket = first + interval.place;
                // Another value of the document may be in the same.
                if single || !self.buckets[own..].contains(&bucket) {
                    self.at.push(at as u32);
                    self.buckets.push(bucket);
                }
            }
        }
        for (at, bucket) in self.at.iter().zip(&self.buckets) {
            self.counts[*bucket as usize] += block.weight(*at as usize);
        }
        self.subs.pass(block, Some(&self.at), &self.buckets, count as u32)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let width = self.width;
        let numbers: Vec<u32> = owners.iter().flat_map(|owner| owner * width..(owner + 1) * width).collect();
        let mut subs = self.subs.finish(&numbers)?.into_iter();
        let mut groups = numbers.iter().map(|number| Group {
            count: self.counts.get(*number as usize).copied().unwrap_or(0),
            subs: subs.next().unwrap_or_default(),
        });
        Ok(owners.iter().map(|_| Partial::Groups(groups.by_ref().take(width as usize).collect())).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_are_ranges() {
        let of = |text: &str| u128::from(parse_ip(text).unwrap());
        assert_eq!(network("10.1.2.3/8").unwrap(), (of("10.0.0.0"), Some(of("11.0.0.0"))));
        assert_eq!(network("::/0").unwrap(), (0, None));
        assert_eq!(network("ff00::/8").unwrap(), (of("ff00::"), None));
        assert_eq!(network("10.0.0.1/32").unwrap(), (of("10.0.0.1"), Some(of("10.0.0.2"))));
        for bad in ["10.0.0.0", "10.0.0.0/33", "::/129", "foo/8", "10.0.0.0/x"] {
            assert!(network(bad).is_err(), "{bad}");
        }
    }
}
