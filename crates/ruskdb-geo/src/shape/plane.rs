//! The earth as a flat map, and maps that are not of the earth.

use super::place::{Frame, Place};
use crate::Point;
use crate::area::{Block, held, steps};

/// What the two numbers of a place are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    /// Longitude and latitude, in the steps that an index can tell apart.
    Earth,
    /// Any numbers, which an index holds as short floating point numbers.
    Flat,
}

impl Plane {
    /// What an index holds of a place given as in a document: degrees on the
    /// earth. Places next to each other upwards have numbers next to each
    /// other, and so on both maps cells are found in the same way.
    pub fn held(self, x: f64, y: f64) -> i64 {
        match self {
            Self::Earth => Point::new(y, x).held(),
            Self::Flat => held(step_of(y as f32), step_of(x as f32)),
        }
    }

    pub fn place(self, at: i64) -> Place {
        match self {
            Self::Earth => Place::new(f64::from(at as i32), f64::from((at >> 32) as i32)),
            Self::Flat => {
                let (y, x) = steps(at);
                Place::new(number_of(x), number_of(y))
            }
        }
    }

    /// The other way round.
    pub fn hold(self, place: Place) -> i64 {
        match self {
            Self::Earth => i64::from(place.y as i32) << 32 | i64::from(place.x as i32 as u32),
            Self::Flat => self.held(place.x, place.y),
        }
    }

    pub(crate) fn frame(self, block: &Block) -> Frame {
        let place = |y, x| self.place(held(y, x));
        Frame { low: place(block.south, block.west), high: place(block.north, block.east) }
    }

    pub(crate) fn block(self, frame: &Frame) -> Block {
        let ((south, west), (north, east)) = (steps(self.hold(frame.low)), steps(self.hold(frame.high)));
        Block { south, north, west, east }
    }
}

/// Counts floating point numbers from the least on. Both zeros are the same.
fn step_of(number: f32) -> u32 {
    let bits = (number + 0.0).to_bits();
    if bits >> 31 == 1 { !bits } else { bits | 1 << 31 }
}

fn number_of(step: u32) -> f64 {
    f64::from(f32::from_bits(if step >> 31 == 1 { step & !(1 << 31) } else { !step }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_their_order() {
        let numbers = [f32::MIN, -5.5, -1e-40, 0.0, 1e-40, 1.0, 2.5, 1e30, f32::MAX];
        let steps = numbers.map(step_of);
        assert!(steps.is_sorted_by(|a, b| a < b));
        assert_eq!(steps.map(number_of), numbers.map(f64::from));
        assert_eq!(step_of(-0.0), step_of(0.0));
        for plane in [Plane::Earth, Plane::Flat] {
            let at = plane.held(-12.5, 41.25);
            assert_eq!(plane.hold(plane.place(at)), at);
        }
        assert_eq!(Plane::Flat.place(Plane::Flat.held(-12.5, 41.25)), Place::new(-12.5, 41.25));
    }
}
