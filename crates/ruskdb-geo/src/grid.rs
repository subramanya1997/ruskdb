//! The cells of grids that maps are drawn with.

use std::f64::consts::PI;

use crate::area::{Block, held};
use crate::geohash::halves;
use crate::{Area, Point};

/// Zooms that tiles are numbered for.
const MAX_ZOOM: u32 = 29;

/// The last latitude that has tiles: up to here a map of the world is as
/// high as it is wide.
const LAST_LATITUDE: f64 = 85.051_128_779_806_6;

/// Why something names no cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridError {
    /// It is not written like a name.
    Unreadable(String),
    /// There is no such cell.
    Unknown(String),
}

/// The points whose geohash begins so.
pub fn geohash_block(text: &str) -> Result<Area, GridError> {
    let ends = |(bits, count): (u64, u32)| {
        let left = 32 - count;
        ((bits << left) as u32, (((bits + 1) << left) - 1) as u32)
    };
    let [(west, east), (south, north)] = halves(text).map_err(GridError::Unreadable)?.map(ends);
    Ok(Area::block(Block { south, north, west, east }))
}

/// How many tiles there are from the date line to a longitude.
fn tiles_to_lon(lon: f64, tiles: u32) -> u32 {
    let tile = ((lon + 180.0) / 360.0 * f64::from(tiles)).floor();
    // More than fits, or less than nothing, is the last or the first one.
    (tile as u32).min(tiles - 1)
}

/// The same from the north.
fn tiles_to_lat(lat: f64, tiles: u32) -> u32 {
    let sin = lat.to_radians().sin();
    let from_north = 0.5 - ((1.0 + sin) / (1.0 - sin)).ln() / (4.0 * PI);
    ((from_north * f64::from(tiles)).floor() as u32).min(tiles - 1)
}

/// The tile that a point is counted to, as `x` and `y`. Beyond the last
/// latitude that is the one next to it, though [`tile_block`] has it end
/// there.
pub fn tile_of(point: Point, zoom: u32) -> (u32, u32) {
    let tiles = 1 << zoom.min(MAX_ZOOM);
    (tiles_to_lon(point.lon, tiles), tiles_to_lat(point.lat, tiles))
}

/// The columns and the rows of the tiles that have more in common with a box
/// than an edge, from the first to the last. There are none if the last comes
/// before the first, but for the columns of a box across the date line.
///
/// Edges of tiles are nowhere exact, so that a box may end a trace behind the
/// one it is meant to end at. They are the same if points on them are held
/// alike.
pub fn tiles_in(north_west: Point, south_east: Point, zoom: u32) -> [(i64, i64); 2] {
    let tiles = 1 << zoom.min(MAX_ZOOM);
    if south_east.lat > LAST_LATITUDE || north_west.lat < -LAST_LATITUDE {
        return [(0, -1); 2];
    }
    let lon = |x: u32| Point::new(0.0, f64::from(x) / f64::from(tiles) * 360.0 - 180.0).held();
    let lat = |y: u32| {
        let from_north = f64::from(y) / f64::from(tiles);
        Point::new((PI * (1.0 - 2.0 * from_north)).sinh().atan().to_degrees(), 0.0).held()
    };
    let [north, south] = [north_west, south_east].map(|corner| Point::new(corner.lat, 0.0).held());
    let [west, east] = [north_west, south_east].map(|corner| Point::new(0.0, corner.lon).held());
    let (left, top) = tile_of(north_west, zoom);
    let (right, bottom) = tile_of(south_east, zoom);
    let after = |tile: u32, is_at_its_end: bool| i64::from(tile) + i64::from(is_at_its_end);
    let before = |tile: u32, is_at_its_start: bool| i64::from(tile) - i64::from(is_at_its_start);
    [
        (after(left, lon(left + 1) == west), before(right, lon(right) == east)),
        (after(top, lat(top + 1) == north), before(bottom, lat(bottom) == south)),
    ]
}

