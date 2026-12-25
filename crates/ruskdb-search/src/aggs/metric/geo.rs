//! `geo_bounds` and `geo_centroid`: where points are.

use ruskdb_common::Result;
use ruskdb_geo::Point;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tantivy::columnar::MonotonicallyMappableToU64;

use super::grow;
use crate::aggs::answer::{Answer, Finishing};
use crate::aggs::block::{Block, Collector, Lease, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::Options;
use crate::aggs::partial::{Partial, parts};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Numbers, Segment};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    /// The least box that has all points. With `wraps`, it may go across the
    /// date line if it is narrower so.
    Bounds {
        wraps: bool,
    },
    Centroid,
}

pub(crate) struct Points {
    want: Want,
    source: Source,
}

/// What there is to know of some points. Latitudes and longitudes are the
/// whole numbers that columns hold, so that nothing is lost in adding them.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Places {
    count: u64,
    lat_sum: i128,
    lon_sum: i128,
    south: i32,
    north: i32,
    /// The least and the greatest longitude west of zero, and the same east
    /// of it. The least is more than the greatest if there is none.
    west: (i32, i32),
    east: (i32, i32),
}

impl Default for Places {
    fn default() -> Self {
        let none = (i32::MAX, i32::MIN);
        Self { count: 0, lat_sum: 0, lon_sum: 0, south: none.0, north: none.1, west: none, east: none }
    }
}

fn wider(a: (i32, i32), b: (i32, i32)) -> (i32, i32) {
    (a.0.min(b.0), a.1.max(b.1))
}

impl Places {
    #[inline]
    fn add(&mut self, held: i64) {
        let (lat, lon) = ((held >> 32) as i32, held as i32);
        self.count += 1;
        self.lat_sum += i128::from(lat);
        self.lon_sum += i128::from(lon);
        (self.south, self.north) = (self.south.min(lat), self.north.max(lat));
        let half = if lon < 0 { &mut self.west } else { &mut self.east };
        *half = wider(*half, (lon, lon));
    }

    fn join(&mut self, other: &Self) {
        self.count += other.count;
        self.lat_sum += other.lat_sum;
        self.lon_sum += other.lon_sum;
        (self.south, self.north) = wider((self.south, self.north), (other.south, other.north));
        (self.west, self.east) = (wider(self.west, other.west), wider(self.east, other.east));
    }

    /// The north-western and the south-eastern corner of the box around
    /// them.
    fn corners(&self, wraps: bool) -> Option<(Point, Point)> {
        if self.count == 0 {
            return None;
        }
        let (west, east) = match (self.west, self.east) {
            (west, east) if west.0 > west.1 => east,
            (west, east) if east.0 > east.1 => west,
            (west, east) => {
                let across_zero = i64::from(east.1) - i64::from(west.0);
                let across_the_date_line = (1 << 32) + i64::from(west.1) - i64::from(east.0);
                match wraps && across_the_date_line < across_zero {
                    true => (east.0, west.1),
                    false => (west.0, east.1),
                }
            }
        };
        let point = |lat: i32, lon: i32| Point::of_held(i64::from(lat) << 32 | i64::from(lon as u32));
        Some((point(self.north, west), point(self.south, east)))
    }

    fn centroid(&self) -> Option<Point> {
        let steps = Point::of_held(1 << 32 | 1);
        let mean = |sum: i128, step: f64| sum as f64 * step / self.count as f64;
        (self.count > 0).then(|| Point::new(mean(self.lat_sum, steps.lat), mean(self.lon_sum, steps.lon)))
    }
}

fn shown(point: Point) -> Value {
    json!({ "lat": point.lat, "lon": point.lon })
}

impl Points {
    pub fn bounds(options: &Options<'_>) -> Result<Self> {
        let wraps = options.flag("wrap_longitude")?.unwrap_or(true);
        Self::parse(Want::Bounds { wraps }, options)
    }

    pub fn centroid(options: &Options<'_>) -> Result<Self> {
        Self::parse(Want::Centroid, options)
    }

    fn parse(want: Want, options: &Options<'_>) -> Result<Self> {
        Ok(Self { want, source: Source::of_points(options, "field")? })
    }

    fn kind(&self) -> &'static str {
        match self.want {
            Want::Bounds { .. } => "geo_bounds",
            Want::Centroid => "geo_centroid",
        }
    }
}

