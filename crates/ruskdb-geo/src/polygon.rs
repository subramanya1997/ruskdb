//! Whether points are in a polygon, for polygons of many points.

use crate::Point;
use crate::area::Lies;

/// Points a polygon may have.
const MAX_POINTS: usize = 100_000;

/// Edges on one latitude, all of which are looked at for each point there.
const MAX_ACROSS: usize = 1_000;

#[derive(Debug, Clone, Copy)]
struct Edge {
    from: Point,
    to: Point,
}

impl Edge {
    fn south(&self) -> f64 {
        self.from.lat.min(self.to.lat)
    }

    fn north(&self) -> f64 {
        self.from.lat.max(self.to.lat)
    }

    /// Positive on one side of the line through both ends, negative on the
    /// other.
    fn side(&self, point: Point) -> f64 {
        let Self { from, to } = self;
        (to.lon - from.lon) * (point.lat - from.lat) - (to.lat - from.lat) * (point.lon - from.lon)
    }
}

/// The part of a flat map, with longitudes to the right and latitudes
/// upwards, that has an odd number of edges to its right. The edges belong
/// to it.
#[derive(Debug, Clone)]
pub struct Polygon {
    /// By where they begin in the south.
    edges: Vec<Edge>,
    /// How far north the edges of a part of the list go. The middle one of a
    /// part stands for all of it, those of both halves next to it for them.
    reaches: Vec<f64>,
    corners: (Point, Point),
}

impl Polygon {
    /// From its points one after another, the last of which is joined to the
    /// first.
    pub fn new(points: Vec<Point>) -> Result<Self, String> {
        if points.len() > MAX_POINTS {
            return Err(format!("a polygon may have {MAX_POINTS} points, but this one has {}", points.len()));
        }
        let Some(first) = points.first() else { return Err("a polygon has points".into()) };
        let mut corners = (*first, *first);
        for point in &points {
            let (low, high) = corners;
            corners = (
                Point::new(low.lat.min(point.lat), low.lon.min(point.lon)),
                Point::new(high.lat.max(point.lat), high.lon.max(point.lon)),
            );
        }
        let next = points.iter().cycle().skip(1);
        let mut edges: Vec<Edge> =
            points.iter().zip(next).map(|(from, to)| Edge { from: *from, to: *to }).collect();
        edges.sort_by(|a, b| a.south().total_cmp(&b.south()));
        let across = most_across(&edges);
        if across > MAX_ACROSS {
            return Err(format!(
                "a polygon may go to and fro {MAX_ACROSS} times on one latitude, but this one does {across} \
                 times"
            ));
        }
        let mut reaches = vec![f64::NEG_INFINITY; edges.len()];
        reach(&edges, &mut reaches);
        Ok(Self { edges, reaches, corners })
    }

    /// The least and the greatest of its latitudes and longitudes.
    pub(crate) fn corners(&self) -> (Point, Point) {
        self.corners
    }

    /// Shows `see` the edges that have something between two latitudes, until
    /// it has seen enough. Tells whether it has.
    fn any(&self, south: f64, north: f64, mut see: impl FnMut(&Edge) -> bool) -> bool {
        // Halves of halves: there are not more of them than this.
        let mut open = [(0, 0); 2 * usize::BITS as usize];
        open[0] = (0, self.edges.len());
        let mut left = 1;
        while left > 0 {
            left -= 1;
            let (start, end) = open[left];
            let middle = start + (end - start) / 2;
            if start == end || self.reaches[middle] < south {
                continue;
            }
            let edge = &self.edges[middle];
            if edge.south() <= north {
                if edge.north() >= south && see(edge) {
                    return true;
                }
                // Those after it begin no farther south.
                open[left] = (middle + 1, end);
                left += 1;
            }
            open[left] = (start, middle);
            left += 1;
        }
        false
    }

