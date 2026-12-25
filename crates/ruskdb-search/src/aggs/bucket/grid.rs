//! `geohash_grid` and `geotile_grid`: a bucket for each cell of a map that
//! has points.

use std::cmp::Ordering;

use ruskdb_common::{Problem, Result};
use ruskdb_geo::{Point, geohash_number, letters_for, metres_of, name_of_geohash, tile_of, tiles_in};
use serde_json::Value;
use tantivy::columnar::MonotonicallyMappableToU64;

use super::counter::Counter;
use super::include::Allowed;
use super::terms::{Sizes, TermsCollector, pick};
use crate::aggs::answer::{Answer, Bucket, Finishing};
use crate::aggs::block::{Collector, Subs};
use crate::aggs::column::Column;
use crate::aggs::options::{Options, refused, token};
use crate::aggs::order::{By, Order};
use crate::aggs::partial::{Keyed, Partial, join_keyed};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::{Format, Held, Key, Real};
use crate::geo::{Sides, invalid};

/// Cells that divide the earth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cells {
    /// Geohashes of so many letters.
    Hashes(u32),
    /// The tiles of a zoom.
    Tiles(u32),
}

const MOST_LETTERS: u32 = 12;
const MAX_ZOOM: u32 = 29;

/// Buckets if nobody says how many.
const SIZE: usize = 10_000;

impl Cells {
    pub fn kind(self) -> &'static str {
        match self {
            Cells::Hashes(_) => "geohash_grid",
            Cells::Tiles(_) => "geotile_grid",
        }
    }

    /// Reads `precision`.
    pub fn parse(kind: &str, options: &Options<'_>) -> Result<Self> {
        let failed = |e| options.failed("precision", e);
        if kind == "geotile_grid" {
            let zoom = options.whole("precision")?.unwrap_or(7);
            let fits = u32::try_from(zoom).ok().filter(|zoom| *zoom <= MAX_ZOOM);
            return fits.map(Cells::Tiles).ok_or_else(|| {
                failed(refused(format!(
                    "Invalid geotile_grid precision of {zoom}. Must be between 0 and {MAX_ZOOM}."
                )))
            });
        }
        let letters = match options.get("precision") {
            None => 5,
            Some(Value::Number(number)) => number.as_i64().or(number.as_f64().map(|n| n as i64)).unwrap_or(0),
            Some(Value::String(text)) => match text.trim().parse::<i64>() {
                Ok(letters) => letters,
                Err(_) => {
                    let metres = metres_of(text, 1.0).map_err(|number| {
                        let reason = format!("For input string: \"{number}\"");
                        failed(Problem::bad("number_format_exception", reason).into())
                    })?;
                    let letters = letters_for(metres)
                        .ok_or_else(|| failed(refused(format!("precision too high [{text}]"))))?;
                    letters as i64
                }
            },
            Some(other) => {
                let reason = format!("[{kind}] precision doesn't support values of type: {}", token(other));
                return Err(Problem::bad("x_content_parse_exception", reason).into());
            }
        };
        let fits = u32::try_from(letters).ok().filter(|letters| (1..=MOST_LETTERS).contains(letters));
        fits.map(Cells::Hashes).ok_or_else(|| {
            failed(refused(format!(
                "Invalid geohash aggregation precision of {letters}. Must be between 1 and {MOST_LETTERS}."
            )))
        })
    }

    /// Cells have numbers less than this.
    pub fn count(self) -> u64 {
        match self {
            Cells::Hashes(letters) => 1 << (5 * letters),
            Cells::Tiles(zoom) => 1 << (2 * zoom),
        }
    }

    /// Bits of the column and of the row a cell is in.
    fn bits(self) -> (u32, u32) {
        match self {
            Cells::Hashes(letters) => ((5 * letters).div_ceil(2), 5 * letters / 2),
            Cells::Tiles(zoom) => (zoom, zoom),
        }
    }

    /// The column and the row that a point is in, from the west and from
    /// where rows are counted.
    #[inline]
    fn place(self, held: i64) -> (u32, u32) {
        match self {
            Cells::Tiles(zoom) => tile_of(Point::of_held(held), zoom),
            Cells::Hashes(_) => {
                let from_zero = held as u64 ^ 0x8000_0000_8000_0000;
                let first = |half: u32, bits: u32| (u64::from(half) >> (32 - bits)) as u32;
                let (columns, rows) = self.bits();
                (first(from_zero as u32, columns), first((from_zero >> 32) as u32, rows))
            }
        }
    }

    /// The number of the cell a point is in. Numbers are in the order that
    /// Elasticsearch has cells in.
    #[inline]
    fn number(self, held: i64) -> u64 {
        match self {
            Cells::Hashes(letters) => signed(letters, geohash_number(held, letters as usize)),
            Cells::Tiles(zoom) => {
                let (x, y) = self.place(held);
                u64::from(x) << zoom | u64::from(y)
            }
        }
    }

    pub fn name(self, number: u64) -> String {
        match self {
            Cells::Hashes(letters) => name_of_geohash(signed(letters, number), letters as usize),
            Cells::Tiles(zoom) => {
                format!("{zoom}/{}/{}", number >> zoom, number & ((1 << zoom) - 1))
            }
        }
    }
}

