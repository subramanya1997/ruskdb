//! Shapes as well-known binary.

use super::geometry::{Geometry, Kind, Position};

/// The number of a kind. That of a box is of this format alone.
fn number(kind: Kind) -> u32 {
    match kind {
        Kind::Point => 1,
        Kind::Line => 2,
        Kind::Polygon => 3,
        Kind::MultiPoint => 4,
        Kind::MultiLine => 5,
        Kind::MultiPolygon => 6,
        Kind::Collection => 7,
        Kind::Circle => 17,
        Kind::Box => 18,
    }
}

struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn begin(&mut self, kind: Kind, has_height: bool) {
        // The least byte of each number comes first.
        self.out.push(1);
        self.count(number(kind) as usize + if has_height { 1000 } else { 0 });
    }

    fn count(&mut self, count: usize) {
        self.out.extend((count as u32).to_le_bytes());
    }

    fn numbers(&mut self, numbers: &[f64]) {
        self.out.extend(numbers.iter().flat_map(|number| number.to_le_bytes()));
    }

    fn places(&mut self, places: &[Position]) {
        for at in places {
            let numbers = [at.x, at.y, at.z];
            self.numbers(if at.z.is_nan() { &numbers[..2] } else { &numbers });
        }
    }

    fn line(&mut self, line: &[Position]) {
        self.count(line.len());
        self.places(line);
    }

    fn rings(&mut self, rings: &[Vec<Position>]) {
        self.count(rings.len());
        rings.iter().for_each(|ring| self.line(ring));
    }

    fn shape(&mut self, shape: &Geometry) {
        let has_height = shape.height().is_some();
        self.begin(shape.kind(), has_height);
        match shape {
            Geometry::Nothing(Kind::Point) => self.numbers(&[f64::NAN; 2]),
            Geometry::Nothing(_) => self.count(0),
            Geometry::Point(at) => self.places(&[*at]),
            Geometry::Line(line) => self.line(line),
            Geometry::Polygon(rings) => self.rings(rings),
            Geometry::MultiPoint(places) => {
                self.count(places.len());
                for at in places {
                    self.begin(Kind::Point, !at.z.is_nan());
                    self.places(&[*at]);
                }
            }
            Geometry::MultiLine(lines) => {
                self.count(lines.len());
                for line in lines {
                    self.begin(Kind::Line, has_height);
                    self.line(line);
                }
            }
            Geometry::MultiPolygon(all) => {
                self.count(all.len());
                for rings in all {
                    self.begin(Kind::Polygon, has_height);
                    self.rings(rings);
                }
            }
            Geometry::Collection(all) => {
                self.count(all.len());
                all.iter().for_each(|one| self.shape(one));
            }
            Geometry::Box { west, east, north, south } => self.numbers(&[*west, *east, *north, *south]),
            Geometry::Circle { centre, radius } => {
                self.places(&[*centre]);
                self.numbers(&[*radius]);
            }
        }
    }
}

impl Geometry {
    /// As well-known binary.
    pub fn to_wkb(&self) -> Vec<u8> {
        let mut writer = Writer { out: Vec::new() };
        writer.shape(self);
        writer.out
    }
}

#[cfg(test)]
mod tests {
    use crate::Reading;

    #[test]
    fn shapes_are_written_in_bytes() {
        for (text, bytes) in [
            ("POINT (1 0)", format!("0101000000{}{}", "000000000000f03f", "0".repeat(16))),
            ("BBOX (0, 0, 0, 0)", format!("0112000000{}", "0".repeat(64))),
            ("LINESTRING Z (0 0 0, 0 0 0)", format!("01ea03000002000000{}", "0".repeat(96))),
            ("MULTIPOINT (0 0)", format!("0104000000010000000101000000{}", "0".repeat(32))),
            (
                "MULTIPOLYGON (((0 0, 0 0, 0 0, 0 0)))",
                format!("010600000001000000010300000001000000{}{}", "04000000", "0".repeat(128)),
            ),
        ] {
            let shape = Reading::default().value(&text.into()).unwrap();
            let hex: String = shape.to_wkb().iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(hex, bytes, "{text}");
        }
    }
}
