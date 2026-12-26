//! `geo_line`: the points of documents as a line, in the order of a number.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::OnceLock;

use ruskdb_common::Result;
use ruskdb_geo::{Point, corner_area};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tantivy::columnar::MonotonicallyMappableToU64;

use super::grow;
use crate::aggs::answer::{Answer, Finishing, object};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::number_json;

const MAX_SIZE: usize = 10_000;
/// A bucket holds at least this many points before it thins them out.
const LEAST_HELD: usize = 1024;
const TIME: &str = "@timestamp";

/// What becomes of a line with too many points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rule {
    size: usize,
    descending: bool,
    /// Leaves out the points that change the shape the least, and not those
    /// at the end.
    simplifies: bool,
}

pub(crate) struct GeoLine {
    point: Source,
    sort: Option<Source>,
    shows_sort: bool,
    size: usize,
    descending: bool,
    /// Whether it is in a series, which is known once it has a place.
    in_series: OnceLock<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Line {
    /// How many points there were.
    seen: u64,
    /// In the order of the line.
    stops: Vec<Stop>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Stop {
    number: f64,
    /// The number as the column has it, which may tell more.
    raw: u64,
    place: i64,
}

impl Stop {
    fn point(&self) -> Point {
        Point::of_held(self.place)
    }
}

impl GeoLine {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let point = options.object("point")?.ok_or_else(|| options.lacks("point"))?;
        let source = Source::of_points(&point, "point")?;
        point.done()?;
        let sort = match options.object("sort")? {
            None => None,
            Some(sort) => {
                let source = Source::parse_field(&sort)?.given()?;
                sort.done()?;
                Some(source)
            }
        };
        let size = options.whole("size")?.unwrap_or(MAX_SIZE as i64);
        let size =
            usize::try_from(size).ok().filter(|size| (1..=MAX_SIZE).contains(size)).ok_or_else(|| {
                refused(format!("[size] of [geo_line] must be from [1] to [{MAX_SIZE}] but was [{size}]"))
            })?;
        let descending = match options.text("sort_order")? {
            None => false,
            Some(order) if order.eq_ignore_ascii_case("asc") => false,
            Some(order) if order.eq_ignore_ascii_case("desc") => true,
            Some(order) => {
                return Err(refused(format!("[sort_order] must be [ASC] or [DESC] but was [{order}]")));
            }
        };
        Ok(Self {
            point: source,
            sort,
            shows_sort: options.flag("include_sort")?.unwrap_or(false),
            size,
            descending,
            in_series: OnceLock::new(),
        })
    }

    fn rule(&self) -> Rule {
        let simplifies = self.in_series.get().copied().unwrap_or(false);
        Rule { size: self.size, descending: self.descending, simplifies }
    }
}

impl Rule {
    /// How many points a bucket may hold until some have to go.
    fn most_held(self) -> usize {
        (self.size * 2).max(LEAST_HELD)
    }

    fn sort(self, stops: &mut [Stop]) {
        stops.sort_unstable_by(|a, b| {
            let order = a.number.total_cmp(&b.number).then(a.raw.cmp(&b.raw)).then(a.place.cmp(&b.place));
            if self.descending { order.reverse() } else { order }
        });
    }