/// With all twelve letters, the first bit of a geohash is the sign of what
/// Elasticsearch orders them by. This turns one into the other and back.
#[inline]
fn signed(letters: u32, number: u64) -> u64 {
    if letters == MOST_LETTERS { number ^ 1 << (5 * MOST_LETTERS - 1) } else { number }
}

/// The columns and rows of the cells that have more in common with a box
/// than an edge. All of a cell counts, not just what is in the box.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    columns: (i64, i64),
    rows: (i64, i64),
    /// The box goes across the date line: it has the columns from the first
    /// one on and those up to the last.
    crosses: bool,
}

impl Window {
    /// For tiles, `sides` is on the earth.
    fn new(cells: Cells, sides: &Sides) -> Self {
        let crosses = sides.left > sides.right;
        if let Cells::Tiles(zoom) = cells {
            let (north_west, south_east) =
                (Point::new(sides.top, sides.left), Point::new(sides.bottom, sides.right));
            let [columns, rows] = tiles_in(north_west, south_east, zoom);
            return Self { columns, rows, crosses };
        }
        let (columns, rows) = cells.bits();
        let (columns, rows) = (f64::from(1u32 << columns), f64::from(1u32 << rows));
        let column = |lon: f64| (lon + 180.0) / 360.0 * columns;
        let row = |lat: f64| (lat + 90.0) / 180.0 * rows;
        // What is beyond the last cell is counted to it, if the box has some
        // of the cell.
        let last = |to: f64, count: f64| (to.ceil() - 1.0).min(count - 1.0) as i64;
        let window = Self {
            columns: (column(sides.left).floor() as i64, last(column(sides.right), columns)),
            rows: (row(sides.bottom).floor().max(0.0) as i64, last(row(sides.top), rows)),
            crosses,
        };
        if cells == Cells::Hashes(MOST_LETTERS) { window.with_date_line(columns as i64 - 1) } else { window }
    }

    /// The cells of twelve letters that end at the date line are also in the
    /// boxes that go across it from there.
    fn with_date_line(self, last: i64) -> Self {
        let (from, to) = self.columns;
        if to < 0 || !self.crosses && from >= 0 {
            return self;
        }
        let from = if self.crosses { from.min(last) } else { last };
        Self { columns: (from, to), crosses: true, ..self }
    }

    #[inline]
    fn has(&self, (column, row): (u32, u32)) -> bool {
        let (column, row) = (i64::from(column), i64::from(row));
        let (after, before) = (column >= self.columns.0, column <= self.columns.1);
        let is_beside = if self.crosses { after || before } else { after && before };
        is_beside && self.rows.0 <= row && row <= self.rows.1
    }
}

