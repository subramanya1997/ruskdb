//! Shapes brought to where they belong on the earth.
//!
//! Longitudes may go on beyond the date line. What lies across it is cut in
//! two there, so that all else can take the earth for a flat map.

use super::geometry::{Geometry, Kind, Position, Rings};
use super::path::Path;
use super::place::{Meeting, Place, side};
use super::plane::Plane;
use super::tree::{Budget, Stopped, Toll, Tree};
use crate::point::wrapped;
use crate::{Lies, Point};

/// How often lines may go around the earth.
const MOST_TURNS: f64 = 10.0;

/// How many places a shape may have.
const MOST_PLACES: usize = 1 << 20;

/// How many places cutting may add to a shape for each that it has. If all of
/// its edges cross the date line, there are two.
const MOST_ADDED: usize = 4;

/// How many it may add to any shape: enough for some edges that go all the
/// way around the earth as often as they may.
const ALWAYS_ADDED: usize = 128;

/// Counts the places of a shape while it is cut, and the work.
struct Cutter<'a, T> {
    toll: &'a mut T,
    given: usize,
    added: usize,
}

impl<'a, T: Toll> Cutter<'a, T> {
    fn new(toll: &'a mut T) -> Self {
        Self { toll, given: 0, added: 0 }
    }

    fn count_given(&mut self, places: usize) -> Result<(), String> {
        self.given += places;
        self.pay(places)?;
        match self.given > MOST_PLACES {
            true => Err(format!("a shape must not have more than {MOST_PLACES} places")),
            false => Ok(()),
        }
    }

    /// A short text would become a large shape otherwise.
    fn count_added(&mut self, places: usize) -> Result<(), String> {
        self.added += places;
        self.pay(places)?;
        match self.added > ALWAYS_ADDED + MOST_ADDED * self.given {
            true => Err("a shape must not cross the date line that often".into()),
            false => Ok(()),
        }
    }

    fn pay(&mut self, steps: usize) -> Result<(), String> {
        self.toll.pay(steps as u32).map_err(too_much)
    }
}

/// Why a document cannot have a polygon or a box that is no more than a line.
const NO_AREA: &str = "at least three non-collinear points required";

fn too_much(_: Stopped) -> String {
    "a polygon has too many edges close to each other".into()
}

fn invalid(what: &str, value: f64, most: f64) -> String {
    format!("invalid {what} {value:?}; must be between -{most:?} and {most:?}")
}

fn path(line: &[Position]) -> Path {
    Path::new(line.iter().map(|at| Place::new(at.x, at.y)).collect())
}

impl Geometry {
    /// The same shape with all of its places on the map, or why it has none.
    /// On the earth, outer rings that go around the other way than they
    /// should and are wider than half of it lie across the date line: they go
    /// around with the clock, or against it if that is how the others go.
    pub fn settled(self, plane: Plane, turns_left: bool, toll: &mut impl Toll) -> Result<Self, String> {
        self.settled_by(plane, turns_left, &mut Cutter::new(toll))
    }

    fn settled_by<T: Toll>(
        self,
        plane: Plane,
        turns_left: bool,
        cutter: &mut Cutter<'_, T>,
    ) -> Result<Self, String> {
        cutter.count_given(self.own_places())?;
        if plane == Plane::Flat {
            return match self {
                Self::Collection(shapes) => {
                    let shapes = shapes.into_iter().map(|shape| shape.settled_by(plane, turns_left, cutter));
                    Ok(Self::Collection(shapes.collect::<Result<_, _>>()?))
                }
                shape => shape.check_numbers().map(|()| shape),
            };
        }
        Ok(match self {
            Self::Nothing(kind) => Self::Nothing(kind),
            Self::Point(at) => Self::Point(on_earth(at)?),
            Self::MultiPoint(places) => {
                Self::MultiPoint(places.into_iter().map(on_earth).collect::<Result<_, _>>()?)
            }
            Self::Line(line) => {
                let mut lines = cut_line(line, cutter)?;
                if lines.len() == 1 { Self::Line(lines.remove(0)) } else { Self::MultiLine(lines) }
            }
            Self::MultiLine(lines) => {
                let lines = lines.into_iter().map(|line| cut_line(line, cutter));
                Self::MultiLine(lines.collect::<Result<Vec<_>, _>>()?.concat())
            }
            Self::Polygon(rings) => {
                let mut regions = cut_region(rings, turns_left, cutter)?;
                if regions.len() == 1 {
                    Self::Polygon(regions.remove(0))
                } else {
                    Self::MultiPolygon(regions)
                }
            }
            Self::MultiPolygon(regions) => {
                let regions = regions.into_iter().map(|rings| cut_region(rings, turns_left, cutter));
                Self::MultiPolygon(regions.collect::<Result<Vec<_>, _>>()?.concat())
            }
            Self::Collection(shapes) => {
                let shapes = shapes.into_iter().map(|shape| shape.settled_by(plane, turns_left, cutter));
                Self::Collection(shapes.collect::<Result<_, _>>()?)
            }
            Self::Box { west, east, north, south } => {
                for (what, value, most) in [
                    ("latitude", south, 90.0),
                    ("latitude", north, 90.0),
                    ("longitude", west, 180.0),
                    ("longitude", east, 180.0),
                ] {
                    if !(-most..=most).contains(&value) {
                        return Err(invalid(what, value, most));
                    }
                }
                self
            }
            Self::Circle { centre, radius } => Self::Circle { centre: on_earth(centre)?, radius },
        })
    }

