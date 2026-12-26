//! A point, and the whole numbers that an index holds of it.

/// A place on the earth, in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub lat: f64,
    pub lon: f64,
}

/// Degrees between two latitudes and two longitudes that an index can tell
/// apart: each has 32 bits.
pub(crate) const LAT_STEP: f64 = 180.0 / (1u64 << 32) as f64;
pub(crate) const LON_STEP: f64 = 360.0 / (1u64 << 32) as f64;

/// Bits of each half that make up a [`cell`](Point::cell). With more of them
/// there are more cells to go through, with fewer more points in each.
pub(crate) const CELL_BITS: u32 = 14;

impl Point {
    pub fn new(lat: f64, lon: f64) -> Self {
        Self { lat, lon }
    }

    /// What a column holds: the latitude in the upper half and the longitude
    /// in the lower one, each as the number of the step below it. Lucene has
    /// the same, so distances and buckets come out the same too.
    pub fn held(self) -> i64 {
        // The very last degree has no step of its own; it saturates.
        let lat = (self.lat / LAT_STEP).floor() as i32;
        let lon = (self.lon / LON_STEP).floor() as i32;
        (i64::from(lat) << 32) | i64::from(lon as u32)
    }

    /// The point that a column holds.
    pub fn of_held(held: i64) -> Self {
        let (lat, lon) = ((held >> 32) as i32, held as i32);
        Self { lat: f64::from(lat) * LAT_STEP, lon: f64::from(lon) * LON_STEP }
    }

    /// The point that a column would hold for this one, or why it can hold
    /// none.
    pub fn rounded(self) -> Result<Self, String> {
        for (what, value, most) in [("latitude", self.lat, 90.0), ("longitude", self.lon, 180.0)] {
            // Written so that it holds for what is not a number.
            if !(-most..=most).contains(&value) {
                return Err(format!("invalid {what} {value:?}; must be between -{most:?} and {most:?}"));
            }
        }
        Ok(Self::of_held(self.held()))
    }

    /// The number of the cell that a point lies in, by which it is looked
    /// up. A cell is some 1.2 kilometres high and at most twice as wide; the
    /// numbers of those next to each other mostly are, too, as the bits of
    /// longitude and latitude take turns.
    pub fn cell(held: i64) -> u64 {
        interleaved(held) >> (2 * (32 - CELL_BITS))
    }
}

/// The bits of what a column holds, those of the longitude and the latitude
/// in turns, counted from the south pole and the date line.
pub(crate) fn interleaved(held: i64) -> u64 {
    let from_zero = held as u64 ^ 0x8000_0000_8000_0000;
    in_turns((from_zero >> 32) as u32, from_zero as u32)
}

/// The same for steps counted from there.
pub(crate) fn in_turns(lat: u32, lon: u32) -> u64 {
    spread(lon) << 1 | spread(lat)
}

/// A number with a zero before each of its bits.
fn spread(number: u32) -> u64 {
    let mut bits = u64::from(number);
    for (by, mask) in [
        (16, 0x0000_FFFF_0000_FFFF),
        (8, 0x00FF_00FF_00FF_00FF),
        (4, 0x0F0F_0F0F_0F0F_0F0F),
        (2, 0x3333_3333_3333_3333),
        (1, 0x5555_5555_5555_5555),
    ] {
        bits = (bits | bits << by) & mask;
    }
    bits
}

/// Every other bit of a number, from the last on.
pub(crate) fn squeezed(bits: u64) -> u32 {
    let mut bits = bits & 0x5555_5555_5555_5555;
    for (by, mask) in [
        (1, 0x3333_3333_3333_3333),
        (2, 0x0F0F_0F0F_0F0F_0F0F),
        (4, 0x00FF_00FF_00FF_00FF),
        (8, 0x0000_FFFF_0000_FFFF),
        (16, 0x0000_0000_FFFF_FFFF),
    ] {
        bits = (bits | bits >> by) & mask;
    }
    bits as u32
}

