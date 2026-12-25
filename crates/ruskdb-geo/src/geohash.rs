//! Geohashes: names of cells, each letter of which divides the cell that the
//! letters before it name into 32.

use std::f64::consts::PI;

use crate::Point;
use crate::point::interleaved;

const LETTERS: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";

/// Letters that say anything about a point.
const MOST_LETTERS: usize = 12;

/// The cell with so many letters, 12 at most, that a point lies in.
pub fn geohash(point: Point, letters: usize) -> String {
    name_of_geohash(geohash_number(point.held(), letters), letters)
}

/// The same as a number, five bits for each letter, of what a column holds.
#[inline]
pub fn geohash_number(held: i64, letters: usize) -> u64 {
    interleaved(held) >> (64 - 5 * letters.clamp(1, MOST_LETTERS))
}

pub fn name_of_geohash(number: u64, letters: usize) -> String {
    let letters = letters.clamp(1, MOST_LETTERS);
    (0..letters).rev().map(|at| char::from(LETTERS[(number >> (5 * at)) as usize & 31])).collect()
}

/// The letters of the largest cells that are no larger than a distance in
/// metres. The size of a cell is its width and its height together, where
/// cells are the widest. `None` if even the smallest are larger.
pub fn letters_for(metres: f64) -> Option<usize> {
    /// Around the equator, and from pole to pole.
    const AROUND: f64 = 2.0 * PI * 6_378_137.0 + PI * 6_356_752.314_245;
    (1..=MOST_LETTERS).find(|letters| {
        let halvings = (5 * letters).div_ceil(2) as i32;
        AROUND / 2f64.powi(halvings) <= metres.abs()
    })
}

/// The bits of the longitude and the latitude that a name gives, with how
/// many of them there are. Letters after the twelfth say nothing.
pub(crate) fn halves(text: &str) -> Result<[(u64, u32); 2], String> {
    if text.is_empty() {
        return Err("empty geohash".into());
    }
    let mut halves = [(0, 0); 2];
    for letter in text.chars().take(MOST_LETTERS) {
        let known = u8::try_from(letter).ok().and_then(|letter| LETTERS.iter().position(|l| *l == letter));
        let number = known.ok_or_else(|| format!("unsupported symbol [{letter}] in geohash [{text}]"))?;
        for at in (0..5).rev() {
            // They take turns, and the longitude is first.
            let (bits, count) = &mut halves[usize::from(halves[0].1 > halves[1].1)];
            *bits = *bits << 1 | (number as u64 >> at & 1);
            *count += 1;
        }
    }
    Ok(halves)
}

/// The south-western corner of a cell.
pub fn point_of_geohash(text: &str) -> Result<Point, String> {
    geohash_corners(text).map(|(south_west, _)| south_west)
}

/// The south-western corner of a cell and the north-eastern one, which is
/// that of the next cell on.
pub fn geohash_corners(text: &str) -> Result<(Point, Point), String> {
    let [(lon, lon_bits), (lat, lat_bits)] = halves(text)?;
    let degrees = |bits: u64, count: u32, whole: f64| {
        let steps = (bits << (32 - count)) as f64;
        steps / ((1u64 << 32) as f64 / whole) - whole / 2.0
    };
    let corner =
        |more| Point::new(degrees(lat + more, lat_bits, 180.0), degrees(lon + more, lon_bits, 360.0));
    Ok((corner(0), corner(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Elasticsearch 9.6 has for the same.
    #[test]
    fn cells_and_their_corners() {
        for (lat, lon, name) in [
            (1.0, 2.0, "s01mtw037ms0"),
            (4.0, 3.0, "s0dnu20t9n41"),
            (6.0, 5.0, "s15d1u2bs3n4"),
            (28.41951122705923, -81.58118930548268, "djjcxtd7"),
            (-54.48979082798907, -37.07576688239972, "5nmdh26m"),
        ] {
            assert_eq!(geohash(Point::new(lat, lon), name.len()), name);
        }
        for (name, lat, lon) in [
            ("drm3btev3e86", 41.119999922811985, -71.34000029414892),
            ("drm3btev3e86zzzz", 41.119999922811985, -71.34000029414892),
            ("u", 45.0, 0.0),
            ("u4", 56.25, 0.0),
            ("1", -90.0, -135.0),
        ] {
            assert_eq!(point_of_geohash(name), Ok(Point::new(lat, lon)), "{name}");
        }
        for name in ["", "a", "DRM3", "é", " "] {
            assert!(point_of_geohash(name).is_err(), "{name}");
        }
    }

    /// The same.
    #[test]
    fn letters_for_distances() {
        for (metres, letters) in [
            (4e7, Some(1)),
            (7_505_668.0, Some(1)),
            (7_505_667.0, Some(2)),
            (1832.44, Some(6)),
            (1832.43, Some(7)),
            (5.0, Some(10)),
            (-5.0, Some(10)),
            (0.056, Some(12)),
            (0.0559, None),
            (0.0, None),
            (f64::NAN, None),
        ] {
            assert_eq!(letters_for(metres), letters, "{metres}");
        }
    }
}
