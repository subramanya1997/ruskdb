//! What is taken for a shape.

use super::geometry::{Geometry, Position, Rings};

/// How deep shapes may be in each other.
pub(super) const DEPTH: usize = 100;

/// What is taken for a shape, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Reading {
    /// Rings that do not end where they begin are closed.
    pub closes: bool,
    /// Outer rings go around with the clock, unless GeoJSON says otherwise.
    pub turns_left: bool,
}

/// Reads the name of an orientation. An outer ring that is on the right of
/// what is in it goes around with the clock.
pub fn turns_left(name: &str) -> Result<bool, String> {
    match &*name.to_ascii_lowercase() {
        "right" | "counterclockwise" | "ccw" => Ok(false),
        "left" | "clockwise" | "cw" => Ok(true),
        _ => Err(format!("Unknown orientation [{}]", name.chars().take(50).collect::<String>())),
    }
}

impl Reading {
    pub(super) fn line(self, line: Vec<Position>) -> Result<Vec<Position>, String> {
        if line.len() < 2 { Err("at least two points in the line is required".into()) } else { Ok(line) }
    }

    pub(super) fn rings(self, mut rings: Rings) -> Result<Rings, String> {
        const TOO_FEW: &str = "at least 4 polygon points required";
        if rings.is_empty() {
            return Err(TOO_FEW.into());
        }
        for ring in &mut rings {
            let (Some(first), Some(last)) = (ring.first().copied(), ring.last().copied()) else {
                return Err(TOO_FEW.into());
            };
            if first != last && self.closes {
                ring.push(first);
            } else if first != last {
                let end = ring.len() - 1;
                return Err(format!(
                    "first and last points of the linear ring must be the same (it must close itself): \
                     x[0]={:?} x[{end}]={:?} y[0]={:?} y[{end}]={:?}",
                    first.x, last.x, first.y, last.y
                ));
            }
            if ring.len() < 4 {
                return Err(TOO_FEW.into());
            }
        }
        Ok(rings)
    }

    pub(super) fn rectangle(self, west: f64, east: f64, north: f64, south: f64) -> Result<Geometry, String> {
        // Written so that it holds for what is not a number.
        if north >= south {
            Ok(Geometry::Box { west, east, north, south })
        } else {
            Err("max y cannot be less than min y".into())
        }
    }

    pub(super) fn circle(self, centre: Position, radius: f64) -> Result<Geometry, String> {
        if radius >= 0.0 && radius.is_finite() {
            Ok(Geometry::Circle { centre, radius })
        } else {
            Err("the radius must be a distance".into())
        }
    }
}
