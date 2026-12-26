//! Figures as an index holds them.
//!
//! First come four bytes that begin alike for figures close to each other,
//! so that those are next to each other among all values of a column. Then,
//! for each part, how many rings it has and how many places each of them,
//! and the places, each as how far it is from the one before.

use super::figure::{Figure, Part, Region};
use super::path::Path;
use super::place::Place;
use super::plane::Plane;
use crate::area::{held, steps};
use crate::point::{in_turns, squeezed};

/// What a part is, in the last two bits of its first number. The others say
/// how many places or rings it has.
const PLACES: u64 = 0;
const LINE: u64 = 1;
const REGION: u64 = 2;

fn put(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

fn take(bytes: &mut &[u8]) -> Option<u64> {
    let mut number = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = bytes.split_first()?;
        *bytes = rest;
        number |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Some(number);
        }
    }
    None
}

/// The place that others are measured from, in steps.
struct Last(u32, u32);

impl Last {
    /// Differences go around the ends, and small ones to either side are
    /// small numbers.
    fn put(&mut self, out: &mut Vec<u8>, plane: Plane, place: Place) {
        let at = steps(plane.hold(place));
        for (last, now) in [(self.0, at.0), (self.1, at.1)] {
            let by = now.wrapping_sub(last) as i32;
            put(out, ((by << 1) ^ (by >> 31)) as u32 as u64);
        }
        *self = Self(at.0, at.1);
    }

    fn take(&mut self, bytes: &mut &[u8], plane: Plane) -> Option<Place> {
        for last in [&mut self.0, &mut self.1] {
            let number = u32::try_from(take(bytes)?).ok()?;
            *last = last.wrapping_add((number >> 1) ^ (number & 1).wrapping_neg());
        }
        Some(plane.place(held(self.0, self.1)))
    }

    /// A list of places, of which each takes two bytes or more.
    fn path(&mut self, bytes: &mut &[u8], plane: Plane, count: u64) -> Option<Path> {
        let count = usize::try_from(count).ok().filter(|count| *count <= bytes.len() / 2)?;
        (0..count).map(|_| self.take(bytes, plane)).collect::<Option<_>>().map(Path::new)
    }
}

impl Figure {
    /// Empty if it has no parts. Circles are left out.
    pub fn to_bytes(&self, plane: Plane) -> Vec<u8> {
        let Some(first) = self.parts().iter().find_map(Part::first) else { return Vec::new() };
        let (y, x) = steps(plane.hold(first));
        let cell = in_turns(y, x) >> 32;
        let mut out = (cell as u32).to_be_bytes().to_vec();
        let mut last = start(cell);
        let mut parts = self.parts().iter().peekable();
        while let Some(part) = parts.next() {
            match part {
                Part::Place(place) => {
                    // Many of them are one part.
                    let mut places = vec![*place];
                    while let Some(Part::Place(place)) = parts.next_if(|part| matches!(part, Part::Place(_)))
                    {
                        places.push(*place);
                    }
                    put(&mut out, (places.len() as u64) << 2 | PLACES);
                    places.into_iter().for_each(|place| last.put(&mut out, plane, place));
                }
                Part::Line(line) => {
                    put(&mut out, (line.places().len() as u64) << 2 | LINE);
                    line.places().iter().for_each(|place| last.put(&mut out, plane, *place));
                }
                Part::Region(region) => {
                    put(&mut out, (region.rings().count() as u64) << 2 | REGION);
                    for ring in region.rings() {
                        put(&mut out, ring.places().len() as u64);
                        ring.places().iter().for_each(|place| last.put(&mut out, plane, *place));
                    }
                }
                Part::Round(_) => {}
            }
        }
        out
    }

    /// `None` if the bytes are no figure.
    pub fn of_bytes(bytes: &[u8], plane: Plane) -> Option<Self> {
        let (cell, mut bytes) = bytes.split_first_chunk::<4>()?;
        let mut last = start(u32::from_be_bytes(*cell).into());
        let mut parts = Vec::new();
        while !bytes.is_empty() {
            let first = take(&mut bytes)?;
            let count = first >> 2;
            match first & 3 {
                PLACES => {
                    let places = last.path(&mut bytes, plane, count)?;
                    parts.extend(places.places()[..count as usize].iter().map(|place| Part::Place(*place)));
                }
                LINE => parts.push(Part::Line(last.path(&mut bytes, plane, count)?)),
                REGION => {
                    let mut ring = || {
                        let count = take(&mut bytes)?;
                        last.path(&mut bytes, plane, count)
                    };
                    let outer = ring()?;
                    let holes = (1..count).map(|_| ring()).collect::<Option<_>>()?;
                    parts.push(Part::Region(Region::new(outer, holes)));
                }
                _ => return None,
            }
        }
        Some(Self::sorted(parts))
    }
}

/// The south-western corner of the cell that comes first.
fn start(cell: u64) -> Last {
    Last(squeezed(cell << 32), squeezed(cell << 31))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Reading;

    #[test]
    fn figures_come_back_as_they_were() {
        for plane in [Plane::Earth, Plane::Flat] {
            for text in [
                "POINT (1 2)",
                "MULTIPOINT (1 2, 5 6, -170 -80)",
                "LINESTRING (1 2, 1 2)",
                "POLYGON ((0 0, 9 0, 9 9, 0 9, 0 0), (1 1, 1 3, 3 3, 3 1, 1 1))",
                "GEOMETRYCOLLECTION (POINT (180 90), LINESTRING (-180 -90, 3 4, 5 6), BBOX (1, 2, 4, 3))",
            ] {
                let figure = Reading::default().value(&text.into()).unwrap().figure(plane);
                let bytes = figure.to_bytes(plane);
                let again = Figure::of_bytes(&bytes, plane).unwrap();
                assert_eq!(format!("{again:?}"), format!("{figure:?}"), "{text}");
                // Whatever the bytes are, there is no panic.
                for end in 0..bytes.len() {
                    let _ = Figure::of_bytes(&bytes[..end], plane);
                    let mut other = bytes.clone();
                    other[end] ^= 0xFF;
                    let _ = Figure::of_bytes(&other, plane);
                }
            }
        }
        let small = Reading::default().value(&"BBOX (2.29, 2.3, 48.86, 48.85)".into()).unwrap();
        assert!(small.figure(Plane::Earth).to_bytes(Plane::Earth).len() < 40);
        assert!(Figure::new(Vec::new()).to_bytes(Plane::Flat).is_empty());
    }
}