/// Cells as a request has them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Asked {
    pub cells: Cells,
    bounds: Option<Sides>,
}

impl Asked {
    pub fn parse(kind: &str, options: &Options<'_>) -> Result<Self> {
        let cells = Cells::parse(kind, options)?;
        let bounds = match options.get("bounds") {
            None => None,
            Some(Value::Object(sides)) => {
                Some(Sides::read(sides).map_err(|e| options.failed("bounds", e.into()))?)
            }
            Some(other) => {
                let reason = format!("[{kind}] bounds doesn't support values of type: {}", token(other));
                return Err(Problem::bad("x_content_parse_exception", reason).into());
            }
        };
        // It takes all sides to bound anything.
        Ok(Self { cells, bounds: bounds.filter(Sides::are_known) })
    }

    pub fn bind(&self) -> Result<Gridded> {
        // Only tiles have to be on the earth.
        if let (Cells::Tiles(_), Some(wrong)) =
            (self.cells, self.bounds.as_ref().and_then(Sides::off_the_earth))
        {
            return Err(refused(invalid(wrong)));
        }
        let window = self.bounds.map(|sides| Window::new(self.cells, &sides));
        Ok(Gridded { cells: self.cells, window })
    }

    /// Where the tile called `name` is among those here: a key that is before
    /// or after the same of them.
    pub fn place(&self, name: &str, descending: bool) -> Result<Key> {
        let whole = |part: &str| part.parse::<i32>().ok().and_then(|part| u64::try_from(part).ok());
        let parts: Option<Vec<u64>> = name.split('/').take(4).map(whole).collect();
        let (Some([zoom, x, y]), Cells::Tiles(own)) = (parts.as_deref(), self.cells) else {
            return Err(refused(format!(
                "Invalid geotile_grid hash string of {name}. Must be three integers in a form \"zoom/x/y\"."
            )));
        };
        // Numbers are between other kinds of keys.
        Ok(match zoom.cmp(&own.into()) {
            Ordering::Less => Key::Long(0),
            Ordering::Greater => Key::Double(Real::new(0.0)),
            // A row there is not is between the last one of its column and
            // the first one of the next.
            Ordering::Equal => Key::Unsigned(match (*y < 1 << own, descending) {
                (true, _) => x << own | y,
                (false, false) => ((x + 1) << own) - 1,
                (false, true) => (x + 1) << own,
            }),
        })
    }
}

/// Points as the cells they are in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Gridded {
    cells: Cells,
    window: Option<Window>,
}

impl Gridded {
    /// The number of each point's cell instead of the point. Points outside
    /// have the number after the last. `backwards`, the last cell is the
    /// first.
    fn open(self, values: &Values, segment: &Segment<'_>, backwards: bool) -> Result<Column> {
        let count = self.cells.count();
        let number = move |raw: u64| {
            let held = i64::from_u64(raw);
            if self.window.is_some_and(|window| !window.has(self.cells.place(held))) {
                return count;
            }
            let number = self.cells.number(held);
            if backwards { count - 1 - number } else { number }
        };
        let last = if self.window.is_some() { count } else { count - 1 };
        Ok(values.open(segment)?.mapped(Held::Unsigned, (0, last), number))
    }

    /// The same where documents with no point inside have no value.
    pub fn inside(self, values: &Values, segment: &Segment<'_>) -> Result<Column> {
        let column = self.open(values, segment, false)?;
        Ok(if self.window.is_some() { column.only_below(self.cells.count()) } else { column })
    }
}

pub(crate) struct Grid {
    asked: Asked,
    sizes: Sizes,
    source: Source,
}

impl Grid {
    pub fn parse(kind: &str, name: &str, options: &Options<'_>) -> Result<Self> {
        Ok(Self {
            asked: Asked::parse(kind, options)?,
            sizes: Sizes::of_any(name, options, SIZE)?,
            source: Source::of_points(options, "field")?,
        })
    }
}