    /// How many it has besides those of the shapes in it.
    fn own_places(&self) -> usize {
        let of_lines = |lines: &[Vec<Position>]| lines.iter().map(Vec::len).sum();
        match self {
            Self::Nothing(_) | Self::Collection(_) => 0,
            Self::Point(_) | Self::Circle { .. } | Self::Box { .. } => 1,
            Self::MultiPoint(places) | Self::Line(places) => places.len(),
            Self::MultiLine(lines) | Self::Polygon(lines) => of_lines(lines),
            Self::MultiPolygon(regions) => regions.iter().map(|rings| of_lines(rings)).sum(),
        }
    }

    /// Whether an index can hold all of its numbers.
    fn check_numbers(&self) -> Result<(), String> {
        const MOST: f64 = f32::MAX as f64;
        let number = |value: &f64| match (-MOST..=MOST).contains(value) {
            true => Ok(()),
            false => {
                Err(format!("invalid value {value:?}; must be between -{0} and {0}", "3.4028234663852886E38"))
            }
        };
        let place = |at: &Position| number(&at.x).and_then(|()| number(&at.y));
        let line = |line: &Vec<Position>| line.iter().try_for_each(place);
        match self {
            Self::Nothing(_) => Ok(()),
            Self::Point(at) => place(at),
            Self::MultiPoint(places) | Self::Line(places) => line(places),
            Self::MultiLine(lines) | Self::Polygon(lines) => lines.iter().try_for_each(line),
            Self::MultiPolygon(regions) => regions.iter().flatten().try_for_each(line),
            // Each of them is looked at by itself.
            Self::Collection(_) => Ok(()),
            Self::Box { west, east, north, south } => {
                [west, east, north, south].into_iter().try_for_each(number)
            }
            Self::Circle { centre, radius } => place(centre).and_then(|()| number(radius)),
        }
    }

    /// Why a query cannot ask for it on a flat map, if it has a box whose
    /// sides are the wrong way round. In a document that is the same box.
    pub fn check_boxes(&self) -> Result<(), String> {
        match self {
            Self::Box { west, east, .. } if west > east => {
                Err(format!("minX must be lower than maxX, got {west:?} > {east:?}"))
            }
            Self::Collection(shapes) => shapes.iter().try_for_each(Self::check_boxes),
            _ => Ok(()),
        }
    }

    /// Why a document cannot have it, if it has polygons whose edges cross
    /// each other, or none that are around anything. Nothing is left of the
    /// budget if it was too small to find out.
    pub fn check(&self, plane: Plane, budget: &mut Budget) -> Result<(), String> {
        match self {
            Self::Nothing(Kind::Line) => Err("at least 2 line points required".into()),
            Self::Nothing(Kind::Polygon) => Err("at least 4 polygon points required".into()),
            Self::Polygon(rings) => check_region(rings, plane, budget),
            Self::MultiPolygon(regions) => {
                regions.iter().try_for_each(|rings| check_region(rings, plane, budget))
            }
            Self::Collection(shapes) => shapes.iter().try_for_each(|shape| shape.check(plane, budget)),
            Self::Box { west, east, north, south } if plane == Plane::Flat => {
                let [low, high] =
                    [(west, south), (east, north)].map(|(x, y)| plane.place(plane.held(*x, *y)));
                if low.x == high.x || low.y == high.y { Err(NO_AREA.into()) } else { Ok(()) }
            }
            _ => Ok(()),
        }
    }
}