/// The points on a tile, `zoom/x/y`.
pub fn tile_block(text: &str) -> Result<Area, GridError> {
    let parts: Vec<Option<i32>> = text.split('/').take(4).map(|part| part.parse().ok()).collect();
    let [Some(zoom), Some(x), Some(y)] = parts[..] else {
        return Err(GridError::Unreadable(format!(
            "Invalid geotile_grid hash string of {text}. Must be three integers in a form \"zoom/x/y\"."
        )));
    };
    let zoom = u32::try_from(zoom).ok().filter(|zoom| *zoom <= MAX_ZOOM).ok_or_else(|| {
        GridError::Unknown(format!(
            "Invalid geotile_grid precision of {zoom}. Must be between 0 and {MAX_ZOOM}."
        ))
    })?;
    let tiles = 1u32 << zoom;
    let (Some(x), Some(y)) = (among(x, tiles), among(y, tiles)) else {
        return Err(GridError::Unknown(format!("Zoom/X/Y combination is not valid: {zoom}/{x}/{y}")));
    };
    let lon = |step: u32| tiles_to_lon(Point::of_held(held(0, step)).lon, tiles);
    let lat = |step: u32| tiles_to_lat(Point::of_held(held(step, 0)).lat, tiles);
    let last = |lat: f64| (Point::new(lat, 0.0).held() >> 32) as u32 ^ 1 << 31;
    let (west, after_east) = (first(|step| lon(step) >= x), first(|step| lon(step) > x));
    let (south, after_north) = (first(|step| lat(step) <= y), first(|step| lat(step) < y));
    // There is at least the step that comes before.
    let before = |step: u64| (step.max(1) - 1) as u32;
    if south > u64::from(u32::MAX) || west > u64::from(u32::MAX) {
        return Ok(Area::nothing());
    }
    Ok(Area::block(Block {
        south: (south as u32).max(last(-LAST_LATITUDE)),
        north: before(after_north).min(last(LAST_LATITUDE)),
        west: west as u32,
        east: before(after_east),
    }))
}

fn among(number: i32, tiles: u32) -> Option<u32> {
    u32::try_from(number).ok().filter(|number| *number < tiles)
}

