//! Parts of the earth that points are looked for in, and which cells of an
//! index may have some of them.

use std::ops::RangeInclusive;

use crate::distance::gap_within;
use crate::point::{CELL_BITS, squeezed};
use crate::shape::{Figure, Free, Geometry, Plane, Position, Stopped, Toll};
use crate::{EARTH_RADIUS, Origin, Point, Polygon};

/// All places between two latitudes and two longitudes, in the steps that an
/// index can tell apart, counted from the south pole and the date line. The
/// ends belong to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub south: u32,
    pub north: u32,
    pub west: u32,
    pub east: u32,
}

impl Block {
    pub const WORLD: Self = Self { south: 0, north: u32::MAX, west: 0, east: u32::MAX };

    /// From a south-western corner to a north-eastern one, each given as an
    /// index holds it.
    pub fn between(low: i64, high: i64) -> Self {
        let ((south, west), (north, east)) = (steps(low), steps(high));
        Self { south, north, west, east }
    }

    /// Without a branch to guess at.
    #[inline]
    pub(crate) fn has(&self, lat: u32, lon: u32) -> bool {
        (lat.wrapping_sub(self.south) <= self.north.wrapping_sub(self.south))
            & (lon.wrapping_sub(self.west) <= self.east.wrapping_sub(self.west))
    }

    pub(crate) fn meets(&self, other: &Self) -> bool {
        self.south <= other.north
            && other.south <= self.north
            && self.west <= other.east
            && other.west <= self.east
    }

    pub fn has_all_of(&self, other: &Self) -> bool {
        self.has(other.south, other.west) && self.has(other.north, other.east)
    }

    /// The four sides, each a block without a width.
    pub fn sides(&self) -> [Self; 4] {
        let Self { south, north, west, east } = *self;
        [
            Self { north: south, ..*self },
            Self { south: north, ..*self },
            Self { east: west, ..*self },
            Self { west: east, ..*self },
        ]
    }

    /// The place in the middle, as an index holds it.
    pub(crate) fn middle(&self) -> i64 {
        let middle = |from: u32, to: u32| from + (to - from) / 2;
        held(middle(self.south, self.north), middle(self.west, self.east))
    }

    fn centre(&self) -> Point {
        Point::of_held(self.middle())
    }

    /// The south-western corner and the north-eastern one, in degrees.
    pub fn corners(&self) -> (Point, Point) {
        let point = |lat: u32, lon: u32| Point::of_held(held(lat, lon));
        (point(self.south, self.west), point(self.north, self.east))
    }
}

/// The steps that a point is on, from those that an index holds.
pub(crate) fn steps(held: i64) -> (u32, u32) {
    let from_zero = held as u64 ^ 0x8000_0000_8000_0000;
    ((from_zero >> 32) as u32, from_zero as u32)
}

/// The other way round.
pub(crate) fn held(lat: u32, lon: u32) -> i64 {
    ((u64::from(lat) << 32 | u64::from(lon)) ^ 0x8000_0000_8000_0000) as i64
}

/// How a cell lies to an area, from the least of it to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lies {
    Outside,
    /// Some of it may be inside. Its points have to be looked at.
    Across,
    Inside,
}

#[derive(Debug, Clone)]
enum Shape {
    /// All of the blocks.
    Blocks,
    Circle(Circle),
    Polygon(Polygon),
    Figure(Figure, Plane),
}

/// Places within a shape.
#[derive(Debug, Clone)]
pub struct Area {
    /// The shape is in here: one block, or a few with much between them, as
    /// on both sides of the date line. None if there is no place in it.
    blocks: Vec<Block>,
    shape: Shape,
}

/// Bits of all cells that the first search for spans goes down to at most.
const ALL_CELL_BITS: u32 = 2 * CELL_BITS;

/// Runs of cells to look up. Each costs as much as going through some
/// hundred cells, so what lies between two of them is often better not
/// skipped.
const MAX_SPANS: usize = 8;

impl Area {
    pub fn nothing() -> Self {
        Self { blocks: Vec::new(), shape: Shape::Blocks }
    }

    /// One place, given as an index holds it.
    pub fn place(held: i64) -> Self {
        let (lat, lon) = steps(held);
        Self::block(Block { south: lat, north: lat, west: lon, east: lon })
    }

    pub fn block(block: Block) -> Self {
        let is_one = block.south <= block.north && block.west <= block.east;
        Self { blocks: if is_one { vec![block] } else { Vec::new() }, shape: Shape::Blocks }
    }

