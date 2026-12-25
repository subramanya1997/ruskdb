//! Geohashes: names of cells, each letter of which divides the cell that the
//! letters before it name into 32.

use crate::Point;
use crate::point::interleaved;

const LETTERS: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";

/// Letters that say anything about a point.
const MOST_LETTERS: usize = 12;

/// The cell with so many letters, 12 at most, that a point lies in.
pub fn geohash(point: Point, letters: usize) -> String {
    let bits = interleaved(point.held());
    let letter = |at: usize| LETTERS[(bits >> (59 - 5 * at)) as usize & 31];
    (0..letters.min(MOST_LETTERS)).map(|at| char::from(letter(at))).collect()
}

/// The south-western corner of a cell.
pub fn point_of_geohash(text: &str) -> Result<Point, String> {
    if text.is_empty() {
        return Err("empty geohash".into());
    }
    let (mut lat, mut lon) = (0u64, 0u64);
    let mut read = 0;
    for letter in text.chars().take(MOST_LETTERS) {
        let known = u8::try_from(letter).ok().and_then(|letter| LETTERS.iter().position(|l| *l == letter));
        let number = known.ok_or_else(|| format!("unsupported symbol [{letter}] in geohash [{text}]"))?;
        for bit in (0..5).rev() {
            let half = if read % 2 == 0 { &mut lon } else { &mut lat };
            *half = *half << 1 | (number as u64 >> bit & 1);
            read += 1;
        }
    }
    let degrees = |steps: u64, bits: usize, whole: f64| {
        let steps = (steps << (32 - bits)) as f64;
        steps / ((1u64 << 32) as f64 / whole) - whole / 2.0
    };
    Ok(Point::new(degrees(lat, read / 2, 180.0), degrees(lon, read.div_ceil(2), 360.0)))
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
}