/// The point that is reached by going on around the earth from where the
/// numbers end: over a pole, or across the date line. `None` for what is no
/// number.
pub fn wrapped(point: Point) -> Option<Point> {
    if !point.lat.is_finite() || !point.lon.is_finite() {
        return None;
    }
    let Point { mut lat, mut lon } = point;
    if lat.abs() > 90.0 {
        lat = around(lat);
        if lat.abs() > 90.0 {
            // Beyond the pole it goes down on the other side.
            lat = 180f64.copysign(lat) - lat;
            lon += 180.0;
        }
    }
    if lon.abs() > 180.0 {
        lon = around(lon);
    }
    Some(Point { lat, lon })
}

/// The same angle, more than -180 and at most 180 degrees.
fn around(angle: f64) -> f64 {
    let angle = angle % 360.0;
    match angle {
        angle if angle > 180.0 => angle - 360.0,
        angle if angle <= -180.0 => angle + 360.0,
        angle => angle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Elasticsearch 9.6 shows of the same points.
    #[test]
    fn points_are_held_as_lucene_does() {
        for (lat, lon, shown_lat, shown_lon) in [
            (41.12, -71.34, 41.1199999647215, -71.34000004269183),
            (2.0, 1.0, 1.9999999646097422, 0.9999999403953552),
            (90.0, 180.0, 89.99999995809048, 179.99999991618097),
            (-90.0, -180.0, -90.0, -180.0),
            (10.0, 30.0, 9.999999990686774, 29.999999972060323),
            (-90.0, -80.0, -90.0, -80.00000000931323),
            (0.0, -0.0, 0.0, 0.0),
        ] {
            let shown = Point::of_held(Point::new(lat, lon).held());
            assert_eq!(shown, Point::new(shown_lat, shown_lon), "{lat},{lon}");
        }
    }

    #[test]
    fn columns_are_ordered_by_latitude_first() {
        let points = [(-90.0, 180.0), (-1.0, 5.0), (0.0, -180.0), (0.0, -1.0), (0.0, 0.0), (0.1, -5.0)];
        // Of one latitude, those east of zero come first.
        let held = points.map(|(lat, lon)| Point::new(lat, lon).held());
        assert!(held[..3].is_sorted_by(|a, b| a < b));
        assert!(held[4] < held[2] && held[2] < held[3] && held[3] < held[5]);
    }

    #[test]
    fn cells_count_from_the_south_west() {
        let cell = |lat, lon| Point::cell(Point::new(lat, lon).held());
        assert_eq!(cell(-90.0, -180.0), 0);
        assert_eq!(cell(90.0, 180.0), (1 << 28) - 1);
        assert_eq!(cell(-90.0, 180.0), 0xAAA_AAAA);
        assert_eq!(cell(90.0, -180.0), 0x555_5555);
        assert_eq!((cell(0.0, 0.0), cell(-1e-9, 0.0)), (0xC00_0000, 0x955_5555));
        assert_eq!(cell(48.8584, 2.2945), cell(48.8583, 2.2946));
    }

    #[test]
    fn points_beyond_the_ends_go_around() {
        for ((lat, lon), wanted) in [
            ((91.0, 2.0), (89.0, -178.0)),
            ((-91.0, 2.0), (-89.0, -178.0)),
            ((1.0, 181.0), (1.0, -179.0)),
            ((1.0, -541.0), (1.0, 179.0)),
            ((270.0, 0.0), (-90.0, 0.0)),
            ((450.0, 10.0), (90.0, 10.0)),
            ((90.0, 180.0), (90.0, 180.0)),
            ((-90.0, -180.0), (-90.0, -180.0)),
        ] {
            assert_eq!(wrapped(Point::new(lat, lon)), Some(Point::new(wanted.0, wanted.1)), "{lat},{lon}");
        }
        assert_eq!(wrapped(Point::new(f64::NAN, 0.0)), None);
        assert_eq!(wrapped(Point::new(0.0, f64::INFINITY)), None);
    }
}