fn check_region(rings: &Rings, plane: Plane, budget: &mut Budget) -> Result<(), String> {
    let path = |ring: &Vec<Position>| match plane {
        Plane::Earth => path(ring),
        // What counts there is what the index holds, which is coarser.
        Plane::Flat => Path::new(ring.iter().map(|at| plane.place(plane.held(at.x, at.y))).collect()),
    };
    let paths: Vec<Path> = rings.iter().map(path).collect();
    let Some((outer, holes)) = paths.split_first() else { return Ok(()) };
    let is_flat = |path: &Path| {
        let places = path.places();
        let first = places.first().copied().unwrap_or_default();
        let other = places.iter().copied().find(|place| *place != first);
        other.is_none_or(|other| places.iter().all(|place| side(first, other, *place) == 0.0))
            || path.twice_area() == 0.0
    };
    let crossed = |((a, b), (c, d)): ((Place, Place), (Place, Place))| {
        // Where the first one is cut by the second.
        let (from, to) = (side(c, d, a), side(c, d, b));
        let along = from / (from - to);
        let at = Place::new(a.x + along * (b.x - a.x), a.y + along * (b.y - a.y));
        format!("Polygon self-intersection at lat={:?} lon={:?}", at.y, at.x)
    };
    for ring in &paths {
        if let Some(edges) = ring.crossing(budget).map_err(too_much)? {
            return Err(crossed(edges));
        }
    }
    if is_flat(outer) {
        return Err(NO_AREA.into());
    }
    let crossing = |one: &Path, other: &Path, budget: &mut Budget| {
        let mut edges = None;
        one.any_meeting(other, Meeting::Cross, budget, |edge, other, _| {
            edges = Some((edge, other));
            Ok(true)
        })?;
        Ok(edges)
    };
    for hole in holes {
        if let Some(edges) = crossing(outer, hole, budget).map_err(too_much)? {
            return Err(crossed(edges));
        }
        for place in hole.places() {
            match outer.lies(*place, budget).map_err(too_much)? {
                // The next one tells.
                Lies::Across => continue,
                Lies::Inside => break,
                Lies::Outside => {
                    return Err(format!(
                        "a hole lies outside of its polygon, at {:?} {:?}",
                        place.x, place.y
                    ));
                }
            }
        }
    }
    let tree = Tree::new(holes.len(), 1, |at| holes[at].frame());
    let mut edges = None;
    let pairs = tree.any_pair(&tree, true, budget, |one, other, budget| {
        edges = crossing(&holes[one], &holes[other], budget)?;
        Ok(edges.is_some())
    });
    pairs.map_err(too_much)?;
    edges.map_or(Ok(()), |edges| Err(crossed(edges)))
}

/// A place whose latitude and longitude go around the earth.
fn on_earth(at: Position) -> Result<Position, String> {
    let point = wrapped(Point::new(at.y, at.x)).ok_or_else(|| not_on_earth(at))?;
    Ok(Position { x: point.lon, y: point.lat, z: at.z })
}

fn not_on_earth(at: Position) -> String {
    if at.y.is_finite() { invalid("longitude", at.x, 180.0) } else { invalid("latitude", at.y, 90.0) }
}

/// The places of a line. Only those beyond a pole are brought back: how a
/// line goes on tells whether it crosses the date line. A line goes down on
/// the other side of the pole, but a ring stays on its own side, as what is in
/// it would be somewhere else otherwise.
fn beside_poles(line: Vec<Position>, is_ring: bool) -> Result<Vec<Position>, String> {
    let places = line.into_iter().map(|at| match at.x.is_finite() && (-90.0..=90.0).contains(&at.y) {
        true => Ok(at),
        false if is_ring => Ok(Position { y: on_earth(at)?.y, ..at }),
        false => on_earth(at),
    });
    let mut places = places.collect::<Result<Vec<_>, _>>()?;
    let (west, east) = ends(&places);
    if east - west > MOST_TURNS * 360.0 {
        return Err(format!("a shape may go around the earth {MOST_TURNS} times"));
    }
    // Close to zero there is less to round.
    shift(&mut places, -360.0 * turn(west));
    Ok(places)
}

fn ends(line: &[Position]) -> (f64, f64) {
    line.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(west, east), at| (west.min(at.x), east.max(at.x)))
}

fn shift(line: &mut [Position], by: f64) {
    if by != 0.0 {
        line.iter_mut().for_each(|at| at.x += by);
    }
}

/// How many turns a longitude is away from those between -180 and 180.
fn turn(x: f64) -> f64 {
    if (-180.0..=180.0).contains(&x) { 0.0 } else { ((x + 180.0) / 360.0).floor() }
}