impl Aggregation for Points {
    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        Ok(Box::new(BoundPoints { values: self.source.bind(binding, Accepts::Points, self.kind())? }))
    }

    fn merge(&self, parts: Vec<Partial>, _: &Level) -> Result<Partial> {
        let mut all = Places::default();
        parts!(parts, Places).for_each(|part| all.join(&part));
        Ok(Partial::Places(Box::new(all)))
    }

    fn finish(&self, part: Partial, _: &Agg, _: &Finishing<'_>) -> Result<Answer> {
        let places = if let Partial::Places(places) = part { *places } else { Places::default() };
        let mut json = Map::new();
        let mut numbers = Vec::new();
        let mut number = |name: &str, number: f64| numbers.push((name.to_owned(), number));
        match self.want {
            Want::Bounds { wraps } => {
                if let Some((first, last)) = places.corners(wraps) {
                    let corners = json!({ "top_left": shown(first), "bottom_right": shown(last) });
                    json.insert("bounds".into(), corners);
                    number("top", first.lat);
                    number("left", first.lon);
                    number("bottom", last.lat);
                    number("right", last.lon);
                }
            }
            Want::Centroid => {
                if let Some(centroid) = places.centroid() {
                    json.insert("location".into(), shown(centroid));
                    number("lat", centroid.lat);
                    number("lon", centroid.lon);
                }
                json.insert("count".into(), places.count.into());
                number("count", places.count as f64);
            }
        }
        Ok(Answer::metric(self.kind(), json, numbers))
    }

    fn numbers(&self) -> Numbers {
        let names: &[&str] = match self.want {
            Want::Bounds { .. } => &["top", "left", "bottom", "right"],
            Want::Centroid => &["lat", "lon", "count"],
        };
        Numbers::Named(names.iter().map(|name| name.to_string()).collect())
    }
}

struct BoundPoints {
    values: Values,
}

impl Bound for BoundPoints {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn is_heavy(&self) -> bool {
        false
    }

    fn collector(&self, segment: &Segment<'_>, _: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment.reader)?;
        let lease = Lease::new(segment.budget);
        Ok(Box::new(PointsCollector { column, fetched: Fetched::default(), all: Vec::new(), lease }))
    }
}

struct PointsCollector {
    column: Column,
    fetched: Fetched,
    all: Vec<Places>,
    lease: Lease,
}

impl Collector for PointsCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        grow(&mut self.all, block.buckets);
        self.lease.hold(self.all.capacity() * size_of::<Places>())?;
        self.column.fetch(block.docs, &mut self.fetched);
        for (i, &raw) in self.fetched.raws.iter().enumerate() {
            let owner = block.owners.of(self.fetched.at(i));
            self.all[owner as usize].add(i64::from_u64(raw));
        }
        Ok(())
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let part = |owner: &u32| match self.all.get(*owner as usize) {
            Some(places) if places.count > 0 => Partial::Places(Box::new(*places)),
            _ => Partial::Nothing,
        };
        Ok(owners.iter().map(part).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(points: &[(f64, f64)]) -> Places {
        let mut all = Places::default();
        points.iter().for_each(|(lat, lon)| all.add(Point::new(*lat, *lon).held()));
        all
    }

    #[test]
    fn boxes_take_the_shorter_way() {
        let of = |points: &[(f64, f64)], wraps| {
            let (first, last) = places(points).corners(wraps).unwrap();
            [first.lat, first.lon, last.lat, last.lon].map(f64::round)
        };
        let far = [(10.0, 170.0), (-20.0, -160.0)];
        assert_eq!(of(&far, true), [10.0, 170.0, -20.0, -160.0]);
        assert_eq!(of(&far, false), [10.0, -160.0, -20.0, 170.0]);
        let near = [(10.0, 20.0), (-20.0, -60.0)];
        assert_eq!(of(&near, true), [10.0, -60.0, -20.0, 20.0]);
        assert_eq!(of(&[(5.0, -3.0), (6.0, -170.0)], true), [6.0, -170.0, 5.0, -3.0]);
        assert_eq!(of(&[(5.0, 3.0), (6.0, 170.0)], true), [6.0, 3.0, 5.0, 170.0]);
        assert_eq!(places(&[]).corners(true), None);
    }

    /// Whichever way points are split and joined.
    #[test]
    fn parts_add_up() {
        let points: Vec<(f64, f64)> =
            (0..100).map(|i| (f64::from(i) * 1.7 - 85.0, f64::from(i * 37 % 360) - 180.0)).collect();
        let whole = places(&points);
        for at in [0, 1, 50, 100] {
            let mut joined = places(&points[at..]);
            joined.join(&places(&points[..at]));
            assert_eq!(joined.centroid(), whole.centroid());
            assert_eq!(joined.corners(true), whole.corners(true));
        }
    }
}