    /// Leaves `size` of a line in order.
    fn shorten(self, stops: &mut Vec<Stop>) {
        if self.simplifies && stops.len() > self.size {
            simplify(stops, self.size);
        }
        stops.truncate(self.size);
    }
}

/// Takes points out of a line until there are no more than `size`: always the
/// one that is the least off the way between its neighbours.
fn simplify(stops: &mut Vec<Stop>, size: usize) {
    let count = stops.len();
    let points: Vec<Point> = stops.iter().map(Stop::point).collect();
    let mut before: Vec<usize> = (0..count).map(|i| i.wrapping_sub(1)).collect();
    let mut after: Vec<usize> = (1..=count).collect();
    // Areas as bits, which are in the same order for numbers that are not
    // negative.
    let area = |i: usize, before: usize, after: usize| {
        corner_area(points[before], points[i], points[after]).max(0.0).to_bits()
    };
    let inner = 1..count.saturating_sub(1);
    let mut areas: Vec<u64> = vec![u64::MAX; count];
    inner.clone().for_each(|i| areas[i] = area(i, i - 1, i + 1));
    let mut least: BinaryHeap<Reverse<(u64, usize)>> = inner.map(|i| Reverse((areas[i], i))).collect();
    let mut gone = vec![false; count];
    let mut left = count;
    while left > size.max(2) {
        let Some(Reverse((of, i))) = least.pop() else { break };
        // Its neighbours have changed since.
        if gone[i] || areas[i] != of {
            continue;
        }
        gone[i] = true;
        left -= 1;
        let (one, other) = (before[i], after[i]);
        (after[one], before[other]) = (other, one);
        for next in [one, other] {
            if next > 0 && next + 1 < count {
                // No less than what has just gone, or a bend would vanish
                // one small step after the other.
                areas[next] = area(next, before[next], after[next]).max(of);
                least.push(Reverse((areas[next], next)));
            }
        }
    }
    let mut at = 0;
    stops.retain(|_| {
        at += 1;
        !gone[at - 1]
    });
}

impl Aggregation for GeoLine {
    fn check(&self, _: &Agg, above: &[&Agg]) -> Result<()> {
        let in_series = above.iter().any(|agg| agg.kind == "time_series");
        let by = self.sort.as_ref().and_then(|sort| sort.field.as_deref());
        match by {
            None if !in_series => {
                return Err(refused("Required one of fields [sort], but none were specified."));
            }
            Some(field) if in_series && field != TIME => {
                return Err(refused(format!(
                    "[geo_line] in [time_series] is in the order of [{TIME}] and cannot be sorted by [{field}]"
                )));
            }
            _ => {}
        }
        let _ = self.in_series.set(in_series);
        Ok(())
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let by_time = Source::of_field(TIME);
        let sort = self.sort.as_ref().unwrap_or(&by_time);
        Ok(Box::new(BoundLine {
            point: self.point.bind(binding, Accepts::Points, "geo_line")?,
            sort: sort.bind(binding, Accepts::Numbers, "geo_line")?,
            rule: self.rule(),
        }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let mut all = Line::default();
        for part in parts!(parts, Line) {
            all.seen += part.seen;
            all.stops.extend(part.stops);
        }
        let rule = self.rule();
        rule.sort(&mut all.stops);
        rule.shorten(&mut all.stops);
        Ok(Partial::Line(Box::new(all)))
    }

    fn finish(&self, part: Partial, _: &Agg, _: &Finishing<'_>) -> Result<Answer> {
        let line = if let Partial::Line(line) = part { *line } else { Line::default() };
        let places: Vec<Value> = line.stops.iter().map(|stop| shown(stop.point())).collect();
        // A line has two ends.
        let geometry = match places.as_slice() {
            [only] => json!({ "type": "Point", "coordinates": only }),
            _ => json!({ "type": "LineString", "coordinates": places }),
        };
        let mut properties = json!({ "complete": line.seen == line.stops.len() as u64 });
        if self.shows_sort {
            properties["sort_values"] = line.stops.iter().map(|stop| number_json(stop.number)).collect();
        }
        let json = object([("type", "Feature".into()), ("geometry", geometry), ("properties", properties)]);
        Ok(Answer::metric("geo_line", json, Vec::new()))
    }
}

/// Longitude and latitude, to a tenth of a metre. A column is a little more
/// exact than that, but not enough to give back the next digit as it was.
fn shown(point: Point) -> Value {
    let rounded = |degrees: f64| (degrees * 1e6).round() / 1e6 + 0.0;
    json!([rounded(point.lon), rounded(point.lat)])
}

struct BoundLine {
    point: Values,
    sort: Values,
    rule: Rule,
}

impl Bound for BoundLine {
    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        Ok(Box::new(LineCollector {
            point: self.point.open(segment)?,
            sort: self.sort.open(segment)?,
            rule: self.rule,
            places: Fetched::default(),
            numbers: Fetched::default(),
            by_doc: Vec::new(),
            all: Vec::new(),
            lease: Lease::new(segment.budget),
        }))
    }
}

/// What there is of one bucket.
#[derive(Clone, Default)]
struct Gathered {
    seen: u64,
    stops: Vec<Stop>,
}

struct LineCollector {
    point: Column,
    sort: Column,
    rule: Rule,
    places: Fetched,
    numbers: Fetched,
    /// The point of each document of a block that has one.
    by_doc: Vec<Option<i64>>,
    all: Vec<Gathered>,
    lease: Lease,
}

/// Calls `with` for each document with a value, which must have no other.
fn only_one(column: &Column, fetched: &Fetched, what: &str, mut with: impl FnMut(usize, u64)) -> Result<()> {
    let mut last = None;
    for (i, &raw) in fetched.raws.iter().enumerate() {
        let at = fetched.at(i);
        if column.is_multivalued() && last.replace(at) == Some(at) {
            return Err(refused(format!(
                "Encountered more than one {what} value for a single document. Use a script to combine multiple \
                 {what} values-per-doc into a single value."
            )));
        }
        with(at, raw);
    }
    Ok(())
}

impl Collector for LineCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.point.is_empty() || self.sort.is_empty() {
            return Ok(());
        }
        let had = self.all.len();
        grow(&mut self.all, block.buckets);
        self.lease.more((self.all.len() - had) * size_of::<Gathered>())?;
        self.point.fetch(block.docs, &mut self.places);
        self.sort.fetch(block.docs, &mut self.numbers);
        let Self { point, sort, rule, places, numbers, by_doc, all, lease } = self;
        by_doc.clear();
        by_doc.resize(block.docs.len(), None);
        only_one(point, places, "geo_point", |at, raw| by_doc[at] = Some(i64::from_u64(raw)))?;
        let held = sort.held();
        let mut more = 0;
        only_one(sort, numbers, "sort", |at, raw| {
            let Some(place) = by_doc[at] else { return };
            let gathered = &mut all[block.owners.of(at) as usize];
            if gathered.stops.len() >= rule.most_held() {
                rule.sort(&mut gathered.stops);
                rule.shorten(&mut gathered.stops);
            }
            let room = gathered.stops.capacity();
            gathered.seen += 1;
            gathered.stops.push(Stop { number: held.number(raw), raw, place });
            more += (gathered.stops.capacity() - room) * size_of::<Stop>();
        })?;
        lease.more(more)
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |owner: &u32| match self.all.get_mut(*owner as usize).map(std::mem::take) {
            Some(Gathered { seen, mut stops }) if seen > 0 => {
                self.rule.sort(&mut stops);
                self.rule.shorten(&mut stops);
                Partial::Line(Box::new(Line { seen, stops }))
            }
            _ => Partial::Nothing,
        };
        Ok(owners.iter().map(part).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Rule = Rule { size: 10, descending: false, simplifies: true };

    fn stop(number: f64, lat: f64, lon: f64) -> Stop {
        Stop { number, raw: number.to_u64(), place: Point::new(lat, lon).held() }
    }

    #[test]
    fn what_goes_first_is_what_nobody_would_miss() {
        // Along the equator, then to the north, and at last a little to the
        // east as well.
        let way =
            |i: i32| (f64::from((i - 7).max(0)), f64::from(i.min(7)) + 0.1 * f64::from((i - 15).max(0)));
        let line: Vec<Stop> = (0..=20).map(|i| stop(f64::from(i), way(i).0, way(i).1)).collect();
        let left = |size: usize| {
            let mut line = line.clone();
            Rule { size, ..ALL }.shorten(&mut line);
            line.iter().map(|stop| stop.number as u32).collect::<Vec<_>>()
        };
        assert_eq!(left(50).len(), 21);
        assert_eq!(left(4), [0, 7, 15, 20]);
        assert_eq!(left(3), [0, 7, 20]);
        assert_eq!(left(2), [0, 20]);
        assert_eq!(left(1), [0]);
    }

    /// However points are split up, the line of those that fit is the same.
    #[test]
    fn parts_make_the_same_line() {
        let stops: Vec<Stop> =
            (0..400).map(|i| stop(f64::from(i * 7 % 50), f64::from(i % 90), f64::from(i % 180))).collect();
        for descending in [false, true] {
            let rule = Rule { size: 25, descending, simplifies: false };
            let shortened = |mut stops: Vec<Stop>| {
                rule.sort(&mut stops);
                rule.shorten(&mut stops);
                stops
            };
            let whole = shortened(stops.clone());
            assert_eq!(whole.len(), 25);
            assert_eq!(whole[0].number, if descending { 49.0 } else { 0.0 });
            for parts in [2, 7, 90] {
                let parts = stops.chunks(parts).rev().flat_map(|part| shortened(part.to_vec()));
                assert_eq!(shortened(parts.collect()), whole);
            }
        }
    }
}