/// Where the way from one place to another is at a longitude.
fn between(from: Position, to: Position, x: f64) -> Position {
    let along = (x - from.x) / (to.x - from.x);
    let at = |from: f64, to: f64| if along >= 1.0 { to } else { from + along * (to - from) };
    Position { x, y: at(from.y, to.y), z: at(from.z, to.z) }
}

fn cut_line<T: Toll>(line: Vec<Position>, cutter: &mut Cutter<'_, T>) -> Result<Vec<Vec<Position>>, String> {
    let line = beside_poles(line, false)?;
    let mut pieces = Vec::new();
    let Some(first) = line.first() else { return Ok(pieces) };
    let mut turns = turn(first.x);
    let mut piece = vec![*first];
    let mut end = |piece: &mut Vec<Position>, turns: f64, next: Option<Position>| {
        let mut done = std::mem::replace(piece, next.into_iter().collect());
        // What only comes to the date line has no piece there.
        if done.len() > 1 {
            shift(&mut done, -360.0 * turns);
            pieces.push(done);
        }
    };
    for step in line.windows(2) {
        let (from, to) = (step[0], step[1]);
        loop {
            let (west, east) = (360.0 * turns - 180.0, 360.0 * turns + 180.0);
            let (x, by) = match to.x {
                x if x > east => (east, 1.0),
                x if x < west => (west, -1.0),
                _ => break,
            };
            let cut = between(from, to, x);
            if piece.last() != Some(&cut) {
                piece.push(cut);
            }
            cutter.count_added(2)?;
            end(&mut piece, turns, Some(cut));
            turns += by;
        }
        piece.push(to);
    }
    end(&mut piece, turns, None);
    Ok(pieces)
}

fn cut_region<T: Toll>(
    rings: Rings,
    turns_left: bool,
    cutter: &mut Cutter<'_, T>,
) -> Result<Vec<Rings>, String> {
    let mut rings = rings.into_iter().map(|ring| beside_poles(ring, true)).collect::<Result<Rings, _>>()?;
    let Some((outer, holes)) = rings.split_first_mut() else { return Ok(Vec::new()) };
    let (west, east) = ends(outer);
    let area = path(outer).twice_area();
    let is_backwards = if turns_left { area > 0.0 } else { area < 0.0 };
    if is_backwards && east - west > 180.0 && east - west != 360.0 && west >= -180.0 && east <= 180.0 {
        outer.iter_mut().filter(|at| at.x < 0.0).for_each(|at| at.x += 360.0);
    }
    let (west, east) = ends(outer);
    // Holes are where the ring around them is.
    for at in holes.iter_mut().flatten() {
        if at.x < west && at.x + 360.0 <= east {
            at.x += 360.0;
        } else if at.x > east && at.x - 360.0 >= west {
            at.x -= 360.0;
        }
    }
    let (mut done, mut rest) = (Vec::new(), vec![rings]);
    let mut turns = turn(west);
    while !rest.is_empty() {
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for region in rest {
            cut_at(region, 360.0 * turns + 180.0, [&mut left, &mut right], cutter)?;
        }
        for region in &mut left {
            region.iter_mut().for_each(|ring| shift(ring, -360.0 * turns));
        }
        done.append(&mut left);
        (rest, turns) = (right, turns + 1.0);
    }
    Ok(done)
}

/// A part of a ring on one side of a cut, from where it comes from the other
/// side to where it goes back.
struct Chain {
    places: Vec<Position>,
    /// The numbers of both ends, in the order in which the edges come to the
    /// cut.
    ends: [usize; 2],
}