    /// Between the parallels and the meridians of two corners, across the
    /// date line if the western one is the greater.
    pub fn rectangle(south_west: Point, north_east: Point) -> Self {
        let ((south, west), (north, east)) = (steps(south_west.held()), steps(north_east.held()));
        if south > north {
            return Self::nothing();
        }
        let block = |west, east| Block { south, north, west, east };
        // What is less than a step apart is the same meridian.
        let blocks = match west > east {
            true => vec![block(0, east), block(west, u32::MAX)],
            false => vec![block(west, east)],
        };
        Self { blocks, shape: Shape::Blocks }
    }

    /// All that is not more than so many metres from a point.
    pub fn circle(centre: Point, metres: f64) -> Self {
        Self { blocks: Circle::blocks(centre, metres), shape: Shape::Circle(Circle::new(centre, metres)) }
    }

    /// The parallels and meridians that such a circle lies between. This is
    /// for leaving points out without working out how far away they are.
    pub fn around(centre: Point, metres: f64) -> Self {
        Self { blocks: Circle::blocks(centre, metres), shape: Shape::Blocks }
    }

    pub fn polygon(polygon: Polygon) -> Self {
        let ((south_west, north_east), shape) = (polygon.corners(), Shape::Polygon(polygon));
        Self { shape, ..Self::rectangle(south_west, north_east) }
    }

    /// All that a query with a shape finds.
    pub fn figure(figure: Figure, plane: Plane) -> Self {
        let blocks = figure.frames().iter().map(|frame| plane.block(frame)).collect();
        Self { blocks, shape: Shape::Figure(figure, plane) }
    }

    /// The same as a figure, unless it is a polygon that goes around the
    /// earth.
    pub fn as_figure(&self) -> Option<Figure> {
        match &self.shape {
            Shape::Blocks => Some(Figure::of_blocks(&self.blocks)),
            Shape::Circle(circle) => {
                let centre = circle.centre.point();
                let centre = Position { x: centre.lon, y: centre.lat, z: f64::NAN };
                Some(Geometry::Circle { centre, radius: circle.metres }.figure(Plane::Earth))
            }
            Shape::Polygon(_) => None,
            Shape::Figure(figure, _) => Some(figure.clone()),
        }
    }

