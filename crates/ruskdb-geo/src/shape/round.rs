//! Circles, in which places are looked for.

use super::place::{Frame, Place};
use super::plane::Plane;
use crate::area::{Block, Circle};
use crate::point::{LAT_STEP, LON_STEP};
use crate::{Lies, Point};

/// A circle, on a flat map or on the earth. There it is no circle on the map.
#[derive(Debug, Clone)]
pub(crate) enum Round {
    Flat { centre: Place, radius: f64 },
    Earth { centre: Point, circle: Box<Circle>, blocks: Vec<Block> },
}

fn point(place: Place) -> Point {
    Point::new(place.y * LAT_STEP, place.x * LON_STEP)
}

impl Round {
    pub fn on_earth(centre: Point, metres: f64) -> Self {
        let blocks = Circle::blocks(centre, metres);
        Self::Earth { centre, circle: Circle::new(centre, metres).into(), blocks }
    }

    pub fn centre(&self) -> Place {
        match self {
            Self::Flat { centre, .. } => *centre,
            Self::Earth { centre, .. } => Plane::Earth.place(centre.held()),
        }
    }

    pub fn frame(&self) -> Frame {
        match self {
            Self::Flat { centre: Place { x, y }, radius } => {
                Frame { low: Place::new(x - radius, y - radius), high: Place::new(x + radius, y + radius) }
            }
            Self::Earth { blocks, .. } => {
                blocks.iter().fold(Frame::NOTHING, |all, block| all.with(&Plane::Earth.frame(block)))
            }
        }
    }

    pub fn has(&self, place: Place) -> bool {
        match self {
            Self::Flat { centre, radius } => {
                let (x, y) = (place.x - centre.x, place.y - centre.y);
                x * x + y * y <= radius * radius
            }
            Self::Earth { circle, .. } => circle.has(point(place)),
        }
    }

    /// Whether it has a place of the line from `a` to `b`.
    pub fn meets(&self, a: Place, b: Place) -> bool {
        if self.has(a) || self.has(b) {
            return true;
        }
        let nearest = |centre: Place, wide: f64| {
            let (x, y) = ((b.x - a.x) * wide, b.y - a.y);
            let along = ((centre.x - a.x) * wide * x + (centre.y - a.y) * y) / (x * x + y * y);
            // Beyond the ends it is one of them.
            let along = if along.is_nan() { 0.0 } else { along.clamp(0.0, 1.0) };
            Place::new(a.x + along * (b.x - a.x), a.y + along * (b.y - a.y))
        };
        match self {
            Self::Flat { centre, .. } => self.has(nearest(*centre, 1.0)),
            Self::Earth { centre, blocks, .. } => {
                let middle = self.centre();
                // A step of longitude is twice one of latitude at the
                // equator, and shorter elsewhere.
                let wide = |lat: f64| 2.0 * lat.to_radians().cos();
                let around = f64::from(u32::MAX) + 1.0;
                let turns = [0.0, around, -around];
                turns[..if blocks.len() > 1 { 3 } else { 1 }].iter().any(|turn| {
                    let middle = Place::new(middle.x + turn, middle.y);
                    let first = nearest(middle, wide(centre.lat));
                    // Closer to it once it is known how wide steps are there.
                    let half_way = (centre.lat + first.y * LAT_STEP) / 2.0;
                    self.has(first) || self.has(nearest(middle, wide(half_way)))
                })
            }
        }
    }

    pub fn lies_to(&self, frame: &Frame) -> Lies {
        let (centre, radius) = match self {
            Self::Flat { centre, radius } => (centre, radius),
            Self::Earth { circle, .. } => return circle.lies_to(&Plane::Earth.block(frame)),
        };
        let Frame { low, high } = frame;
        let near = |low: f64, high: f64, at: f64| at.clamp(low, high) - at;
        let far = |low: f64, high: f64, at: f64| (at - low).abs().max((high - at).abs());
        let (x, y) = (near(low.x, high.x, centre.x), near(low.y, high.y, centre.y));
        let (far_x, far_y) = (far(low.x, high.x, centre.x), far(low.y, high.y, centre.y));
        if x * x + y * y > radius * radius {
            Lies::Outside
        } else if far_x * far_x + far_y * far_y <= radius * radius {
            Lies::Inside
        } else {
            Lies::Across
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circles_meet_edges() {
        let flat = Round::Flat { centre: Place::new(5.0, 5.0), radius: 2.0 };
        let meets = |a: (f64, f64), b: (f64, f64)| flat.meets(Place::new(a.0, a.1), Place::new(b.0, b.1));
        assert!(meets((5.0, 5.0), (5.1, 5.0)) && meets((0.0, 5.0), (10.0, 5.0)));
        assert!(meets((0.0, 7.0), (10.0, 7.0)) && !meets((0.0, 7.1), (10.0, 7.1)));
        // It would, were the edge longer.
        assert!(!meets((0.0, 5.0), (2.9, 5.0)) && !meets((2.0, 2.0), (2.0, 2.0)));

        let earth = |lat: f64, lon: f64, km: f64| Round::on_earth(Point::new(lat, lon), km * 1000.0);
        let place = |lat: f64, lon: f64| Plane::Earth.place(Point::new(lat, lon).held());
        // At 60 degrees a degree of longitude is about 56 km long.
        let north = earth(60.0, 10.0, 100.0);
        assert!(north.meets(place(50.0, 11.5), place(70.0, 11.5)));
        assert!(!north.meets(place(50.0, 12.0), place(70.0, 12.0)));
        let date_line = earth(0.0, 179.9, 50.0);
        assert!(date_line.meets(place(-5.0, -179.8), place(5.0, -179.8)));
        assert!(!date_line.meets(place(-5.0, -179.0), place(5.0, -179.0)));
    }

    #[test]
    fn frames_lie_to_circles() {
        let round = Round::Flat { centre: Place::new(5.0, 5.0), radius: 5.0 };
        let lies = |low: f64, high: f64| {
            round.lies_to(&Frame { low: Place::new(low, low), high: Place::new(high, high) })
        };
        assert_eq!((lies(4.0, 6.0), lies(0.0, 1.0)), (Lies::Inside, Lies::Outside));
        assert_eq!((lies(-9.0, 19.0), lies(1.0, 5.0)), (Lies::Across, Lies::Across));
    }
}
