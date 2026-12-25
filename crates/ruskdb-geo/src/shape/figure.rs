//! Shapes made of places, lines and regions, and how they lie to each other.
//!
//! A document and a query are not alike here. The edges of a hole belong to
//! the region around it, but not to what a query with that region finds:
//! what only touches the hole from within is not found. And a query is only
//! contained in what goes on beyond all of its edges.

use super::path::{Edge, Path};
use super::place::{Frame, Meeting, Place};
use super::plane::Plane;
use super::round::Round;
use super::tree::{Stopped, Toll, Tree};
use crate::Lies;
use crate::area::Block;

type Maybe = Result<bool, Stopped>;

/// How documents that are found lie to what is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// They have a place in common.
    Intersects,
    /// They have none.
    Disjoint,
    /// All of the document is in the shape asked for.
    Within,
    /// All of the shape asked for is in the document.
    Contains,
}

/// All that is within a ring but not in one of its holes.
#[derive(Debug, Clone)]
pub(crate) struct Region {
    outer: Path,
    holes: Vec<Path>,
    /// Of the holes.
    tree: Tree,
}

#[derive(Debug, Clone)]
pub(crate) enum Part {
    Place(Place),
    Line(Path),
    Region(Region),
    Round(Round),
}

/// Many parts that may lie over each other.
#[derive(Debug, Clone)]
pub struct Figure {
    parts: Vec<Part>,
    tree: Tree,
}

impl Region {
    /// Each ring ends where it begins.
    pub fn new(outer: Path, holes: Vec<Path>) -> Self {
        let tree = Tree::new(holes.len(), 1, |at| holes[at].frame());
        Self { outer, holes, tree }
    }

    /// The outer one first.
    pub fn rings(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(&self.outer).chain(&self.holes)
    }

    /// Whether `see` is true of a hole with a place in `frame`.
    fn any_hole<T: Toll>(
        &self,
        frame: &Frame,
        toll: &mut T,
        mut see: impl FnMut(&Path, &mut T) -> Maybe,
    ) -> Maybe {
        self.tree.any(toll, |own, _| own.meets(frame), |at, toll| see(&self.holes[at], toll))
    }

    /// How a place lies to it. On an edge, also that of a hole, it is
    /// `Across`.
    fn lies<T: Toll>(&self, place: Place, toll: &mut T) -> Result<Lies, Stopped> {
        let lies = self.outer.lies(place, toll)?;
        if lies == Lies::Outside {
            return Ok(lies);
        }
        let mut of_hole = Lies::Outside;
        self.any_hole(&Frame { low: place, high: place }, toll, |hole, toll| {
            of_hole = of_hole.max(hole.lies(place, toll)?);
            Ok(of_hole != Lies::Outside)
        })?;
        Ok(match of_hole {
            Lies::Outside => lies,
            Lies::Across => Lies::Across,
            Lies::Inside => Lies::Outside,
        })
    }

    /// Whether a place is in it, or on an edge.
    fn has_closed<T: Toll>(&self, place: Place, toll: &mut T) -> Maybe {
        Ok(self.lies(place, toll)? != Lies::Outside)
    }

    /// The same, but the edges of the holes belong to these.
    fn has<T: Toll>(&self, place: Place, toll: &mut T) -> Maybe {
        if self.outer.lies(place, toll)? == Lies::Outside {
            return Ok(false);
        }
        let at = Frame { low: place, high: place };
        Ok(!self.any_hole(&at, toll, |hole, toll| Ok(hole.lies(place, toll)? != Lies::Outside))?)
    }

    /// Whether all of an edge is in one of the holes, or on its edges.
    fn has_in_hole<T: Toll>(&self, edge: Edge, toll: &mut T) -> Maybe {
        self.any_hole(&Frame { low: edge.0, high: edge.0 }, toll, |hole, toll| {
            Ok(hole.lies(edge.0, toll)? != Lies::Outside
                && hole.lies(edge.1, toll)? != Lies::Outside
                && !hole.meets(edge, Meeting::Cross, toll)?)
        })
    }

