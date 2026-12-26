//! Coarse maps of large shapes, which tell of most places whether they are in
//! one without a look at its edges.
//!
//! What a shape lies in is divided into four, and so is each quarter that an
//! edge goes through, until the map would take too much room. Two bits say of
//! a quarter how it lies to the shape. They come in groups of four. The first
//! group is about the shape as a whole, the second one has the quarters of
//! what it lies in, and after that come those of the first quarter that was
//! divided again, of the second one, and so on.

use super::figure::{Figure, Part, Relation};
use super::plane::Plane;
use super::tree::{Budget, Stopped, Toll};
use crate::area::{Area, Block, Lies, steps};

/// How a quarter lies to the shape.
const OUTSIDE: u64 = 0;
const INSIDE: u64 = 1;
/// It is divided, unless that would have been too much.
const ACROSS: u64 = 2;
const UNKNOWN: u64 = 3;

/// In the first group: the shape is a single region.
const LONE: u64 = 1;

/// The shape has as many bytes at least.
const LEAST: usize = 256;

/// A map takes no more than one of so many bytes of the shape.
const SHARE: usize = 16;

/// How often quarters are divided at most.
const MOST_HALVINGS: usize = 7;

/// Steps that a map may take to draw. It is left out if they are not enough.
const MOST_STEPS: u64 = 1_000_000;

/// Groups to look at for one question. After that the shape itself is faster.
const MOST_GROUPS: usize = 64;

/// Both halves have the line between them, so that nothing is in no quarter.
fn quarters(block: &Block) -> [Block; 4] {
    let Block { south, north, west, east } = *block;
    let (lat, lon) = (south + (north - south) / 2, west + (east - west) / 2);
    let part = |(south, north), (west, east)| Block { south, north, west, east };
    let (low, high, left, right) = ((south, lat), (lat, north), (west, lon), (lon, east));
    [part(low, left), part(low, right), part(high, left), part(high, right)]
}

impl Figure {
    /// A map of a figure that takes so many bytes in an index. Empty if it is
    /// not worth it.
    pub fn sketch(&self, plane: Plane, bytes: usize) -> Vec<u64> {
        let regions = self.parts().iter().filter(|part| matches!(part, Part::Region(_))).count();
        if bytes < LEAST || regions == 0 {
            return Vec::new();
        }
        let is_lone = regions == 1 && self.parts().len() == 1;
        let codes = self.codes(plane, bytes * 8 / SHARE / 2, is_lone, &mut Budget(MOST_STEPS));
        // What is left of the last word says that nothing is known.
        let word = |codes: &[u64]| {
            let whole = codes.iter().copied().chain(std::iter::repeat(UNKNOWN)).take(32);
            whole.enumerate().fold(0, |word, (at, code)| word | code << (2 * at))
        };
        codes.map(|codes| codes.chunks(32).map(word).collect()).unwrap_or_default()
    }

    fn codes(
        &self,
        plane: Plane,
        most: usize,
        is_lone: bool,
        toll: &mut Budget,
    ) -> Result<Vec<u64>, Stopped> {
        let mut codes = vec![if is_lone { LONE } else { 0 }, 0, 0, 0];
        let mut open = quarters(&plane.block(&self.frame())).to_vec();
        for _ in 0..MOST_HALVINGS {
            let mut divided = Vec::new();
            for quarter in &open {
                codes.push(match self.lies_to(&plane.frame(quarter), toll)? {
                    Lies::Outside => OUTSIDE,
                    Lies::Inside => INSIDE,
                    Lies::Across => {
                        divided.extend(quarters(quarter));
                        ACROSS
                    }
                });
            }
            if codes.len() + divided.len() > most {
                break;
            }
            open = divided;
        }
        Ok(codes)
    }
}

/// The map of a shape that lies in `block`.
pub struct Sketch<'a> {
    pub words: &'a [u64],
    pub block: Block,
}