    /// What it lies in: one block, or a few.
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub fn is_nothing(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Whether a point is in it, given as an index holds it.
    pub fn has(&self, held: i64) -> bool {
        self.look(held, &mut Free).unwrap_or(false)
    }

    /// The same where that may take long: many edges may be close to one
    /// point.
    #[inline]
    pub fn look<T: Toll>(&self, held: i64, toll: &mut T) -> Result<bool, Stopped> {
        let (lat, lon) = steps(held);
        if !self.blocks.iter().any(|block| block.has(lat, lon)) {
            return Ok(false);
        }
        match &self.shape {
            Shape::Blocks => Ok(true),
            Shape::Circle(circle) => Ok(circle.has(Point::of_held(held))),
            Shape::Polygon(polygon) => polygon.has(Point::of_held(held), toll),
            Shape::Figure(figure, plane) => figure.has(plane.place(held), toll),
        }
    }

    /// What an index holds of points on its latitudes lies in here.
    pub fn latitudes(&self) -> RangeInclusive<i64> {
        let south = self.blocks.iter().map(|block| block.south).min().unwrap_or(u32::MAX);
        let north = self.blocks.iter().map(|block| block.north).max().unwrap_or(0);
        // The longitudes of the west have the greater numbers here.
        held(south, 0) & !0xFFFF_FFFF..=held(north, 0) | 0xFFFF_FFFF
    }

    /// Whether it has no other shape than that of its blocks.
    pub(crate) fn is_blocks(&self) -> bool {
        matches!(self.shape, Shape::Blocks)
    }

    pub fn lies<T: Toll>(&self, cell: u64, toll: &mut T) -> Result<Lies, Stopped> {
        let cell = block_of(cell, ALL_CELL_BITS);
        match &self.shape {
            Shape::Circle(circle) if self.meets(&cell) => Ok(circle.lies(&cell)),
            _ => self.lies_to(&cell, toll),
        }
    }

    /// How all places between two corners lie to it, each of them given as an
    /// index holds it.
    pub fn lies_between<T: Toll>(&self, low: i64, high: i64, toll: &mut T) -> Result<Lies, Stopped> {
        self.lies_to(&Block::between(low, high), toll)
    }

    pub(crate) fn meets(&self, other: &Block) -> bool {
        self.blocks.iter().any(|block| block.meets(other))
    }

    /// The same for a block of any size.
    pub fn lies_to<T: Toll>(&self, block: &Block, toll: &mut T) -> Result<Lies, Stopped> {
        if !self.meets(block) {
            return Ok(Lies::Outside);
        }
        match &self.shape {
            Shape::Blocks if self.blocks.iter().any(|own| own.has_all_of(block)) => Ok(Lies::Inside),
            Shape::Blocks => Ok(Lies::Across),
            Shape::Circle(circle) => Ok(circle.lies_to(block)),
            Shape::Polygon(polygon) => polygon.lies(block.corners(), toll),
            Shape::Figure(figure, plane) => figure.lies_to(&plane.frame(block), toll),
        }
    }

    /// Runs of cells, in order, that have all of it and a little more. They
    /// are few, whatever the shape.
    pub fn spans(&self) -> Vec<RangeInclusive<u64>> {
        // Divides cells into four, until there are enough of them.
        let (mut cells, mut bits) = (vec![0u64], 0);
        while bits < ALL_CELL_BITS {
            let smaller = cells.iter().flat_map(|cell| (0..4).map(move |part| cell << 2 | part));
            let smaller: Vec<u64> = smaller
                .filter(|cell| {
                    let cell = block_of(*cell, bits + 2);
                    self.blocks.iter().any(|block| block.meets(&cell))
                })
                .collect();
            if smaller.len() > 4 * MAX_SPANS {
                break;
            }
            (cells, bits) = (smaller, bits + 2);
        }
        let shift = ALL_CELL_BITS - bits;
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for cell in cells {
            let (first, last) = (cell << shift, ((cell + 1) << shift) - 1);
            match spans.last_mut() {
                Some((_, end)) if *end + 1 == first => *end = last,
                _ => spans.push((first, last)),
            }
        }
        while spans.len() > MAX_SPANS {
            // Closes the smallest gap.
            let gap = |at: &usize| spans[*at].0 - spans[at - 1].1;
            let Some(at) = (1..spans.len()).min_by_key(gap) else { break };
            let (_, end) = spans.remove(at);
            spans[at - 1].1 = end;
        }
        spans.into_iter().map(|(first, last)| first..=last).collect()
    }
}

/// What a cell covers whose number has so many bits.
fn block_of(cell: u64, bits: u32) -> Block {
    if bits == 0 {
        return Block::WORLD;
    }
    let first = cell << (64 - bits);
    let (south, west) = (squeezed(first), squeezed(first >> 1));
    let rest = u32::MAX.checked_shr(bits / 2).unwrap_or(0);
    Block { south, north: south | rest, west, east: west | rest }
}

/// More metres than there are from the centre of a cell to its corners.
const HALF_CELL: f64 = {
    // Half of the diagonal at the equator, where cells are widest.
    let cells = (1u64 << CELL_BITS) as f64;
    let (height, width) = (180.0 / cells, 360.0 / cells);
    const METRES: f64 = EARTH_RADIUS * std::f64::consts::PI / 180.0;
    // The height is half of the width, and 1.12 more than half of the root
    // of 1 + 4.
    1.0 + 1.12 * (if height < width { height } else { width }) * METRES
};

#[derive(Debug, Clone)]
pub(crate) struct Circle {
    centre: Origin,
    metres: f64,
    /// The gap of points on its edge, of the centre of the farthest cells
    /// that are all inside, and of the nearest ones that are all outside.
    edge: f64,
    inside: f64,
    outside: f64,
}

impl Circle {
    pub fn new(centre: Point, metres: f64) -> Self {
        Self {
            centre: Origin::new(centre),
            metres,
            edge: gap_within(metres),
            inside: gap_within(metres - HALF_CELL),
            outside: gap_within(metres + HALF_CELL),
        }
    }

    pub fn has(&self, point: Point) -> bool {
        self.centre.gap(point) <= self.edge
    }

    /// By the distance of the centre of the cell: none of its points is more
    /// than half of a cell nearer or farther away.
    fn lies(&self, cell: &Block) -> Lies {
        match self.centre.gap(cell.centre()) {
            gap if gap <= self.inside => Lies::Inside,
            gap if gap > self.outside => Lies::Outside,
            _ => Lies::Across,
        }
    }