    /// Whether one of the edges of a path has a place in it that is not in a
    /// hole.
    fn meets_path<T: Toll>(&self, path: &Path, toll: &mut T) -> Maybe {
        let frame = path.frame();
        if !self.outer.frame().meets(&frame) {
            return Ok(false);
        }
        let Some(first) = path.places().first() else { return Ok(false) };
        if self.has(*first, toll)? {
            return Ok(true);
        }
        let see = |ring: &Path, toll: &mut T| {
            path.any_meeting(ring, Meeting::Touch, toll, |edge, _, toll| Ok(!self.has_in_hole(edge, toll)?))
        };
        // As it begins outside, it does not come in without meeting a ring.
        Ok(see(&self.outer, toll)? || self.any_hole(&frame, toll, see)?)
    }

    /// Whether a path has a place in it or on an edge.
    fn meets_path_closed<T: Toll>(&self, path: &Path, toll: &mut T) -> Maybe {
        let frame = path.frame();
        if !self.outer.frame().meets(&frame) {
            return Ok(false);
        }
        let Some(first) = path.places().first() else { return Ok(false) };
        let meets = |ring: &Path, toll: &mut T| meets_ring(path, ring, toll);
        Ok(self.has_closed(*first, toll)?
            || meets(&self.outer, toll)?
            || self.any_hole(&frame, toll, meets)?)
    }

    /// Whether all of a path is in it, and does not touch a hole.
    fn has_path<T: Toll>(&self, path: &Path, toll: &mut T) -> Maybe {
        let frame = path.frame();
        if !self.outer.frame().has_all_of(&frame) {
            return Ok(false);
        }
        for place in path.places() {
            if !self.has(*place, toll)? {
                return Ok(false);
            }
        }
        let see = |ring: &Path, least, toll: &mut T| path.any_meeting(ring, least, toll, |_, _, _| Ok(true));
        Ok(!see(&self.outer, Meeting::Cross, toll)?
            && !self.any_hole(&frame, toll, |hole, toll| see(hole, Meeting::Touch, toll))?)
    }

    /// Whether another region is in it, and does not touch a hole.
    fn has_region<T: Toll>(&self, other: &Self, toll: &mut T) -> Maybe {
        let has_hole = |hole: &Path, toll: &mut T| {
            let Some(place) = hole.places().first() else { return Ok(false) };
            // Its edges have been looked at. It may still have the hole.
            Ok(other.has_closed(*place, toll)? || other.meets_path_closed(hole, toll)?)
        };
        Ok(self.has_path(&other.outer, toll)? && !self.any_hole(&other.outer.frame(), toll, has_hole)?)
    }

    /// Whether a region of a document has a place in this one of a query.
    fn meets_region<T: Toll>(&self, document: &Self, toll: &mut T) -> Maybe {
        let (outer, frame) = (&document.outer, document.outer.frame());
        if !self.outer.frame().meets(&frame) {
            return Ok(false);
        }
        let (Some(first), Some(own)) = (outer.places().first(), self.outer.places().first()) else {
            return Ok(false);
        };
        if self.has(*first, toll)? {
            return Ok(true);
        }
        // Whatever is in a hole is not found, though it may touch the edges.
        let is_in = |hole: &Path, toll: &mut T| {
            if !hole.frame().has_all_of(&frame) {
                return Ok(false);
            }
            for place in outer.places() {
                if hole.lies(*place, toll)? == Lies::Outside {
                    return Ok(false);
                }
            }
            Ok(!outer.any_meeting(hole, Meeting::Cross, toll, |_, _, _| Ok(true))?)
        };
        if self.any_hole(&frame, toll, is_in)? {
            return Ok(false);
        }
        let meets = |ring: &Path, toll: &mut T| meets_ring(ring, outer, toll);
        if document.has_closed(*own, toll)?
            || meets(&self.outer, toll)?
            || self.any_hole(&frame, toll, meets)?
        {
            return Ok(true);
        }
        document.any_hole(&self.outer.frame(), toll, |hole, toll| meets_ring(hole, &self.outer, toll))
    }

