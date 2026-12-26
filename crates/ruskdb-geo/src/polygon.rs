//! Whether points are in a polygon, for polygons of many points.

use crate::Point;
use crate::area::Lies;
use crate::shape::{Frame, Path, Place, Stopped, Toll};

/// Points a polygon may have.
const MAX_POINTS: usize = 100_000;

/// The part of a flat map, with longitudes to the right and latitudes
/// upwards, that has an odd number of edges to its right. The edges belong
/// to it.
#[derive(Debug, Clone)]
pub struct Polygon(Path);

fn place(point: Point) -> Place {
    Place::new(point.lon, point.lat)
}

impl Polygon {
    /// From its points one after another, the last of which is joined to the
    /// first.
    pub fn new(points: Vec<Point>) -> Result<Self, String> {
        if points.len() > MAX_POINTS {
            return Err(format!("a polygon may have {MAX_POINTS} points, but this one has {}", points.len()));
        }
        if points.is_empty() {
            return Err("a polygon has points".into());
        }
        let all = points.iter().chain(points.first());
        Ok(Self(Path::new(all.map(|point| place(*point)).collect())))
    }

    /// The least and the greatest of its latitudes and longitudes.
    pub(crate) fn corners(&self) -> (Point, Point) {
        let Frame { low, high } = self.0.frame();
        (Point::new(low.y, low.x), Point::new(high.y, high.x))
    }

    pub(crate) fn has<T: Toll>(&self, point: Point, toll: &mut T) -> Result<bool, Stopped> {
        Ok(self.0.lies(place(point), toll)? != Lies::Outside)
    }

    /// How a rectangle lies to it, given by two corners.
    pub(crate) fn lies<T: Toll>(&self, (low, high): (Point, Point), toll: &mut T) -> Result<Lies, Stopped> {
        let frame = Frame { low: place(low), high: place(high) };
        if self.0.is_in(&frame, toll)? { Ok(Lies::Across) } else { self.0.lies(frame.low, toll) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::{Budget, Free};

    fn polygon(points: &[(f64, f64)]) -> Polygon {
        Polygon::new(points.iter().map(|(lat, lon)| Point::new(*lat, *lon)).collect()).unwrap()
    }

    #[test]
    fn edges_belong_to_a_polygon_and_holes_do_not() {
        // A square with a smaller one cut out of it, along a line to it.
        let ring = polygon(&[
            (0.0, 0.0),
            (0.0, 9.0),
            (9.0, 9.0),
            (9.0, 0.0),
            (0.0, 0.0),
            (3.0, 3.0),
            (6.0, 3.0),
            (6.0, 6.0),
            (3.0, 6.0),
            (3.0, 3.0),
        ]);
        for (lat, lon, inside) in [
            (0.0, 0.0, true),
            (9.0, 4.0, true),
            (4.0, 9.0, true),
            (1.0, 1.0, true),
            (2.0, 5.0, true),
            (4.0, 4.0, false),
            (3.0, 4.0, true),
            (4.0, 7.0, true),
            (4.0, 9.1, false),
            (-0.1, 4.0, false),
        ] {
            assert_eq!(ring.has(Point::new(lat, lon), &mut Free).unwrap(), inside, "{lat} {lon}");
        }
    }

    /// All edges looked at one after another say the same.
    #[test]
    fn the_right_edges_are_looked_at() {
        let points: Vec<(f64, f64)> = (0..997)
            .map(|i| {
                let (turn, wave) = (f64::from(i) / 997.0 * std::f64::consts::TAU, f64::from(i * 7919 % 101));
                let far = 10.0 + wave / 10.0;
                (far * turn.sin(), 2.0 * far * turn.cos())
            })
            .collect();
        let star = polygon(&points);
        let mut inside = 0;
        for i in 0..4000 {
            let at = Point::new(f64::from(i * 31 % 419) / 10.0 - 21.0, f64::from(i * 17 % 809) / 10.0 - 40.0);
            let crossed = star.0.places().windows(2).filter(|edge| {
                let (from, to) = (edge[0], edge[1]);
                (from.y > at.lat) != (to.y > at.lat)
                    && at.lon < (to.x - from.x) * (at.lat - from.y) / (to.y - from.y) + from.x
            });
            let has = crossed.count() % 2 == 1;
            assert_eq!(star.has(at, &mut Free), Ok(has), "{at:?}");
            inside += usize::from(has);
        }
        assert!(inside > 500);
    }

    /// However often it goes to and fro, few edges are looked at.
    #[test]
    fn work_is_limited() {
        let zigzag = |n: usize| (0..n).map(|i| Point::new((i % 2) as f64, i as f64 / 1e4)).collect();
        let comb = Polygon::new(zigzag(MAX_POINTS)).unwrap();
        assert_eq!(comb.has(Point::new(0.3, 4.000_01), &mut Budget(200)), Ok(true));
        assert_eq!(comb.has(Point::new(0.3, 4.000_04), &mut Budget(200)), Ok(false));
        assert_eq!(comb.has(Point::new(0.3, 4.000_01), &mut Budget(5)), Err(Stopped));
        assert!(Polygon::new(vec![Point::new(0.0, 0.0); MAX_POINTS + 1]).is_err());
        assert!(Polygon::new(Vec::new()).is_err());
    }
}