impl Aggregation for Grid {
    fn has_buckets(&self) -> bool {
        true
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Points, self.asked.cells.kind())?;
        Ok(Box::new(BoundGrid { values, points: self.asked.bind()?, sizes: self.sizes }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let keyed = if let Partial::Keyed(keyed) = part { *keyed } else { Keyed::default() };
        let cells = self.asked.cells;
        let bucket = |key: Key, count, subs| {
            let number = if let Key::Unsigned(number) = key { number } else { 0 };
            let name = cells.name(cells.count() - 1 - number);
            Bucket::with_key(Key::Text(name.into()), &Format::Plain, count, subs)
        };
        let (list, _, _) = pick(keyed, &self.sizes, &usual(), agg, finishing, false, bucket)?;
        Ok(Answer::buckets(cells.kind(), list, false))
    }
}

/// The most documents first. Of equal ones the last cell is the first, which
/// is why cells are counted backwards.
fn usual() -> Order {
    Order(vec![(By::Count, true)])
}

struct BoundGrid {
    values: Values,
    points: Gridded,
    sizes: Sizes,
}

impl Bound for BoundGrid {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.points.open(&self.values, segment, true)?;
        let allowed = match self.points.window {
            None => Allowed::All,
            Some(_) => Allowed::Below(self.points.cells.count()),
        };
        // Answers have no place to say that a count may be too low, so few
        // are asked for at the price of many.
        let sizes = Sizes { shard_size: self.sizes.shard_size.max(SIZE), ..self.sizes };
        TermsCollector::boxed(column.possible(), &usual(), &sizes, segment, subs, None, |subs| {
            Counter::new(column, allowed, subs, segment.budget)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sides(top: f64, left: f64, bottom: f64, right: f64) -> Sides {
        Sides { top, left, bottom, right }
    }

    /// The cells a window has, of all there are.
    fn cells_in(cells: Cells, sides: &Sides) -> Vec<(u32, u32)> {
        let window = Window::new(cells, sides);
        let (columns, rows) = cells.bits();
        let all = (0..1 << columns).flat_map(|column| (0..1 << rows).map(move |row| (column, row)));
        all.filter(|place| window.has(*place)).collect()
    }

    #[test]
    fn an_edge_is_not_enough() {
        // Tiles of zoom 3 are 45 degrees wide.
        let tiles = |sides: Sides| cells_in(Cells::Tiles(3), &sides);
        assert_eq!(tiles(sides(10.0, 45.0, 5.0, 90.0)), [(5, 3)]);
        assert_eq!(tiles(sides(10.0, 44.0, -5.0, 45.5)), [(4, 3), (4, 4), (5, 3), (5, 4)]);
        assert_eq!(tiles(sides(10.0, 90.0, 5.0, 90.0)), []);
        // Across the date line, and up to it from either side.
        assert_eq!(tiles(sides(10.0, 170.0, 5.0, -170.0)), [(0, 3), (7, 3)]);
        assert_eq!(tiles(sides(10.0, 180.0, 5.0, -170.0)), [(0, 3)]);
        assert_eq!(tiles(sides(10.0, 170.0, 5.0, -180.0)), [(7, 3)]);
        // There are no tiles near the poles, though their points count to the
        // last ones.
        assert_eq!(tiles(sides(90.0, 1.0, 85.5, 2.0)), []);
        assert_eq!(tiles(sides(90.0, 1.0, 84.0, 2.0)), [(4, 0)]);
        assert_eq!(cells_in(Cells::Hashes(1), &sides(90.0, 0.0, 45.0, 45.0)), [(4, 3)]);
    }

    /// As Elasticsearch 9.6 has them: with all letters, the last cells before
    /// the date line are in boxes that begin there.
    #[test]
    fn boxes_that_begin_at_the_date_line() {
        let last = Point::new(0.0, 180.0).held();
        for (letters, left, right, has) in [
            (12, 180.0, -90.0, true),
            (11, 180.0, -90.0, false),
            (11, 179.5, -90.0, true),
            (12, 180.0, -180.0, false),
            (12, 179.0, -180.0, true),
            (12, 180.0, 180.0, false),
            (12, -190.0, -90.0, true),
            (11, -190.0, -90.0, false),
            (12, -190.0, -180.0, false),
            (12, -180.0, -90.0, false),
            (12, -180.0, 180.0, true),
        ] {
            let cells = Cells::Hashes(letters);
            let window = Window::new(cells, &sides(10.0, left, -10.0, right));
            assert_eq!(window.has(cells.place(last)), has, "{letters} {left} {right}");
        }
    }

    /// A window has the cells whose corners say that they share some of its
    /// area, wherever the box is.
    #[test]
    fn windows_have_the_cells_that_boxes_do() {
        let mut seed = 5u64;
        let mut random = |most: f64| {
            seed = crate::aggs::value::mix(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
            (seed % 65_536) as f64 / 65_535.0 * 2.0 * most - most
        };
        for round in 0..4000 {
            let cells = Cells::Hashes(1 + round % 4);
            let point = Point::of_held(Point::new(random(90.0), random(180.0)).held());
            // Often close by, as others have nothing to do with the cell.
            let size = 200.0 / f64::from(1 << (round % 12));
            let mut near = |at: f64, most: f64| (at + random(size)).clamp(-most, most);
            let (a, b) = (near(point.lat, 90.0), near(point.lat, 90.0));
            let (left, right) = (near(point.lon, 180.0), near(point.lon, 180.0));
            let window = Window::new(cells, &sides(a.max(b), left, a.min(b), right));
            let (low, high) = ruskdb_geo::geohash_corners(&cells.name(cells.number(point.held()))).unwrap();
            let shares = |from: f64, to: f64, low: f64, high: f64| from < high && low < to;
            let beside = match left <= right {
                true => shares(left, right, low.lon, high.lon),
                false => shares(left, 180.0, low.lon, high.lon) || shares(-180.0, right, low.lon, high.lon),
            };
            let expected = beside && shares(a.min(b), a.max(b), low.lat, high.lat);
            assert_eq!(window.has(cells.place(point.held())), expected, "{cells:?} {point:?} {window:?}");
        }
    }

    /// What pages go on after, whether or not there is such a tile.
    #[test]
    fn names_have_a_place_among_tiles() {
        let options = serde_json::json!({ "precision": 2 });
        let asked = Asked::parse("geotile_grid", &Options::of("geotile_grid", &options).unwrap()).unwrap();
        let place = |name: &str, descending| asked.place(name, descending).unwrap();
        assert_eq!(place("2/1/3", false), Key::Unsigned(7));
        assert_eq!(place("2/1/3", true), Key::Unsigned(7));
        // All of column 1 and nothing of column 2 is before this one.
        assert_eq!(place("2/1/9", false), Key::Unsigned(7));
        assert_eq!(place("2/1/9", true), Key::Unsigned(8));
        for descending in [false, true] {
            assert!(place("1/1/1", descending) < Key::Unsigned(0));
            assert!(place("3/0/0", descending) > Key::Unsigned(u64::MAX));
        }
        for name in ["", "2/1", "2/1/3/4", "2/-1/3", "a/b/c", "2/1/99999999999"] {
            assert!(asked.place(name, false).is_err(), "{name}");
        }
    }

    #[test]
    fn numbers_name_cells() {
        let held = Point::new(52.37, 4.9).held();
        for (cells, name) in [
            (Cells::Tiles(0), "0/0/0"),
            (Cells::Tiles(6), "6/32/21"),
            (Cells::Hashes(3), "u17"),
            (Cells::Hashes(12), "u173zt8j678f"),
        ] {
            assert_eq!(cells.name(cells.number(held)), name);
            assert!(cells.number(held) < cells.count());
        }
        // Of all twelve letters, the second half comes first.
        let north = Cells::Hashes(12).number(held);
        assert!(north < Cells::Hashes(12).number(Point::new(-10.0, -100.0).held()));
    }
}
