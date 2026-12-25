//! Cells of many sizes, by which an index finds shapes.
//!
//! A document is listed under the few cells that have all of its shape. They
//! are some times as large as the shape is, so that most are in one cell and
//! none is in many. Cells within each other have numbers next to each other:
//! what lies in a cell has numbers on both sides of its own.

use std::ops::RangeInclusive;

use super::figure::Figure;
use super::plane::Plane;
use crate::area::{Area, Block, steps};
use crate::point::{CELL_BITS, in_turns};

/// How often sides are halved from one size to the next.
const HALVINGS: u32 = 2;

/// How many times as high and as wide as a shape its cells are at least.
const ROOM: u64 = 4;

/// The number of a cell whose sides have been halved so often. Before that it
/// is counted among those of its size.
fn number(cell: u64, halved: u32) -> u64 {
    (cell << 1 | 1) << (2 * (CELL_BITS - halved))
}

/// How often the sides of cells are halved, the largest cells first.
fn sizes() -> impl Iterator<Item = u32> {
    (0..=CELL_BITS / HALVINGS).map(|size| size * HALVINGS)
}

/// Those that have the smallest cell with this number, and that one too.
fn around(smallest: u64) -> impl Iterator<Item = u64> {
    sizes().map(move |halved| number(smallest >> (2 * (CELL_BITS - halved)), halved))
}

impl Figure {
    /// The cells that a document with this figure is listed under, in order.
    pub fn cells(&self, plane: Plane) -> Vec<u64> {
        let mut cells = Vec::new();
        for frame in self.frames() {
            let Block { south, north, west, east } = plane.block(&frame);
            let least = (u64::from((north - south).max(east - west)) + 1) * ROOM;
            let halved = sizes().filter(|halved| 1 << (32 - halved) >= least).last().unwrap_or(0);
            let at = |step: u32| (u64::from(step) >> (32 - halved)) as u32;
            for y in at(south)..=at(north) {
                cells.extend((at(west)..=at(east)).map(|x| number(in_turns(y, x), halved)));
            }
        }
        cells.sort_unstable();
        cells.dedup();
        cells
    }
}

impl Area {
    /// Runs of the cells that have a place in common with it, in order, and
    /// of some that come close to it.
    pub fn shape_cells(&self) -> Vec<RangeInclusive<u64>> {
        let mut runs = Vec::new();
        for span in self.spans() {
            let (first, last) = (*span.start(), *span.end());
            runs.push((number(first, CELL_BITS), number(last, CELL_BITS)));
            // What is larger than the run is around one of its ends.
            runs.extend([first, last].into_iter().flat_map(around).map(|cell| (cell, cell)));
        }
        runs.sort_unstable();
        let mut joined: Vec<(u64, u64)> = Vec::new();
        for (first, last) in runs {
            match joined.last_mut() {
                Some((_, end)) if first <= *end => *end = last.max(*end),
                _ => joined.push((first, last)),
            }
        }
        joined.into_iter().map(|(first, last)| first..=last).collect()
    }
}

/// The cells that have a place, which is given as an index holds it.
pub fn shape_cells_around(held: i64) -> Vec<u64> {
    let (y, x) = steps(held);
    around(in_turns(y, x) >> (2 * (32 - CELL_BITS))).collect()
}

#[cfg(test)]
mod tests {
    use super::super::tree::Free;
    use super::*;
    use crate::{Point, Reading};

    fn figure(text: &str, plane: Plane) -> Figure {
        let given = Reading::default().value(&text.into()).unwrap();
        given.settled(plane, false, &mut Free).unwrap().figure(plane)
    }

    #[test]
    fn shapes_are_in_few_cells() {
        for (text, most) in [
            ("POINT (13.4 52.5)", 1),
            ("LINESTRING (13.4 52.5, 13.4001 52.5001)", 1),
            // Across the edges of the largest cells.
            ("POLYGON ((-0.001 -0.001, 0.001 -0.001, 0.001 0.001, -0.001 0.001, -0.001 -0.001))", 4),
            ("BBOX (-180, 180, 90, -90)", 1),
            // Far from each other.
            ("MULTIPOINT (0.1 0.1, 100.1 0.1, 0.1 80.1, -100.1 -80.1)", 4),
        ] {
            for plane in [Plane::Earth, Plane::Flat] {
                let cells = figure(text, plane).cells(plane);
                assert!((1..=most).contains(&cells.len()), "{text} {plane:?}: {cells:?}");
            }
        }
    }

    /// Whatever has a place in common is found, and what is far away is not.
    #[test]
    fn cells_have_what_meets() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut dice = |from: f64, to: f64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            from + (to - from) * (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let (mut met, mut left_out) = (0, 0);
        for round in 0..4000 {
            let plane = if round % 2 == 0 { Plane::Earth } else { Plane::Flat };
            let mut area = |size: f64| {
                let (x, y) = (dice(-5.0, 5.0), dice(-5.0, 5.0));
                let (w, h) = (10f64.powf(dice(-4.0, size)), 10f64.powf(dice(-4.0, size)));
                figure(&format!("BBOX ({x}, {}, {}, {y})", x + w, y + h), plane)
            };
            let (document, asked) = (area(1.5), area(1.8));
            let runs = Area::figure(asked.clone(), plane).shape_cells();
            assert!(runs.is_sorted_by(|a, b| a.end() < b.start()));
            let is_found = document.cells(plane).iter().any(|cell| runs.iter().any(|run| run.contains(cell)));
            if document.frame().meets(&asked.frame()) {
                met += 1;
                assert!(is_found, "{document:?} {asked:?}");
            }
            left_out += usize::from(!is_found);
            if document.frame().has(asked.frame().low) {
                let around = shape_cells_around(plane.hold(asked.frame().low));
                assert!(document.cells(plane).iter().any(|cell| around.contains(cell)));
            }
        }
        assert!(met > 150 && left_out > 1000, "{met} {left_out}");
        // The smallest ones are those of points.
        let held = Point::new(52.5, 13.4).held();
        assert_eq!(shape_cells_around(held).last(), Some(&(Point::cell(held) << 1 | 1)));
    }
}
