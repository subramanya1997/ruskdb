//! How far away the nearest documents are at most, found out by looking at
//! those in the cells around a place.

use ruskdb_geo::{Area, Lies};
use tantivy::postings::TermInfo;
use tantivy::schema::Field;
use tantivy::{DocId, SegmentReader};

use super::Distances;
use super::cells::{Cells, cost};
use super::effort::Effort;
use crate::query::mishap::Mishap;

/// How far around the place it begins, in metres. That is about one cell.
const FIRST: f64 = 1_000.0;

/// How many times as far it looks if there are too few.
const FARTHER: f64 = 4.0;

/// Nothing is farther away.
const HALF_AROUND: f64 = 20_100_000.0;

/// Documents that are looked at in any case, if there are so many.
const ENOUGH: usize = 4096;

/// A distance in metres that at least `k` documents are not farther away
/// than. `None` if that is not found out much faster than by looking at all
/// documents.
pub(crate) fn nearby(
    segment: &SegmentReader,
    cells: Field,
    distances: &Distances,
    k: usize,
    mishap: &Mishap,
) -> tantivy::Result<Option<f64>> {
    let Some(place) = distances.place() else { return Ok(None) };
    let (alive, end) = (segment.alive_bitset(), segment.max_doc());
    let enough = ENOUGH.max(2 * k);
    // To work out every distance takes several times as long.
    let limit = u64::from(end) * cost::NEXT;
    if enough as u64 * cost::CHECK > limit {
        return Ok(None);
    }
    let index = segment.inverted_index(cells)?;
    let mut effort = Effort::new(mishap);
    let (mut spent, mut metres) = (0, FIRST);
    while metres < HALF_AROUND * FARTHER {
        let area = Area::around(place, metres.min(HALF_AROUND));
        let Some(plan) = Cells::of(index.clone(), cells, area.spans(), end) else { break };
        spent += plan.cost_to_begin();
        let mut taken: Vec<TermInfo> = Vec::new();
        let mut most = 0;
        plan.each(|cell, docs| {
            spent += cost::CELL;
            if area.lies(cell, &mut effort).is_ok_and(|lies| lies != Lies::Outside) {
                most += docs.doc_freq as usize;
                taken.push(docs.clone());
            }
            spent < limit && most < enough && !effort.is_over()
        })?;
        if effort.is_over() {
            break;
        }
        if most >= k {
            let mut docs: Vec<DocId> = Vec::with_capacity(most.min(enough));
            for cell in &taken {
                let mut blocks = plan.docs(cell)?;
                while !blocks.docs().is_empty() && docs.len() < enough {
                    let room = enough - docs.len();
                    docs.extend(blocks.docs().iter().take(room));
                    blocks.advance();
                }
            }
            // One with several points is in several cells.
            docs.sort_unstable();
            docs.dedup();
            docs.retain(|doc| alive.is_none_or(|alive| alive.is_alive(*doc)));
            let away = docs.into_iter().filter_map(|doc| distances.of(doc)).collect();
            if let Some(away) = nth(away, k) {
                return Ok(Some(away));
            }
        }
        if spent >= limit {
            break;
        }
        metres *= FARTHER;
    }
    Ok(None)
}

/// The `k`-th of some distances, counted from the least.
pub(crate) fn nth(mut away: Vec<f64>, k: usize) -> Option<f64> {
    let last = k.checked_sub(1).filter(|last| *last < away.len())?;
    Some(*away.select_nth_unstable_by(last, f64::total_cmp).1)
}
