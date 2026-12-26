//! Distances on the earth, to the last digit what Lucene computes.
//!
//! Lucene takes sines from tables and corrects them with a few terms of
//! their series. The results are a little off, and sorting by distance shows
//! them to clients, so the same tables are used here.

use std::f64::consts::PI;
use std::sync::LazyLock;

use crate::Point;
use crate::math::{self, HALF_PI_HIGH, HALF_PI_LOW};

/// The mean radius of the earth in metres.
pub const EARTH_RADIUS: f64 = 6_371_008.771_4;

/// Steps of a full turn in the table of sines and cosines.
const TURN: usize = 1 << 11;
const STEP_HIGH: f64 = 4.0 * HALF_PI_HIGH / TURN as f64;
const STEP_LOW: f64 = 4.0 * HALF_PI_LOW / TURN as f64;

const ARC_STEPS: usize = 1 << 13;

struct Tables {
    /// Sine and cosine of every step.
    turn: Vec<(f64, f64)>,
    /// The largest number whose arc sine is taken from the table.
    largest: f64,
    /// Arc sines, and the terms of their series.
    arcs: Vec<[f64; 5]>,
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let turn = (0..=TURN).map(|i| {
        let angle = i as f64 * STEP_HIGH + i as f64 * STEP_LOW;
        // The zeros are exact.
        let sin = if i % (TURN / 2) == 0 { 0.0 } else { math::sin(angle) };
        let cos = if i % (TURN / 2) == TURN / 4 { 0.0 } else { math::cos(angle) };
        (sin, cos)
    });
    let largest = math::sin(73f64.to_radians());
    let arcs = (0..=ARC_STEPS).map(|i| {
        let x = i as f64 * (largest / ARC_STEPS as f64);
        let inverse = 1.0 / (1.0 - x * x);
        let a = inverse.sqrt();
        let b = a * inverse;
        let c = b * inverse;
        let d = c * inverse;
        [
            math::asin(x),
            a,
            x * b * (1.0 / 2.0),
            (1.0 + 2.0 * x * x) * c * (1.0 / 6.0),
            (5.0 + 2.0 * x * (2.0 + x * (5.0 - 2.0 * x))) * d * (1.0 / 24.0),
        ]
    });
    Tables { turn: turn.collect(), largest, arcs: arcs.collect() }
});

fn cos(tables: &Tables, angle: f64) -> f64 {
    let angle = angle.abs();
    let step = (angle * (1.0 / (STEP_HIGH + STEP_LOW)) + 0.5) as usize;
    let Some(&(sin, cos)) = tables.turn.get(step) else { return math::cos(angle) };
    let off = (angle - step as f64 * STEP_HIGH) - step as f64 * STEP_LOW;
    cos + off * (-sin + off * (-cos * (1.0 / 2.0) + off * (sin * (1.0 / 6.0) + off * cos * (1.0 / 24.0))))
}

/// For numbers from 0 to 1.
fn asin(tables: &Tables, x: f64) -> f64 {
    if x > tables.largest || x.is_nan() {
        return math::steep_asin(x);
    }
    let width = tables.largest / ARC_STEPS as f64;
    let step = (x * (1.0 / width) + 0.5) as usize;
    let off = x - step as f64 * width;
    let [arc, a, b, c, d] = tables.arcs[step.min(ARC_STEPS)];
    arc + off * (a + off * (b + off * (c + off * d)))
}

/// A point that others are measured from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Origin {
    point: Point,
    cos_lat: f64,
}

impl Origin {
    pub fn new(point: Point) -> Self {
        Self { point, cos_lat: cos(&TABLES, point.lat * (PI / 180.0)) }
    }

    pub fn point(&self) -> Point {
        self.point
    }

    /// Metres along the surface to a point.
    pub fn metres_to(&self, point: Point) -> f64 {
        metres_of_gap(self.gap(point))
    }

    /// A number that is greater the farther away a point is, for which less
    /// has to be worked out than for its distance.
    pub(crate) fn gap(&self, point: Point) -> f64 {
        let tables = &*TABLES;
        let lat = point.lat * (PI / 180.0);
        let lats = 1.0 - cos(tables, self.point.lat * (PI / 180.0) - lat);
        let lons = 1.0 - cos(tables, (self.point.lon - point.lon) * (PI / 180.0));
        let gap = lats + self.cos_lat * cos(tables, lat) * lons;
        // The last bits are noise.
        f64::from_bits(gap.to_bits() & !7)
    }
}

fn metres_of_gap(gap: f64) -> f64 {
    let half = (gap * 0.5).sqrt();
    // Unlike `min`, this keeps what is not a number.
    EARTH_RADIUS * 2.0 * asin(&TABLES, if half > 1.0 { 1.0 } else { half })
}

