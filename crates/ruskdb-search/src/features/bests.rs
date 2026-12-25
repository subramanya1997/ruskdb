//! The best weight in each block of the documents that have a token.
//!
//! It is found out when somebody first looks for the best hits with the
//! token, which takes about as long as scoring its documents once, and kept
//! in memory from then on: a segment never changes.

use std::sync::{Arc, LazyLock};

use ruskdb_common::Result;
use ruskdb_split::features::{Weighed, WeightsFile, rank_of};
use tantivy::index::SegmentId;
use tantivy::postings::TermInfo;
use tantivy::{DocId, SegmentReader, Term};

/// Memory for what is known about tokens.
const MAX_BYTES: u64 = 64 << 20;

static KNOWN: LazyLock<moka::sync::Cache<(SegmentId, Term), Arc<Bests>>> = LazyLock::new(|| {
    let bytes = |_: &(SegmentId, Term), bests: &Arc<Bests>| (200 + bests.blocks.len() * 8) as u32;
    moka::sync::Cache::builder().max_capacity(MAX_BYTES).weigher(bytes).build()
});

/// What is known about the weights of a token in a segment.
#[derive(Debug, Default)]
pub(super) struct Bests {
    /// The last document of each block, and the best of its weights.
    blocks: Box<[(DocId, f32)]>,
    /// The sum of the [ranks](rank_of) of all weights, and how many there
    /// are.
    pub ranks: u64,
    pub count: u64,
}

impl Bests {
    pub fn of(
        segment: &SegmentReader,
        file: &WeightsFile,
        term: &Term,
        place: &TermInfo,
    ) -> Result<Arc<Self>> {
        let key = (segment.segment_id(), term.clone());
        if let Some(known) = KNOWN.get(&key) {
            return Ok(known);
        }
        let mut weighed = Weighed::open(segment, term.field(), file, place)?;
        let mut blocks = Vec::with_capacity(place.doc_freq as usize / 128 + 1);
        let (mut ranks, mut count) = (0, 0);
        while let (docs @ [.., last], weights) = weighed.block() {
            blocks.push((*last, weights.iter().fold(0.0, |best: f32, weight| best.max(*weight))));
            ranks += weights.iter().map(|weight| u64::from(rank_of(*weight))).sum::<u64>();
            count += docs.len() as u64;
            weighed.advance();
        }
        let found = Arc::new(Self { blocks: blocks.into(), ranks, count });
        KNOWN.insert(key, found.clone());
        Ok(found)
    }

    /// From the block `at` on, the first one that may have documents from
    /// `target` on.
    pub fn block_of(&self, target: DocId, mut at: usize) -> usize {
        // Most of the time it is this one or the next.
        while self.blocks.get(at).is_some_and(|(last, _)| *last < target) {
            at += 1;
            if at.is_multiple_of(8) {
                return at
                    + self.blocks[at.min(self.blocks.len())..].partition_point(|(last, _)| *last < target);
            }
        }
        at
    }

    /// The first document from `target` on may be this one, or a later one.
    /// `None` if there is none.
    pub fn next(&self, target: DocId, block: usize) -> Option<DocId> {
        self.blocks.get(block)?;
        let after = block.checked_sub(1).map_or(0, |before| self.blocks[before].0 + 1);
        Some(after.max(target))
    }

    /// The best weight of any document before `end` from this block on.
    pub fn best(&self, block: usize, end: DocId) -> Option<f32> {
        self.next(0, block).filter(|first| *first < end)?;
        let mut best = 0.0f32;
        for (last, weight) in &self.blocks[block..] {
            best = best.max(*weight);
            if last + 1 >= end {
                break;
            }
        }
        Some(best)
    }
}