/// Cuts a region along a meridian.
fn cut_at<T: Toll>(
    region: Rings,
    x: f64,
    [left, right]: [&mut Vec<Rings>; 2],
    cutter: &mut Cutter<'_, T>,
) -> Result<(), String> {
    // Places on the meridian count as being to its left.
    let is_right = |at: &Position| at.x > x;
    let Some(outer) = region.first() else { return Ok(()) };
    if !outer.iter().any(is_right) {
        left.push(region);
        return Ok(());
    }
    if outer.iter().all(|at| at.x >= x) {
        right.push(region);
        return Ok(());
    }
    cutter.pay(region.iter().map(Vec::len).sum())?;
    let mut chains: [Vec<Chain>; 2] = [Vec::new(), Vec::new()];
    // Holes that are on one side only.
    let mut holes: [Rings; 2] = [Vec::new(), Vec::new()];
    let mut cuts: Vec<Position> = Vec::new();
    for ring in region {
        let Some(start) = ring.windows(2).position(|edge| is_right(&edge[0]) != is_right(&edge[1])) else {
            holes[usize::from(ring.iter().any(is_right))].push(ring);
            continue;
        };
        // Once around from there, until the same edge comes again.
        let around = ring.len() - 1;
        let first = cuts.len();
        cuts.push(between(ring[start], ring[start + 1], x));
        let (mut begin, mut places) = (first, vec![cuts[first]]);
        for step in 1..=around {
            let (from, to) = (ring[(start + step) % around], ring[(start + step + 1) % around]);
            add(&mut places, from);
            if is_right(&from) == is_right(&to) {
                continue;
            }
            let end = if step == around { first } else { cuts.len() };
            if step < around {
                cuts.push(between(from, to, x));
            }
            add(&mut places, cuts[end]);
            let places = std::mem::replace(&mut places, vec![cuts[end]]);
            chains[usize::from(is_right(&from))].push(Chain { places, ends: [begin, end] });
            begin = end;
        }
    }
    cutter.count_added(2 * cuts.len())?;
    // Along the meridian, every other stretch from one cut to the next is in
    // the region.
    let mut order: Vec<usize> = (0..cuts.len()).collect();
    order.sort_by(|a, b| cuts[*a].y.total_cmp(&cuts[*b].y));
    let mut partner = vec![0; cuts.len()];
    for pair in order.chunks_exact(2) {
        (partner[pair[0]], partner[pair[1]]) = (pair[1], pair[0]);
    }
    for ((side, chains), holes) in [left, right].into_iter().zip(chains).zip(holes) {
        let mut outers = joined(chains, &order, &partner);
        // Nothing is around what only touches the cut.
        outers.retain(|ring| ring.iter().any(|at| at.x != x));
        let mut regions: Vec<Rings> = outers.into_iter().map(|ring| vec![ring]).collect();
        let paths: Vec<Path> = match (regions.len(), holes.is_empty()) {
            (0 | 1, _) | (_, true) => Vec::new(),
            _ => regions.iter().map(|region| path(&region[0])).collect(),
        };
        let tree = Tree::new(paths.len(), 1, |at| paths[at].frame());
        for hole in holes {
            // One that is in none is found to be wrong later.
            let mut own = 0;
            let frame = path(&hole).frame();
            let mut is_in = |at: usize, toll: &mut T| {
                for place in &hole {
                    match paths[at].lies(Place::new(place.x, place.y), toll)? {
                        // The next one tells.
                        Lies::Across => continue,
                        lies => {
                            own = at;
                            return Ok(lies == Lies::Inside);
                        }
                    }
                }
                Ok(false)
            };
            let is_found = tree.any(cutter.toll, |of_region, _| of_region.meets(&frame), &mut is_in);
            let own = if is_found.map_err(too_much)? { own } else { 0 };
            regions.get_mut(own).ok_or("a hole lies outside of its polygon")?.push(hole);
        }
        side.append(&mut regions);
    }
    Ok(())
}

fn add(places: &mut Vec<Position>, at: Position) {
    if places.last() != Some(&at) {
        places.push(at);
    }
}

/// Joins chains along the cut to rings. Each goes around as the ring did that
/// it is from.
fn joined(chains: Vec<Chain>, order: &[usize], partner: &[usize]) -> Vec<Vec<Position>> {
    let mut of_cut = vec![usize::MAX; order.len()];
    for (at, chain) in chains.iter().enumerate() {
        for end in chain.ends {
            of_cut[end] = at;
        }
    }
    let mut chains: Vec<Option<Chain>> = chains.into_iter().map(Some).collect();
    let mut rings = Vec::new();
    for lowest in order {
        let Some(Some(chain)) = chains.get(of_cut[*lowest]) else { continue };
        let mut cut = chain.ends[0];
        let mut ring: Vec<Position> = Vec::new();
        while let Some(chain) = chains.get_mut(of_cut[cut]).and_then(Option::take) {
            let ([begin, end], mut places) = (chain.ends, chain.places);
            if cut != begin {
                places.reverse();
            }
            places.into_iter().for_each(|place| add(&mut ring, place));
            cut = partner[if cut == begin { end } else { begin }];
        }
        if ring.first() != ring.last() {
            ring.splice(0..0, ring.last().copied());
        }
        rings.push(ring);
    }
    rings
}