/// The greatest gap of points that are not more than so many metres away.
/// Less than nothing if there can be none.
pub(crate) fn gap_within(metres: f64) -> f64 {
    if metres < 0.0 {
        return -1.0;
    }
    if metres >= metres_of_gap(f64::MAX) {
        return f64::MAX;
    }
    // The bits of numbers that are not negative have the order of the
    // numbers.
    let (mut within, mut beyond) = (0, f64::MAX.to_bits());
    while beyond - within > 1 {
        let middle = within + (beyond - within) / 2;
        match metres_of_gap(f64::from_bits(middle)) <= metres {
            true => within = middle,
            false => beyond = middle,
        }
    }
    f64::from_bits(within)
}

/// Metres along the surface between two points in degrees.
pub fn haversine(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    Origin::new(Point::new(lat1, lon1)).metres_to(Point::new(lat2, lon2))
}

/// The same as if the surface between them was flat.
pub fn plane_distance(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let radians = |degrees: f64| degrees * (PI / 180.0);
    let x = radians(lon2 - lon1) * math::cos(radians((lat2 + lat1) / 2.0));
    let y = radians(lat2 - lat1);
    (x * x + y * y).sqrt() * EARTH_RADIUS
}

/// The area of the triangle between three points on a sphere whose radius is
/// one.
pub fn corner_area(a: Point, b: Point, c: Point) -> f64 {
    let place = |point: Point| {
        let (lat, lon) = (point.lat.to_radians(), point.lon.to_radians());
        [math::cos(lat) * math::cos(lon), math::cos(lat) * math::sin(lon), math::sin(lat)]
    };
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let [a, b, c] = [a, b, c].map(place);
    // From one corner to the others: next to each other, their own cross
    // product would drown in rounding.
    let [u, v] = [b, c].map(|other| [other[0] - a[0], other[1] - a[1], other[2] - a[2]]);
    let cross = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
    2.0 * dot(a, cross).abs().atan2(1.0 + dot(a, b) + dot(b, c) + dot(c, a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_have_the_area_of_their_triangle() {
        let area = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| {
            let [a, b, c] = [a, b, c].map(|(lat, lon)| Point::new(lat, lon));
            corner_area(a, b, c)
        };
        // An eighth of the sphere.
        let eighth = area((0.0, 0.0), (0.0, 90.0), (90.0, 0.0));
        assert!((eighth - PI / 2.0).abs() < 1e-12, "{eighth}");
        assert_eq!(area((0.0, -10.0), (0.0, 5.0), (0.0, 20.0)), 0.0);
        // So small that the earth is flat, wherever that is.
        let step = 1e-5f64.to_radians();
        for lon in [0.0, 179.999_995, -73.0] {
            let small = area((0.0, lon), (1e-5, lon), (0.0, lon + 1e-5));
            assert!((small / (step * step / 2.0) - 1.0).abs() < 1e-3, "{lon} {small}");
        }
    }

    #[test]
    fn close_to_the_exact_formula() {
        let exact = |lat1: f64, lon1: f64, lat2: f64, lon2: f64| {
            let (a, b) = (lat1.to_radians(), lat2.to_radians());
            let half = |x: f64| (x / 2.0).sin().powi(2);
            let h = half(a - b) + a.cos() * b.cos() * half((lon1 - lon2).to_radians());
            2.0 * EARTH_RADIUS * h.sqrt().asin()
        };
        for (lat1, lon1, lat2, lon2) in [
            (48.8, 2.3, 52.5, 13.4),
            (0.0, 0.0, 0.0, 180.0),
            (-90.0, 0.0, 90.0, 0.0),
            (10.0, -179.0, 11.0, 179.0),
        ] {
            let (found, wanted) = (haversine(lat1, lon1, lat2, lon2), exact(lat1, lon1, lat2, lon2));
            assert!((found - wanted).abs() < 1e-3, "{found} {wanted}");
        }
        assert_eq!(haversine(5.0, 6.0, 5.0, 6.0), 0.0);
        assert!(haversine(f64::NAN, 0.0, 0.0, 0.0).is_nan());
    }

    #[test]
    fn a_distance_has_one_greatest_gap() {
        for metres in [0.0, 1e-3, 0.5, 1_000.0, 123_456.789, 5e6, 2.001e7] {
            let gap = gap_within(metres);
            assert!(metres_of_gap(gap) <= metres, "{metres}");
            assert!(metres_of_gap(f64::from_bits(gap.to_bits() + 1)) > metres, "{metres}");
        }
        assert_eq!((gap_within(-1.0), gap_within(3e7)), (-1.0, f64::MAX));
    }
}