    /// How all places of a frame lie to it.
    fn lies_to<T: Toll>(&self, frame: &Frame, toll: &mut T) -> Result<Lies, Stopped> {
        if !self.outer.frame().meets(frame) {
            return Ok(Lies::Outside);
        }
        if self.outer.is_in(frame, toll)?
            || self.any_hole(frame, toll, |hole, toll| hole.is_in(frame, toll))?
        {
            return Ok(Lies::Across);
        }
        self.lies(frame.low, toll)
    }
}

fn meets_ring<T: Toll>(one: &Path, other: &Path, toll: &mut T) -> Maybe {
    one.any_meeting(other, Meeting::Touch, toll, |_, _, _| Ok(true))
}

impl Part {
    fn frame(&self) -> Frame {
        match self {
            Self::Place(place) => Frame { low: *place, high: *place },
            Self::Line(line) => line.frame(),
            Self::Region(region) => region.outer.frame(),
            Self::Round(round) => round.frame(),
        }
    }

    /// Whether a query with this part finds a place.
    fn has<T: Toll>(&self, place: Place, toll: &mut T) -> Maybe {
        match self {
            Self::Place(own) => Ok(*own == place),
            Self::Line(line) => line.is_on(place, toll),
            Self::Region(region) => region.has(place, toll),
            Self::Round(round) => Ok(round.has(place)),
        }
    }

    /// Whether a query with this part finds a path.
    fn meets_path<T: Toll>(&self, path: &Path, toll: &mut T) -> Maybe {
        match self {
            Self::Place(place) => path.is_on(*place, toll),
            Self::Line(line) => meets_ring(path, line, toll),
            Self::Region(region) => region.meets_path(path, toll),
            Self::Round(round) => {
                path.any_edge(&round.frame(), toll, |(from, to), _| Ok(round.meets(from, to)))
            }
        }
    }

    /// Whether a query with this part finds a part of a document.
    fn meets<T: Toll>(&self, document: &Self, toll: &mut T) -> Maybe {
        match (document, self) {
            (Self::Place(place), _) => self.has(*place, toll),
            (Self::Line(line), _) => self.meets_path(line, toll),
            (Self::Region(region), Self::Place(place)) => region.has_closed(*place, toll),
            (Self::Region(region), Self::Line(line)) => region.meets_path_closed(line, toll),
            (Self::Region(region), Self::Region(own)) => own.meets_region(region, toll),
            (Self::Region(region), Self::Round(round)) => Ok(region.has_closed(round.centre(), toll)?
                || self.meets_path(&region.outer, toll)?
                || region.any_hole(&round.frame(), toll, |hole, toll| self.meets_path(hole, toll))?),
            // Documents have none.
            (Self::Round(_), _) => Ok(false),
        }
    }

    /// Whether all of a path is in it. Lines and places only have places.
    fn has_path<T: Toll>(&self, path: &Path, toll: &mut T) -> Maybe {
        match self {
            Self::Place(_) | Self::Line(_) => Ok(false),
            Self::Region(region) => region.has_path(path, toll),
            Self::Round(round) => {
                toll.pay(path.places().len() as u32)?;
                Ok(path.places().iter().all(|place| round.has(*place)))
            }
        }
    }

    fn has_all_of<T: Toll>(&self, document: &Self, toll: &mut T) -> Maybe {
        match (document, self) {
            (Self::Place(place), _) => self.has(*place, toll),
            (Self::Line(line), _) => self.has_path(line, toll),
            (Self::Region(region), Self::Region(own)) => own.has_region(region, toll),
            (Self::Region(region), _) => self.has_path(&region.outer, toll),
            (Self::Round(_), _) => Ok(false),
        }
    }

    /// One of its places.
    pub(super) fn first(&self) -> Option<Place> {
        match self {
            Self::Place(place) => Some(*place),
            Self::Line(line) => line.places().first().copied(),
            Self::Region(region) => region.outer.places().first().copied(),
            Self::Round(round) => Some(round.centre()),
        }
    }
}

impl Figure {
    pub(crate) fn new(mut parts: Vec<Part>) -> Self {
        if parts.len() > 2 {
            sort_by_place(&mut parts);
        }
        Self::sorted(parts)
    }

    /// Of parts that are in the order in which they were before.
    pub(super) fn sorted(parts: Vec<Part>) -> Self {
        let tree = Tree::new(parts.len(), 1, |at| parts[at].frame());
        Self { parts, tree }
    }