#[cfg(test)]
mod tests {
    use super::super::tree::Free;
    use super::*;
    use crate::Reading;

    fn read(text: &str) -> Geometry {
        Reading::default().value(&text.into()).unwrap()
    }

    fn settled(text: &str) -> Result<String, String> {
        read(text).settled(Plane::Earth, false, &mut Free).map(|shape| shape.to_text())
    }

    #[test]
    fn places_go_around_the_earth() {
        for (text, on_earth) in [
            ("POINT (190 10)", "POINT (-170.0 10.0)"),
            ("POINT (180 90)", "POINT (180.0 90.0)"),
            ("POINT (10 100)", "POINT (-170.0 80.0)"),
            ("BBOX (170, -170, 1, 0)", "BBOX (170.0, -170.0, 1.0, 0.0)"),
        ] {
            assert_eq!(settled(text).unwrap(), on_earth);
        }
        assert_eq!(
            settled("BBOX (170, 190, 1, 0)").unwrap_err(),
            "invalid longitude 190.0; must be between -180.0 and 180.0"
        );
        let around = settled("LINESTRING (0 0, 4000 0)").unwrap_err();
        assert_eq!(around, "a shape may go around the earth 10 times");
    }

    #[test]
    fn what_goes_on_beyond_the_date_line_is_cut() {
        for (text, cut) in [
            (
                "LINESTRING (170 0, 190 10)",
                "MULTILINESTRING ((170.0 0.0, 180.0 5.0),(-180.0 5.0, -170.0 10.0))",
            ),
            ("LINESTRING (170 0, 180 5, 170 10)", "LINESTRING (170.0 0.0, 180.0 5.0, 170.0 10.0)"),
            // This one goes the long way.
            ("LINESTRING (170 0, -170 0)", "LINESTRING (170.0 0.0, -170.0 0.0)"),
            (
                "POLYGON ((170 0, 190 0, 190 10, 170 10, 170 0))",
                "MULTIPOLYGON (((180.0 0.0, 180.0 10.0, 170.0 10.0, 170.0 0.0, 180.0 0.0)),\
                 ((-180.0 10.0, -180.0 0.0, -170.0 0.0, -170.0 10.0, -180.0 10.0)))",
            ),
            // Against the clock it is wide, and with it, it is not.
            (
                "POLYGON ((-170 0, 170 0, 170 10, -170 10, -170 0))",
                "POLYGON ((-170.0 0.0, 170.0 0.0, 170.0 10.0, -170.0 10.0, -170.0 0.0))",
            ),
            (
                "POLYGON ((170 0, -170 0, -170 10, 170 10, 170 0))",
                "MULTIPOLYGON (((180.0 0.0, 180.0 10.0, 170.0 10.0, 170.0 0.0, 180.0 0.0)),\
                 ((-180.0 10.0, -180.0 0.0, -170.0 0.0, -170.0 10.0, -180.0 10.0)))",
            ),
        ] {
            assert_eq!(settled(text).unwrap(), cut, "{text}");
        }
        // The hole is on one side only, and stays there.
        let holed =
            settled("POLYGON ((160 0, 200 0, 200 20, 160 20, 160 0), (185 5, 185 15, 190 15, 190 5, 185 5))");
        let Geometry::MultiPolygon(halves) = read(&holed.unwrap()) else { panic!("not cut") };
        assert_eq!(halves.iter().map(Vec::len).collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn rings_stay_on_their_side_of_a_pole() {
        for (text, held) in [
            (
                "POLYGON ((0 60, 20 60, 20 90.00000000000001, 0 90.00000000000001, 0 60))",
                "POLYGON ((0.0 60.0, 20.0 60.0, 20.0 89.99999999999999, 0.0 89.99999999999999, 0.0 60.0))",
            ),
            (
                "POLYGON ((0 -80, 0 -95, 20 -95, 20 -80, 0 -80))",
                "POLYGON ((0.0 -80.0, 0.0 -85.0, 20.0 -85.0, 20.0 -80.0, 0.0 -80.0))",
            ),
            (
                "POLYGON ((0 60, 20 60, 20 95, 0 95, 0 60), (5 65, 5 70, 10 70, 5 65))",
                "POLYGON ((0.0 60.0, 20.0 60.0, 20.0 85.0, 0.0 85.0, 0.0 60.0), \
                 (5.0 65.0, 5.0 70.0, 10.0 70.0, 5.0 65.0))",
            ),
            (
                "POLYGON ((170 60, 190 60, 190 91, 170 91, 170 60))",
                "MULTIPOLYGON (((180.0 60.0, 180.0 89.0, 170.0 89.0, 170.0 60.0, 180.0 60.0)),\
                 ((-180.0 89.0, -180.0 60.0, -170.0 60.0, -170.0 89.0, -180.0 89.0)))",
            ),
            ("LINESTRING (0 80, 20 95)", "LINESTRING (0.0 80.0, -160.0 85.0)"),
        ] {
            assert_eq!(settled(text).unwrap(), held, "{text}");
        }
    }

    /// No place gets lost or is added where a ring is cut, however it goes.
    #[test]
    fn cut_rings_have_what_was_in_them() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut dice = |most: f64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64 * most
        };
        let mut both = 0;
        for _ in 0..500 {
            // A star seldom crosses itself.
            let count = 3 + dice(12.0) as usize;
            let mut turns: Vec<f64> = (0..count).map(|_| dice(std::f64::consts::TAU)).collect();
            turns.sort_by(f64::total_cmp);
            let mut ring: Vec<Position> = turns
                .iter()
                .map(|turn| {
                    let far = 1.0 + dice(9.0);
                    Position { x: 178.0 + far * turn.cos(), y: far * turn.sin(), z: f64::NAN }
                })
                .collect();
            ring.push(ring[0]);
            let whole = path(&ring);
            if whole.crossing(&mut Free).unwrap().is_some() {
                continue;
            }
            let (turns_left, mut free) = (whole.twice_area() < 0.0, Free);
            let halves = cut_region(vec![ring], turns_left, &mut Cutter::new(&mut free)).unwrap();
            let halves: Vec<Path> = halves.iter().map(|region| path(&region[0])).collect();
            both += usize::from(halves.len() > 1);
            let area: f64 = halves.iter().map(|half| half.twice_area().abs()).sum();
            assert!((area - whole.twice_area().abs()).abs() < 1e-6, "{area} {}", whole.twice_area());
            for _ in 0..20 {
                let (x, y) = (168.0 + dice(20.0), dice(20.0) - 10.0);
                let turned = if x > 180.0 { x - 360.0 } else { x };
                let is_in = |path: &Path, x| path.lies(Place::new(x, y), &mut Free) == Ok(Lies::Inside);
                assert_eq!(halves.iter().any(|half| is_in(half, turned)), is_in(&whole, x), "{x} {y}");
            }
        }
        assert!(both > 200, "{both}");
    }