impl Sketch<'_> {
    /// Whether a query with a figure, which is all of an area, finds the
    /// shape. `None` if the map is too coarse to tell.
    pub fn is_found<T: Toll>(
        &self,
        (figure, area): (&Figure, &Area),
        plane: Plane,
        relation: Relation,
        toll: &mut T,
    ) -> Result<Option<bool>, Stopped> {
        let Some(first) = figure.first().map(|place| steps(plane.hold(place))) else { return Ok(None) };
        // Beyond the map the figure may go on.
        let is_on_map = area.blocks().iter().all(|block| self.block.has_all_of(block));
        let mut is_known = is_on_map || relation != Relation::Contains;
        let (mut open, mut next) = (vec![(1, self.block)], 0);
        while let Some((group, block)) = open.get(next).copied() {
            next += 1;
            if next > MOST_GROUPS {
                return Ok(None);
            }
            let codes = self.group(group);
            for (at, quarter) in quarters(&block).iter().enumerate() {
                let code = codes >> (2 * at) & 3;
                let has_first = quarter.has(first.0, first.1);
                if code == OUTSIDE {
                    if relation == Relation::Contains && has_first {
                        return Ok(Some(false));
                    }
                    // The figure may not have a place here either.
                    is_known &= relation != Relation::Contains || !area.meets(quarter);
                    continue;
                }
                toll.pay(1)?;
                let lies = match relation {
                    Relation::Contains if area.meets(quarter) => Lies::Across,
                    Relation::Contains => Lies::Outside,
                    _ => area.lies_to(quarter, toll)?,
                };
                // Unless nothing is known, a place of the shape is here.
                match (relation, lies) {
                    (Relation::Within, _) if code == UNKNOWN => is_known &= lies == Lies::Inside,
                    _ if code == UNKNOWN => is_known &= lies == Lies::Outside,
                    (Relation::Within, Lies::Outside) => return Ok(Some(false)),
                    (Relation::Within, Lies::Inside) | (_, Lies::Outside) => {}
                    (Relation::Intersects | Relation::Disjoint, Lies::Inside) => return Ok(Some(true)),
                    _ if code == ACROSS => open.push((2 + self.divided_before(4 * group + at), *quarter)),
                    (Relation::Contains, _) => {}
                    // All of the quarter is in the shape.
                    _ => {
                        let has_middle = area.look(quarter.middle(), toll)?;
                        if relation == Relation::Within && !has_middle {
                            return Ok(Some(false));
                        }
                        if relation != Relation::Within && (has_first || has_middle) {
                            return Ok(Some(true));
                        }
                        is_known = false;
                    }
                }
            }
        }
        Ok(match relation {
            _ if !is_known => None,
            Relation::Intersects | Relation::Disjoint => Some(false),
            // Of several parts, one has to have all of the other shape.
            Relation::Within => (figure.parts().len() == 1).then_some(true),
            Relation::Contains => (self.group(0) & 3 == LONE).then_some(true),
        })
    }

    /// Those after the last one say that nothing is known.
    fn group(&self, group: usize) -> u64 {
        self.words.get(group / 8).map_or(0xFF, |word| word >> (8 * (group % 8)) & 0xFF)
    }

    /// How many quarters before this one an edge goes through.
    fn divided_before(&self, at: usize) -> usize {
        const EACH: u64 = 0x5555_5555_5555_5555;
        let count = |word: u64| (word >> 1 & !word & EACH).count_ones() as usize;
        let last = self.words[at / 32] & ((1 << (2 * (at % 32))) - 1);
        self.words[..at / 32].iter().map(|word| count(*word)).sum::<usize>() + count(last)
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::super::tree::Free;
    use super::*;
    use crate::Reading;

    fn figure(text: &str, plane: Plane) -> Figure {
        let given = Reading::default().value(&text.into()).unwrap();
        given.settled(plane, false, &mut Free).unwrap().figure(plane)
    }

    /// Whatever a map tells is what the shape itself says, and it tells most.
    #[test]
    fn maps_never_err() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut dice = |from: f64, to: f64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            from + (to - from) * (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let (mut asked, mut told, mut found) = ([0; 3], [0; 3], [0; 3]);
        for round in 0..120 {
            let plane = if round % 2 == 0 { Plane::Earth } else { Plane::Flat };
            // A ring with teeth, and one that goes the same way within it.
            let count = dice(60.0, 400.0) as usize;
            let far: Vec<f64> = (0..count).map(|_| dice(5.6, 6.0)).collect();
            let ring = |size: f64| {
                let at = |n: usize| {
                    let (angle, far) = (n as f64 / count as f64 * TAU, far[n % count] * size);
                    format!("{:.5} {:.5}", far * angle.cos(), far * angle.sin())
                };
                (0..count).chain([0]).map(at).collect::<Vec<_>>().join(", ")
            };
            let document = match round % 3 {
                0 => format!("POLYGON (({}))", ring(1.0)),
                1 => format!("POLYGON (({}), ({}))", ring(1.0), ring(0.5)),
                _ => format!(
                    "GEOMETRYCOLLECTION (POLYGON (({})), LINESTRING (0 0, 9 9), POINT (0 8))",
                    ring(1.0)
                ),
            };
            let document = figure(&document, plane);
            let words = document.sketch(plane, document.to_bytes(plane).len());
            assert!(!words.is_empty());
            let sketch = Sketch { words: &words, block: plane.block(&document.frame()) };
            for turn in 0..84 {
                let (size, from, to) = match turn % 7 {
                    // Some have all of the document in them.
                    4 | 5 => (dice(15.0, 40.0), -12.0, -6.0),
                    _ => (10f64.powf(dice(-2.0, 1.3)), -9.0, 8.0),
                };
                let (x, y) = (dice(from, to), dice(from, to));
                let across =
                    |x: f64, y: f64, wide: f64| format!("BBOX ({x}, {}, {}, {y})", x + wide, y + size);
                let text = match turn % 7 {
                    0 => format!("POINT ({x} {y})"),
                    1 => format!("BBOX ({x}, {}, {}, {y})", x + size, y + size),
                    2 | 4 => format!("POLYGON (({x} {y}, {} {y}, {x} {}, {x} {y}))", x + size, y + size),
                    3 => {
                        format!("MULTILINESTRING (({x} {y}, {} {y}), ({x} {}, {y} {x}))", x + size, y + size)
                    }
                    // Two halves, which have most of it together, and two
                    // things apart from each other.
                    5 => {
                        let (half, gap) = (size / 2.0, dice(-0.1, 0.1));
                        let (one, other) = (across(x, y, half), across(x + half + gap, y, half));
                        format!("GEOMETRYCOLLECTION ({one}, {other})")
                    }
                    _ => {
                        let small = size.min(1.0);
                        let (one, other) = (across(x, y, small), across(y / 2.0, x / 2.0, small));
                        format!("GEOMETRYCOLLECTION ({one}, {other})")
                    }
                };
                let query = figure(&text, plane);
                let area = Area::figure(query.clone(), plane);
                for (n, relation) in
                    [Relation::Intersects, Relation::Within, Relation::Contains].into_iter().enumerate()
                {
                    let is_found = query.finds(&document, relation, &mut Free).unwrap();
                    let by_map = sketch.is_found((&query, &area), plane, relation, &mut Free).unwrap();
                    assert!(
                        by_map.is_none_or(|by_map| by_map == is_found),
                        "{relation:?} {text}: {by_map:?}"
                    );
                    // The corners tell of the others.
                    let (own, other) = (document.frame(), query.frame());
                    let is_unsure = match relation {
                        Relation::Contains => own.has_all_of(&other),
                        Relation::Within => other.has_all_of(&own),
                        _ => own.meets(&other),
                    };
                    asked[n] += usize::from(is_unsure);
                    told[n] += usize::from(is_unsure && by_map.is_some());
                    found[n] += usize::from(by_map == Some(true));
                }
            }
        }
        // Otherwise this has shown nothing.
        assert!(told.iter().all(|told| *told > 500), "{told:?} of {asked:?}");
        assert!(found.iter().all(|found| *found > 200), "{found:?}");
    }

    #[test]
    fn maps_are_small_and_only_for_large_regions() {
        let circle = |count: usize| {
            let at = |n: usize| {
                let angle = (n % count) as f64 / count as f64 * TAU;
                format!("{} {}", 20.0 * angle.cos(), 20.0 * angle.sin())
            };
            (0..=count).map(at).collect::<Vec<_>>().join(", ")
        };
        let map = |text: String| {
            let figure = figure(&text, Plane::Earth);
            let bytes = figure.to_bytes(Plane::Earth).len();
            (bytes, figure.sketch(Plane::Earth, bytes).len() * 8)
        };
        assert_eq!(map(format!("LINESTRING ({})", circle(1000))).1, 0);
        assert_eq!(map(format!("POLYGON (({}))", circle(12))).1, 0);
        for count in [100, 1000, 100_000] {
            let (bytes, map) = map(format!("POLYGON (({}))", circle(count)));
            assert!(map > 0 && map <= bytes / SHARE + 8 && map < 6000, "{count}: {bytes} {map}");
        }
    }
}