    /// The same for a block of any size: every point of it can be reached
    /// from its centre by going up or down first, and then along a parallel.
    pub fn lies_to(&self, block: &Block) -> Lies {
        let (centre, (low, high)) = (block.centre(), block.corners());
        let height = (high.lat - low.lat) / 2.0;
        // Parallels are longest close to the equator.
        let nearest = if low.lat <= 0.0 && high.lat >= 0.0 { 0.0 } else { low.lat.abs().min(high.lat.abs()) };
        let width = (high.lon - low.lon) / 2.0 * nearest.to_radians().cos();
        // Neither the distance nor the centre is exact.
        let reach = (height + width).to_radians() * EARTH_RADIUS + 1.0;
        match self.centre.metres_to(centre) {
            metres if metres + reach <= self.metres => Lies::Inside,
            metres if metres - reach > self.metres => Lies::Outside,
            _ => Lies::Across,
        }
    }

    /// Parallels and meridians that it lies between.
    pub fn blocks(centre: Point, metres: f64) -> Vec<Block> {
        // The distance of points that are close by is not exact.
        let angle = (metres + 1.0) / EARTH_RADIUS;
        let Point { lat, lon } = centre;
        let height = angle.to_degrees();
        let (south, north) = (lat - height, lat + height);
        // With a pole in it, it has places on all meridians.
        let width = (angle.sin() / lat.to_radians().cos()).abs();
        let has_pole = south <= -90.0 || north >= 90.0 || width >= 1.0 - 1e-9;
        let (south, north) = (south.max(-90.0), north.min(90.0));
        let between =
            |west: f64, east: f64| Area::rectangle(Point::new(south, west), Point::new(north, east)).blocks;
        if has_pole {
            return between(-180.0, 180.0);
        }
        let width = width.asin().to_degrees();
        match (lon - width, lon + width) {
            (west, east) if west < -180.0 => between(west + 360.0, east),
            (west, east) if east > 180.0 => between(west, east - 360.0),
            (west, east) => between(west, east),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sieve;
    use crate::point::{LAT_STEP, LON_STEP, interleaved};

    /// The same numbers each time.
    struct Dice(u64);

    impl Dice {
        fn between(&mut self, low: f64, high: f64) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            low + (high - low) * (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        fn point(&mut self) -> Point {
            // Often at a place where something ends.
            let lat = [self.between(-90.0, 90.0), 89.99, -90.0, 0.0][self.between(0.0, 5.0) as usize % 4];
            let lon = [self.between(-180.0, 180.0), 179.99, -180.0, 0.0][self.between(0.0, 5.0) as usize % 4];
            Point::new(lat, lon)
        }

        fn area(&mut self) -> Area {
            let (one, two) = (self.point(), self.point());
            match self.between(0.0, 3.0) as usize {
                0 => {
                    let metres = 10f64.powf(self.between(-1.0, 7.4));
                    Area::circle(one, metres)
                }
                1 => {
                    let (south, north) = (one.lat.min(two.lat), one.lat.max(two.lat));
                    Area::rectangle(Point::new(south, one.lon), Point::new(north, two.lon))
                }
                _ => {
                    let size = 10f64.powf(self.between(-2.0, 1.8));
                    let points = (0..self.between(3.0, 12.0) as usize).map(|_| {
                        let lat = (one.lat + self.between(-size, size)).clamp(-90.0, 90.0);
                        Point::new(lat, (one.lon + self.between(-size, size)).clamp(-180.0, 180.0))
                    });
                    Area::polygon(Polygon::new(points.collect()).unwrap())
                }
            }
        }
    }

    /// What is looked up by cells is what is found by looking at all points.
    fn sifted(sieve: &Sieve, held: i64) -> bool {
        let mut out = vec![9];
        sieve.sift([4, 5, 6].into_iter(), &[held; 3], &mut out, &mut Free).unwrap();
        assert!(out == [9] || out == [9, 4, 5, 6]);
        out.len() == 4
    }

    #[test]
    fn cells_and_points_agree() {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
        let (mut inside, mut outside) = (0, 0);
        for n in 0..3000 {
            let area = dice.area();
            // It takes long to make.
            let sieve = (n % 10 == 0).then(|| Sieve::new(area.clone().into(), &mut Free).unwrap());
            let spans = area.spans();
            assert!(spans.len() <= MAX_SPANS && spans.is_sorted_by(|a, b| a.end() < b.start()));
            let corners: Vec<(Point, Point)> = area.blocks.iter().map(Block::corners).collect();
            for _ in 0..40 {
                // Close to the ends of the area, where most can go wrong.
                let (low, high) = corners[dice.between(0.0, corners.len() as f64) as usize];
                let more = dice.between(0.0, 0.05);
                let lat = dice.between(low.lat - more, high.lat + more).clamp(-90.0, 90.0);
                let lon = dice.between(low.lon - more, high.lon + more).clamp(-180.0, 180.0);
                let held = Point::new(lat, lon).held();
                let (cell, has) = (Point::cell(held), area.has(held));
                let is_spanned = spans.iter().any(|span| span.contains(&cell));
                assert!(!has || is_spanned && area.latitudes().contains(&held), "{area:?} {lat} {lon}");
                assert!(
                    sieve.as_ref().is_none_or(|sieve| sifted(sieve, held) == has),
                    "{area:?} {lat} {lon}"
                );
                match area.lies(cell, &mut Free).unwrap() {
                    Lies::Outside => assert!(!has, "{area:?} {lat} {lon}"),
                    Lies::Inside => assert!(has, "{area:?} {lat} {lon}"),
                    Lies::Across => continue,
                }
                *(if has { &mut inside } else { &mut outside }) += 1;
            }
        }
        assert!(inside > 10_000 && outside > 1_000, "{inside} {outside}");
    }

    #[test]
    fn circles_go_across_the_date_line_and_the_poles() {
        let has = |centre: (f64, f64), km: f64, lat: f64, lon: f64| {
            Area::circle(Point::new(centre.0, centre.1), km * 1000.0).has(Point::new(lat, lon).held())
        };
        assert!(has((1.0, 179.9), 200.0, 1.0, -179.5) && has((1.0, -179.9), 200.0, 1.0, 179.5));
        assert!(!has((1.0, 179.9), 50.0, 1.0, -179.5));
        assert!(has((90.0, 77.0), 1.0, 90.0, -10.0) && has((-89.9, 0.0), 50.0, -90.0, 180.0));
        assert!(has((89.0, 0.0), 300.0, 89.0, 180.0) && !has((89.0, 0.0), 200.0, 89.0, 180.0));
        assert!(has((0.0, 0.0), 30_000.0, 0.0, 180.0) && has((0.0, 0.0), 1e300, 0.0, 180.0));
        assert!(!has((0.0, 0.0), 20_015.0, 0.0, 180.0));
    }

    #[test]
    fn a_rectangle_may_go_around_the_back() {
        let area = |west, east| Area::rectangle(Point::new(-1.0, west), Point::new(1.0, east));
        let has = |area: &Area, lon| area.has(Point::new(0.0, lon).held());
        let front = area(-10.0, 10.0);
        let back = area(170.0, -170.0);
        for (lon, in_front, in_back) in
            [(0.0, true, false), (175.0, false, true), (180.0, false, true), (-180.0, false, true)]
        {
            assert_eq!((has(&front, lon), has(&back, lon)), (in_front, in_back), "{lon}");
        }
        assert!(Area::rectangle(Point::new(2.0, 0.0), Point::new(1.0, 1.0)).is_nothing());
        // What was worked out may be off by less than an index can tell.
        for (west, east) in [(1e-9, 0.0), (13.4 + 1e-8, 13.4), (180.0, 180.0 - 1e-8)] {
            assert_eq!(area(west, east).blocks(), area(east, east).blocks(), "{west} {east}");
        }
        assert_eq!((area(180.0, -180.0).blocks().len(), area(1e-7, 0.0).blocks().len()), (2, 2));
        assert!(Area::nothing().spans().is_empty() && !Area::nothing().has(0));
    }

    #[test]
    fn a_small_area_is_in_few_cells() {
        let circle = Area::circle(Point::new(48.8584, 2.2945), 500.0);
        let cells: u64 = circle.spans().iter().map(|span| span.end() - span.start() + 1).sum();
        assert!(cells <= 4, "{cells}");
    }

    #[test]
    fn numbers_of_cells_and_of_steps_fit() {
        let point = Point::new(-12.5, 100.25);
        let (lat, lon) = steps(point.held());
        assert_eq!(held(lat, lon), point.held());
        let block = block_of(interleaved(point.held()), 64);
        assert_eq!(block, Block { south: lat, north: lat, west: lon, east: lon });
        assert!((LAT_STEP * f64::from(lat) - 90.0 - point.lat).abs() < 1e-7);
        assert!((LON_STEP * f64::from(lon) - 180.0 - point.lon).abs() < 1e-7);
    }
}