    /// A comb whose teeth lie across the date line, each with a hole there.
    fn comb(teeth: usize) -> Geometry {
        let height = 40.0 / teeth as f64;
        let mut outer = vec![(170.0, 0.0)];
        let mut holes = Vec::new();
        for n in 0..teeth {
            let y = 2.0 * n as f64 * height;
            outer.extend([(175.0, y), (190.0, y), (190.0, y + height), (175.0, y + height)]);
            let (low, high) = (y + height / 4.0, y + height / 2.0);
            holes.push(vec![(182.0, low), (188.0, low), (188.0, high), (182.0, high), (182.0, low)]);
        }
        outer.extend([(170.0, 80.0), (170.0, 0.0)]);
        let ring = |ring: Vec<(f64, f64)>| ring.into_iter().map(|(x, y)| Position { x, y, z: 0.0 }).collect();
        Geometry::Polygon(std::iter::once(outer).chain(holes).map(ring).collect())
    }

    #[test]
    fn work_is_counted_and_there_is_little() {
        const TEETH: usize = 3000;
        let mut budget = Budget(1 << 40);
        let shape = comb(TEETH).settled(Plane::Earth, false, &mut budget).unwrap();
        let used = (1 << 40) - budget.0;
        assert!((10..100).contains(&(used / TEETH as u64)), "{used}");
        let Geometry::MultiPolygon(regions) = shape else { panic!("it has not been cut") };
        // The comb without the ends of its teeth, and those.
        assert_eq!(regions.iter().filter(|rings| rings.len() == 2).count(), TEETH);
        assert_eq!(regions.len(), TEETH + 1);
        let too_much = comb(TEETH).settled(Plane::Earth, false, &mut Budget(1000)).unwrap_err();
        assert_eq!(too_much, "a polygon has too many edges close to each other");

        // Ten times around the earth and back, again and again.
        let around = |turns: usize| {
            let places = (0..=2 * turns).map(|n| Position { x: 3590.0 * (n % 2) as f64, y: 0.0, z: 0.0 });
            Geometry::Line(places.collect()).settled(Plane::Earth, false, &mut Free)
        };
        assert!(around(4).is_ok());
        assert_eq!(around(100).unwrap_err(), "a shape must not cross the date line that often");
        let many = Geometry::MultiPoint(vec![Position { x: 0.0, y: 0.0, z: 0.0 }; MOST_PLACES + 1]);
        let too_many = many.settled(Plane::Flat, false, &mut Free).unwrap_err();
        assert_eq!(too_many, "a shape must not have more than 1048576 places");
    }