    pub(super) fn parts(&self) -> &[Part] {
        &self.parts
    }

    pub fn frame(&self) -> Frame {
        self.tree.frame()
    }

    /// Boxes on the earth.
    pub(crate) fn of_blocks(blocks: &[Block]) -> Self {
        let part = |block: &Block| {
            let Frame { low, high } = Plane::Earth.frame(block);
            let corners = [low, Place::new(high.x, low.y), high, Place::new(low.x, high.y), low];
            match (low.x == high.x, low.y == high.y) {
                (true, true) => Part::Place(low),
                (false, false) => Part::Region(Region::new(Path::new(corners.to_vec()), Vec::new())),
                _ => Part::Line(Path::new(vec![low, high])),
            }
        };
        Self::new(blocks.iter().map(part).collect())
    }

    /// What it lies in: one frame, or a few where there is much between them.
    pub(crate) fn frames(&self) -> Vec<Frame> {
        const MOST: usize = 4;
        let mut each: Vec<Frame> = self.parts.iter().map(Part::frame).collect();
        let mut frames = Vec::new();
        // A gap counts by how much of its side of the whole it is.
        let gap = |side: fn(Place) -> f64, each: &mut [Frame]| {
            each.sort_by(|a, b| side(a.low).total_cmp(&side(b.low)));
            let from = each.first().map_or(0.0, |frame| side(frame.low));
            let (mut end, mut widest, mut at) = (from, 0.0, 0);
            for (n, frame) in each.iter().enumerate() {
                if side(frame.low) - end > widest {
                    (widest, at) = (side(frame.low) - end, n);
                }
                end = end.max(side(frame.high));
            }
            (if end > from { widest / (end - from) } else { 0.0 }, at)
        };
        while !each.is_empty() {
            let (tall, _) = gap(|place| place.y, &mut each);
            let (wide, mut at) = gap(|place| place.x, &mut each);
            if tall > wide {
                at = gap(|place| place.y, &mut each).1;
            }
            let is_all = tall.max(wide) < 0.3 || frames.len() + 1 == MOST;
            let apart = if is_all { Vec::new() } else { each.split_off(at) };
            frames.push(each.iter().fold(Frame::NOTHING, |all, frame| all.with(frame)));
            each = apart;
        }
        frames
    }

    /// One of its places.
    pub fn first(&self) -> Option<Place> {
        self.parts.first().and_then(Part::first)
    }

    pub fn is_nothing(&self) -> bool {
        self.parts.is_empty()
    }

    /// Whether it has lines, which nothing but places can be within.
    pub fn has_lines(&self) -> bool {
        self.parts.iter().any(|part| matches!(part, Part::Line(_)))
    }

    /// Its places, if it has nothing else.
    pub fn places(&self) -> Option<Vec<Place>> {
        let place = |part: &Part| if let Part::Place(place) = part { Some(*place) } else { None };
        self.parts.iter().map(place).collect()
    }

    fn any_part<T: Toll>(
        &self,
        frame: &Frame,
        toll: &mut T,
        mut see: impl FnMut(&Part, &mut T) -> Maybe,
    ) -> Maybe {
        self.tree.any(toll, |own, _| own.meets(frame), |at, toll| see(&self.parts[at], toll))
    }

    /// Whether a query with it finds a place.
    pub fn has<T: Toll>(&self, place: Place, toll: &mut T) -> Maybe {
        self.any_part(&Frame { low: place, high: place }, toll, |part, toll| part.has(place, toll))
    }

    /// How all places of a frame lie to it.
    pub fn lies_to<T: Toll>(&self, frame: &Frame, toll: &mut T) -> Result<Lies, Stopped> {
        let mut lies = Lies::Outside;
        self.any_part(frame, toll, |part, toll| {
            let of_part = match part {
                Part::Region(region) => region.lies_to(frame, toll)?,
                Part::Round(round) => round.lies_to(frame),
                Part::Line(line) if !line.is_in(frame, toll)? => Lies::Outside,
                Part::Line(_) | Part::Place(_) => Lies::Across,
            };
            lies = lies.max(of_part);
            Ok(lies == Lies::Inside)
        })?;
        Ok(lies)
    }

