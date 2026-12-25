//! Distances on the earth, to the last digit what Lucene computes.
//!
//! Lucene takes sines from tables and corrects them with a few terms of
//! their series. The results are a little off, and sorting by distance shows
//! them to clients, so the same tables are used here.

use std::f64::consts::PI;
use std::sync::LazyLock;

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

/// Metres along the surface between two points in degrees.
pub fn haversine(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let tables = &*TABLES;
    let (x1, x2) = (lat1 * (PI / 180.0), lat2 * (PI / 180.0));
    let lats = 1.0 - cos(tables, x1 - x2);
    let lons = 1.0 - cos(tables, (lon1 - lon2) * (PI / 180.0));
    let h = lats + cos(tables, x1) * cos(tables, x2) * lons;
    // The last bits are noise.
    let h = f64::from_bits(h.to_bits() & !7);
    let half = (h * 0.5).sqrt();
    // Unlike `min`, this keeps what is not a number.
    EARTH_RADIUS * 2.0 * asin(tables, if half > 1.0 { 1.0 } else { half })
}

/// The same as if the surface between them was flat.
pub fn plane_distance(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let radians = |degrees: f64| degrees * (PI / 180.0);
    let x = radians(lon2 - lon1) * math::cos(radians((lat2 + lat1) / 2.0));
    let y = radians(lat2 - lat1);
    (x * x + y * y).sqrt() * EARTH_RADIUS
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