    #[test]
    fn documents_have_no_edges_that_cross() {
        let check = |text: &str| read(text).check(Plane::Earth, &mut Budget(1_000_000));
        for fine in [
            "POLYGON ((0 0, 9 0, 9 9, 0 9, 0 0), (1 1, 1 3, 3 3, 3 1, 1 1))",
            // Holes may touch the ring around them, and each other.
            "POLYGON ((0 0, 9 0, 9 9, 0 9, 0 0), (0 0, 3 3, 3 1, 0 0), (3 3, 5 5, 5 3, 3 3))",
            "POLYGON ((0 0, 4 0, 4 4, 2 0, 0 4, 0 0))",
            "MULTIPOLYGON (((0 0, 9 0, 9 9, 0 0)), ((0 0, 9 0, 9 9, 0 0)))",
        ] {
            assert_eq!(check(fine), Ok(()), "{fine}");
        }
        for (wrong, why) in [
            ("POLYGON ((0 0, 9 9, 9 0, 0 9, 0 0))", "Polygon self-intersection at lat=4.5 lon=4.5"),
            (
                "POLYGON ((0 0, 9 0, 9 9, 0 9, 0 0), (1 1, 1 3, 12 3, 12 1, 1 1))",
                "Polygon self-intersection at lat=3.0 lon=9.0",
            ),
            (
                "POLYGON ((0 0, 9 0, 9 9, 0 9, 0 0), (11 1, 11 3, 12 3, 12 1, 11 1))",
                "a hole lies outside of its polygon, at 11.0 1.0",
            ),
            ("POLYGON ((0 0, 1 1, 2 2, 0 0))", "at least three non-collinear points required"),
        ] {
            assert_eq!(check(wrong).unwrap_err(), why, "{wrong}");
        }
        let flat = |text| read(text).settled(Plane::Flat, false, &mut Free).unwrap_err();
        assert!(flat("POINT (1e39 0)").starts_with("invalid value 1e39; must be between"));
    }

    #[test]
    fn a_flat_map_is_as_coarse_as_its_index() {
        // Once their corners are rounded, the first one does not cross itself
        // any more, and the second one has no area.
        for (text, on_earth, on_flat) in [
            (
                "POLYGON ((13.447958077342353 52.2299347118983, 13.447995730677894 52.229943938527654, \
                 13.448011986319868 52.229916349884114, 13.448063515637257 52.22995567378255, \
                 13.447958077342353 52.2299347118983))",
                false,
                true,
            ),
            ("POLYGON ((0 16777216, 0 16777217, 1 16777217, 0 16777216))", true, false),
            ("POLYGON ((0 0, 1e-9 0, 1e-9 1e-9, 0 0))", true, true),
            // On the earth boxes may be lines and places.
            ("BBOX (5, 9, 5, 5)", true, false),
            ("BBOX (16777216, 16777217, 9, 5)", true, false),
            ("GEOMETRYCOLLECTION (POINT (1 1), BBOX (5, 5, 9, 5))", true, false),
            ("BBOX (16777216, 16777219, 9, 5)", true, true),
        ] {
            let is_fine = |plane| read(text).check(plane, &mut Budget(1000)).is_ok();
            assert_eq!([Plane::Earth, Plane::Flat].map(is_fine), [on_earth, on_flat], "{text}");
        }
    }

    #[test]
    fn boxes_on_a_flat_map_do_not_go_around() {
        let both = ["BBOX (2, 1, 4, 3)", "BBOX (1, 2, 4, 3)"].map(read);
        let held = |shape: &Geometry| shape.figure(Plane::Flat).to_bytes(Plane::Flat);
        let [turned, straight] = both.each_ref().map(held);
        assert_eq!(turned, straight);
        assert_eq!(both[0].check_boxes().unwrap_err(), "minX must be lower than maxX, got 2.0 > 1.0");
        assert_eq!(both[1].check_boxes(), Ok(()));
        assert!(read("GEOMETRYCOLLECTION (POINT (1 1), BBOX (2, 1, 4, 3))").check_boxes().is_err());
    }
}