    /// Whether a query with it finds a document.
    pub fn finds<T: Toll>(&self, document: &Self, relation: Relation, toll: &mut T) -> Maybe {
        if self.is_nothing() || document.is_nothing() {
            return Ok(false);
        }
        match relation {
            Relation::Intersects => self.meets(document, toll),
            Relation::Disjoint => Ok(!self.meets(document, toll)?),
            Relation::Within => self.has_all_of(document, toll),
            Relation::Contains => self.is_in(document, toll),
        }
    }

    fn meets<T: Toll>(&self, document: &Self, toll: &mut T) -> Maybe {
        self.tree.any_pair(&document.tree, false, toll, |at, other, toll| {
            let (part, other) = (&self.parts[at], &document.parts[other]);
            Ok(part.frame().meets(&other.frame()) && part.meets(other, toll)?)
        })
    }

    /// Whether each part of a document is in one of its parts.
    fn has_all_of<T: Toll>(&self, document: &Self, toll: &mut T) -> Maybe {
        if !self.frame().has_all_of(&document.frame()) {
            return Ok(false);
        }
        for part in &document.parts {
            if self.any_part(&part.frame(), toll, |own, toll| own.has_all_of(part, toll))? {
                continue;
            }
            // Each piece of a line may be in another one.
            let Part::Line(line) = part else { return Ok(false) };
            let is_beyond = self.parts.len() == 1
                || line.any_edge(&line.frame(), toll, |(from, to), toll| {
                    let piece = Path::new(vec![from, to]);
                    Ok(!self.any_part(&piece.frame(), toll, |own, toll| own.has_path(&piece, toll))?)
                })?;
            if is_beyond {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether each of its parts is in a region of a document, with all of
    /// the document's edges elsewhere. Its places may be anywhere in it.
    fn is_in<T: Toll>(&self, document: &Self, toll: &mut T) -> Maybe {
        if !document.frame().has_all_of(&self.frame()) {
            return Ok(false);
        }
        for part in &self.parts {
            if matches!(part, Part::Place(_)) {
                if !document.any_part(&part.frame(), toll, |other, toll| part.meets(other, toll))? {
                    return Ok(false);
                }
                continue;
            }
            let Some(first) = part.first() else { return Ok(false) };
            let mut is_inside = false;
            let is_met = document.any_part(&part.frame(), toll, |other, toll| {
                let Part::Region(region) = other else { return part.meets(other, toll) };
                if part.meets_path(&region.outer, toll)?
                    || region.any_hole(&part.frame(), toll, |hole, toll| part.meets_path(hole, toll))?
                {
                    return Ok(true);
                }
                is_inside = is_inside || region.has_closed(first, toll)?;
                Ok(false)
            })?;
            if is_met || !is_inside {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Puts those next to each other that are close to each other.
fn sort_by_place(parts: &mut [Part]) {
    let frame = parts.iter().fold(Frame::NOTHING, |frame, part| frame.with(&part.frame()));
    let (width, height) = (frame.high.x - frame.low.x, frame.high.y - frame.low.y);
    let step = |from: f64, all: f64, at: f64| {
        let share = if all > 0.0 { (at / 2.0 - from / 2.0) / (all / 2.0) } else { 0.0 };
        (share * f64::from(u32::MAX)) as u32
    };
    parts.sort_by_cached_key(|part| {
        let Frame { low, high } = part.frame();
        let (x, y) = (low.x / 2.0 + high.x / 2.0, low.y / 2.0 + high.y / 2.0);
        crate::point::in_turns(step(frame.low.y, height, y), step(frame.low.x, width, x))
    });
}

#[cfg(test)]
mod tests {
    use super::super::tree::{Budget, Free};
    use super::super::{Plane, Reading};
    use super::*;

    fn figure(text: &str) -> Figure {
        Reading::default().value(&text.into()).unwrap().figure(Plane::Flat)
    }

    const SQUARE: &str = "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))";
    const HOLED: &str = "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0), (2 2, 2 8, 8 8, 8 2, 2 2))";

    #[test]
    fn shapes_lie_to_each_other() {
        // Whether a query finds a document that intersects it, that is within
        // it, and that contains it.
        for (query, document, intersects, within, contains) in [
            (SQUARE, "POINT (5 5)", true, true, false),
            (SQUARE, "POINT (10 5)", true, true, false),
            (SQUARE, "POINT (11 5)", false, false, false),
            (SQUARE, "MULTIPOINT (5 5, 11 5)", true, false, false),
            (SQUARE, "LINESTRING (0 0, 10 10)", true, true, false),
            (SQUARE, "LINESTRING (5 5, 15 5)", true, false, false),
            // Along an edge, and touching from outside.
            (SQUARE, "LINESTRING (0 0, 10 0)", true, true, false),
            (SQUARE, "LINESTRING (10 5, 15 5)", true, false, false),
            (SQUARE, SQUARE, true, true, false),
            (SQUARE, "BBOX (-1, 11, 11, -1)", true, false, true),
            (SQUARE, "BBOX (10, 12, 11, -1)", true, false, false),
            (SQUARE, "BBOX (1, 2, 2, 1)", true, true, false),
            // What touches a hole from within is not found, though the edges
            // of the document's own holes are.
            (HOLED, "POINT (2 5)", false, false, false),
            (HOLED, "POINT (1 5)", true, true, false),
            (HOLED, "BBOX (2, 8, 8, 2)", false, false, false),
            (HOLED, "BBOX (3, 9, 5, 4)", true, false, false),
            (HOLED, SQUARE, true, false, false),
            ("POINT (2 5)", HOLED, true, false, true),
            ("POINT (5 5)", HOLED, false, false, false),
            ("BBOX (3, 4, 4, 3)", HOLED, false, false, false),
            ("LINESTRING (3 3, 5 5)", SQUARE, true, false, true),
            ("LINESTRING (0 0, 5 5)", SQUARE, true, false, false),
            ("POINT (5 5)", "LINESTRING (0 0, 10 10)", true, false, true),
            ("LINESTRING (0 0, 10 10)", "POINT (5 5)", true, true, false),
            ("LINESTRING (0 0, 10 10)", "LINESTRING (0 10, 10 0)", true, false, false),
            ("CIRCLE (5 5 2)", SQUARE, true, false, true),
            ("CIRCLE (5 5 2)", "BBOX (6, 9, 9, 6)", true, false, false),
            ("CIRCLE (5 5 2)", "BBOX (7, 9, 9, 7)", false, false, false),
            ("CIRCLE (5 5 2)", "BBOX (4, 6, 6, 4)", true, true, false),
            // Two halves are not one whole, but for the pieces of a line.
            (
                "GEOMETRYCOLLECTION (BBOX (0, 5, 9, 0), BBOX (5, 9, 9, 0))",
                "LINESTRING (1 1, 5 1, 8 1)",
                true,
                true,
                false,
            ),
            (
                "GEOMETRYCOLLECTION (BBOX (0, 5, 9, 0), BBOX (5, 9, 9, 0))",
                "BBOX (4, 6, 6, 4)",
                true,
                false,
                false,
            ),
            ("MULTIPOINT (1 1, 9 9)", SQUARE, true, false, true),
            ("MULTIPOINT (1 1, 11 9)", SQUARE, true, false, false),
        ] {
            let finds = |relation| figure(query).finds(&figure(document), relation, &mut Free).unwrap();
            let found = [Relation::Intersects, Relation::Within, Relation::Contains].map(finds);
            assert_eq!(found, [intersects, within, contains], "{query} {document}");
            assert_eq!(finds(Relation::Disjoint), !intersects, "{query} {document}");
        }
        let nothing = Figure::new(Vec::new());
        for relation in [Relation::Intersects, Relation::Disjoint, Relation::Within, Relation::Contains] {
            assert_eq!(nothing.finds(&figure(SQUARE), relation, &mut Free), Ok(false));
            assert_eq!(figure(SQUARE).finds(&nothing, relation, &mut Free), Ok(false));
        }
    }

    struct Dice(u64);

    impl Dice {
        fn below(&mut self, most: u32) -> i32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 33) % u64::from(most)) as i32
        }

        /// Often one that touches or goes along another.
        fn part(&mut self) -> String {
            let mut at = |most| self.below(most);
            let (x, y, wide, high) = (at(20), at(20), at(8) + 2, at(8) + 2);
            let (east, north, middle) = (x + wide, y + high, x + 1 + at(wide as u32 - 1));
            match at(5) {
                0 => format!("POINT ({x} {y})"),
                1 => format!("LINESTRING ({x} {y}, {middle} {north}, {east} {y})"),
                2 => format!("POLYGON (({x} {y}, {east} {y}, {middle} {north}, {x} {y}))"),
                3 if wide > 3 && high > 3 => {
                    let [w, s, e, n] = [x + 1, y + 1, east - 1, north - 1];
                    format!(
                        "POLYGON (({x} {y}, {east} {y}, {east} {north}, {x} {north}, {x} {y}), \
                         ({w} {s}, {w} {n}, {e} {n}, {e} {s}, {w} {s}))"
                    )
                }
                _ => format!("BBOX ({x}, {east}, {north}, {y})"),
            }
        }

        fn figure(&mut self) -> (String, Figure) {
            let parts: Vec<String> = (0..=self.below(4)).map(|_| self.part()).collect();
            let text = format!("GEOMETRYCOLLECTION ({})", parts.join(","));
            let figure = figure(&text);
            (text, figure)
        }
    }

    #[test]
    fn relations_go_together() {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
        let (mut met, mut within, mut containing) = (0, 0, 0);
        for _ in 0..4000 {
            let ((query_text, query), (text, document)) = (dice.figure(), dice.figure());
            let why = || format!("{query_text} {text}");
            let finds = |relation| query.finds(&document, relation, &mut Free).unwrap();
            let meets = finds(Relation::Intersects);
            met += usize::from(meets);
            assert_eq!(finds(Relation::Disjoint), !meets, "{}", why());
            if finds(Relation::Within) {
                within += 1;
                assert!(meets && query.frame().has_all_of(&document.frame()), "{}", why());
            }
            if finds(Relation::Contains) {
                containing += 1;
                assert!(meets && document.frame().has_all_of(&query.frame()), "{}", why());
            }
            // Of all places, also those between the corners.
            for _ in 0..10 {
                let place = Place::new(f64::from(dice.below(60)) / 2.0, f64::from(dice.below(60)) / 2.0);
                let has = query.has(place, &mut Free).unwrap();
                let alone = Figure::new(vec![Part::Place(place)]);
                assert_eq!(query.finds(&alone, Relation::Intersects, &mut Free), Ok(has), "{query_text}");
                let size = f64::from(dice.below(6));
                let frame = Frame { low: place, high: Place::new(place.x + size, place.y + size / 2.0) };
                match query.lies_to(&frame, &mut Free).unwrap() {
                    Lies::Inside => assert!(has, "{query_text} {frame:?}"),
                    Lies::Outside => assert!(!has, "{query_text} {frame:?}"),
                    Lies::Across => {}
                }
                let frames = query.frames();
                assert!(!has || frames.iter().any(|frame| frame.has(place)), "{query_text} {frames:?}");
            }
        }
        assert!(met > 500 && within > 10 && containing > 10, "{met} {within} {containing}");
    }

    #[test]
    fn much_work_is_stopped() {
        let teeth = |from: f64, step: f64| {
            let teeth = (0..5000).map(|n| f64::from(n) * step + from);
            let places: Vec<String> = teeth.map(|at| format!("{at} 0, {} 9", at + 9.0)).collect();
            figure(&format!("LINESTRING ({})", places.join(", ")))
        };
        // They lie side by side, and none meets one of the others.
        let (one, other) = (teeth(0.0, 1e-3), teeth(100.0, 1e-3));
        let finds =
            |one: &Figure, other: &Figure, steps| one.finds(other, Relation::Intersects, &mut Budget(steps));
        assert_eq!(finds(&one, &other, 100), Ok(false));
        assert_eq!(finds(&one, &one, 1), Err(Stopped));
        assert_eq!(finds(&one, &one, 1000), Ok(true));
    }
}