/// The first step for which something holds that holds for all after it, or
/// how many there are.
fn first(holds: impl Fn(u32) -> bool) -> u64 {
    let (mut low, mut high) = (0u64, 1u64 << 32);
    while low < high {
        let middle = (low + high) / 2;
        match holds(middle as u32) {
            true => high = middle,
            false => low = middle + 1,
        }
    }
    low
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geohash;

    fn has(area: Result<Area, GridError>, lat: f64, lon: f64) -> bool {
        area.unwrap().has(Point::new(lat, lon).held())
    }

    #[test]
    fn a_point_is_in_the_cells_that_are_named_after_it() {
        for (lat, lon) in [(48.8566, 2.3522), (-90.0, -180.0), (90.0, 180.0), (0.0, 0.0), (-33.9, 151.2)] {
            for letters in 1..=12 {
                let name = geohash(Point::new(lat, lon), letters);
                assert!(has(geohash_block(&name), lat, lon), "{name}");
            }
        }
        // Letters after the twelfth do not count.
        assert!(has(geohash_block(&format!("u09tvw0f64r7{}", "z".repeat(100_000))), 48.8566, 2.3522));
        assert!(has(geohash_block("s0"), 5.624_999_9, 11.249_999_9));
        assert!(!has(geohash_block("s0"), 5.625, 1.0) && !has(geohash_block("s0"), 1.0, 11.25));
        assert!(geohash_block("").is_err() && geohash_block("a").is_err() && geohash_block("S").is_err());
    }

    /// As Elasticsearch 9.6 has them.
    #[test]
    fn tiles() {
        for (tile, lat, lon, inside) in [
            ("0/0/0", 85.051_128_779_806_6, 1.0, true),
            ("0/0/0", 85.06, 1.0, false),
            ("0/0/0", -85.06, 1.0, false),
            ("1/1/1", 0.0, 0.0, true),
            ("1/1/0", 0.0, 0.0, false),
            ("1/0/0", 10.0, -180.0, true),
            ("1/1/0", 10.0, 180.0, true),
            ("3/4/2", 48.8566, 2.3522, true),
            ("8/129/88", 48.8566, 2.3522, true),
            ("8/128/88", 48.8566, 2.3522, false),
            ("3/4/3", 40.979_898_069_620_13, 0.0, true),
        ] {
            assert_eq!(has(tile_block(tile), lat, lon), inside, "{tile} {lat} {lon}");
        }
        for wrong in ["", "x", "1/0", "1/0/0/0", "1/0/a", " 1/0/0"] {
            assert!(matches!(tile_block(wrong), Err(GridError::Unreadable(_))), "{wrong}");
        }
        for unknown in ["30/0/0", "-1/0/0", "1/2/0", "1/-1/0", "0/0/1"] {
            assert!(matches!(tile_block(unknown), Err(GridError::Unknown(_))), "{unknown}");
        }
    }

    /// As Elasticsearch 9.6 counts them.
    #[test]
    fn every_point_is_counted_to_a_tile() {
        for (lat, lon, tile) in [
            (90.0, 0.0, (2, 0)),
            (85.05, 0.0, (2, 0)),
            (0.0, 0.0, (2, 2)),
            (0.0, 180.0, (3, 2)),
            (0.0, -180.0, (0, 2)),
            (-85.06, 0.0, (2, 3)),
            (-90.0, 10.0, (2, 3)),
        ] {
            assert_eq!(tile_of(Point::of_held(Point::new(lat, lon).held()), 2), tile, "{lat} {lon}");
        }
    }

    #[test]
    fn tiles_leave_nothing_out() {
        // All tiles of a zoom next to each other have each step once.
        let row: Vec<Block> =
            (0..8).map(|x| *tile_block(&format!("3/{x}/2")).unwrap().blocks().first().unwrap()).collect();
        assert_eq!((row[0].west, row[7].east), (0, u32::MAX));
        assert!(row.windows(2).all(|two| two[0].east + 1 == two[1].west));
        let column: Vec<Block> =
            (0..8).map(|y| *tile_block(&format!("3/1/{y}")).unwrap().blocks().first().unwrap()).collect();
        assert!(column.windows(2).all(|two| two[1].north + 1 == two[0].south));
    }

    /// Worked out by hand where the edges of tiles are known, and as
    /// Elasticsearch 9.6 has them.
    #[test]
    fn boxes_have_tiles() {
        // Zoom 5 has tiles of 11.25 degrees.
        let (north, south) = (66.513_260_443_111_86, 61.606_396_371_386_27);
        let step = 360.0 / 2f64.powi(32);
        for (zoom, [top, left, bottom, right], tiles) in [
            // Exactly tile 5/28/8, and a step more to each side.
            (5, [north, 135.0, south, 146.25], [(28, 28), (8, 8)]),
            (5, [north + step, 135.0 - step, south - step, 146.25 + step], [(27, 29), (7, 9)]),
            // Too little more to matter.
            (5, [north, 135.0, south, 146.25 + step / 2.0], [(28, 28), (8, 8)]),
            // The same box has four tiles of the next zoom, and is in one of
            // the zoom before.
            (6, [north, 135.0, south, 146.25], [(56, 57), (16, 17)]),
            (4, [north, 135.0, south, 146.25], [(14, 14), (4, 4)]),
            // Nothing but an edge, and a line within a tile.
            (5, [north, 135.0, south, 135.0], [(28, 27), (8, 8)]),
            (5, [north, 136.0, south, 136.0], [(28, 28), (8, 8)]),
            // All there is, and across the date line.
            (0, [90.0, -180.0, -90.0, 180.0], [(0, 0), (0, 0)]),
            (1, [90.0, 180.0, 0.0, -180.0], [(2, -1), (0, 0)]),
            (1, [90.0, 170.0, 0.0, -170.0], [(1, 0), (0, 0)]),
            (29, [1e-9, -1e-9, -1e-9, 1e-9], [(268_435_455, 268_435_455), (268_435_456, 268_435_456)]),
        ] {
            let found = tiles_in(Point::new(top, left), Point::new(bottom, right), zoom);
            assert_eq!(found, tiles, "{zoom} {top} {left} {bottom} {right}");
        }
        for (top, bottom) in [(90.0, 85.06), (-85.06, -90.0)] {
            assert_eq!(tiles_in(Point::new(top, 1.0), Point::new(bottom, 2.0), 3)[1], (0, -1));
        }
    }

    /// A box around a tile has that one only, whatever the zoom.
    #[test]
    fn boxes_of_tiles_have_one() {
        for zoom in 0..=MAX_ZOOM {
            let tiles = 1u32 << zoom;
            let lon = |x: u32| f64::from(x) / f64::from(tiles) * 360.0 - 180.0;
            let lat =
                |y: u32| (PI * (1.0 - 2.0 * f64::from(y) / f64::from(tiles))).sinh().atan().to_degrees();
            for (x, y) in [(0, 0), (tiles / 2, tiles / 3), (tiles / 7, tiles / 2), (tiles - 1, tiles - 1)] {
                let north_west = Point::new(lat(y), lon(x));
                let south_east = Point::new(lat(y + 1), lon(x + 1));
                let (x, y) = (i64::from(x), i64::from(y));
                assert_eq!(tiles_in(north_west, south_east, zoom), [(x, x), (y, y)], "{zoom}/{x}/{y}");
            }
        }
    }
}