    pub(crate) fn has(&self, point: Point) -> bool {
        let Point { lat, lon } = point;
        let mut is_inside = false;
        let is_on_edge = self.any(lat, lat, |edge| {
            let Edge { from, to } = edge;
            let is_between = lon >= from.lon.min(to.lon) && lon <= from.lon.max(to.lon);
            if is_between && edge.side(point) == 0.0 {
                return true;
            }
            if (from.lat > lat) != (to.lat > lat) {
                let crossing = (to.lon - from.lon) * (lat - from.lat) / (to.lat - from.lat) + from.lon;
                is_inside ^= lon < crossing;
            }
            false
        });
        is_on_edge || is_inside
    }

    /// How a rectangle lies to it, given by two corners.
    pub(crate) fn lies(&self, (low, high): (Point, Point)) -> Lies {
        let others = [Point::new(low.lat, high.lon), Point::new(high.lat, low.lon)];
        let may_cross = |edge: &Edge| {
            let Edge { from, to } = edge;
            if from.lon.max(to.lon) < low.lon || from.lon.min(to.lon) > high.lon {
                return false;
            }
            // Not if all corners are clearly on one side of its line.
            let sides = [low, high, others[0], others[1]].map(|corner| edge.side(corner));
            const CLOSE: f64 = 1e-9;
            !(sides.iter().all(|side| *side > CLOSE) || sides.iter().all(|side| *side < -CLOSE))
        };
        match self.any(low.lat, high.lat, may_cross) {
            true => Lies::Across,
            false if self.has(low) => Lies::Inside,
            false => Lies::Outside,
        }
    }
}

/// Fills in how far north the edges of each half of the list go.
fn reach(edges: &[Edge], reaches: &mut [f64]) -> f64 {
    if edges.is_empty() {
        return f64::NEG_INFINITY;
    }
    let middle = edges.len() / 2;
    let before = reach(&edges[..middle], &mut reaches[..middle]);
    let after = reach(&edges[middle + 1..], &mut reaches[middle + 1..]);
    reaches[middle] = edges[middle].north().max(before).max(after);
    reaches[middle]
}

/// How many edges, ordered by their southern ends, have one latitude in
/// common.
fn most_across(edges: &[Edge]) -> usize {
    let mut ends: Vec<f64> = edges.iter().map(Edge::north).collect();
    ends.sort_by(f64::total_cmp);
    let (mut most, mut ended) = (0, 0);
    for (begun, edge) in edges.iter().enumerate() {
        while ends[ended] < edge.south() {
            ended += 1;
        }
        most = most.max(begun + 1 - ended);
    }
    most
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(ring.has(Point::new(lat, lon)), inside, "{lat} {lon}");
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
            let crossed = star.edges.iter().filter(|Edge { from, to }| {
                (from.lat > at.lat) != (to.lat > at.lat)
                    && at.lon < (to.lon - from.lon) * (at.lat - from.lat) / (to.lat - from.lat) + from.lon
            });
            let has = crossed.count() % 2 == 1;
            assert_eq!(star.has(at), has, "{at:?}");
            inside += usize::from(has);
        }
        assert!(inside > 500);
    }

    #[test]
    fn work_is_limited() {
        let zigzag = |n: usize| (0..n).map(|i| Point::new((i % 2) as f64, i as f64 / 1e4)).collect();
        assert!(Polygon::new(zigzag(900)).is_ok());
        assert!(Polygon::new(zigzag(5000)).unwrap_err().contains("to and fro"));
        assert!(Polygon::new(vec![Point::new(0.0, 0.0); MAX_POINTS + 1]).is_err());
        assert!(Polygon::new(Vec::new()).is_err());
        let round = |i: usize| (i as f64 / 5e4 * std::f64::consts::TAU).sin_cos();
        let circle = (0..50_000).map(|i| Point::new(round(i).0, round(i).1)).collect();
        assert!(Polygon::new(circle).unwrap().has(Point::new(0.5, 0.5)));
    }
}
