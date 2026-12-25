//! The lists of documents that an index has for each cell of a grid, and
//! what it costs to go through some of them.

use std::io;
use std::ops::{Bound, RangeInclusive};
use std::sync::Arc;

use tantivy::postings::{BlockSegmentPostings, TermInfo};
use tantivy::query::BitSetDocSet;
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, InvertedIndexReader, TERMINATED, Term};
use tantivy_common::{BitSet, HasLen};

/// What things cost, in nanoseconds. Only how they compare matters.
pub(super) mod cost {
    /// To begin a run of words in the dictionary.
    pub const SPAN: u64 = 40_000;
    /// To read a word and begin its documents.
    pub const CELL: u64 = 120;
    /// To take a document from a list.
    pub const DOC: u64 = 5;
    /// To find a document's point and look at it.
    pub const CHECK: u64 = 20;
    /// The same where all of them are looked at, one after another.
    pub const NEXT: u64 = 5;
}

/// Runs of cells to look up, and what that may cost.
pub(super) struct Cells {
    index: Arc<InvertedIndexReader>,
    field: Field,
    spans: Vec<RangeInclusive<u64>>,
    /// Documents there may be. A guess, as many as there are on average.
    pub docs: u32,
    pub cost: u64,
}

impl Cells {
    /// `None` if the index has no cells. The spans are in order.
    pub fn of(
        index: Arc<InvertedIndexReader>,
        field: Field,
        asked: Vec<RangeInclusive<u64>>,
        end: DocId,
    ) -> Option<Self> {
        let words = index.terms();
        let count = words.num_terms() as u64;
        let whole = words.file_slice_for_range(.., None).len() as u64;
        // How many words are read for the cells from one to another. It is
        // read in parts, of some hundred words or more.
        let read = |first: u64, last: u64| {
            let key = |cell: u64| Term::from_field_u64(field, cell).serialized_value_bytes().to_vec();
            let (first, last) = (key(first), key(last));
            let ends = (Bound::Included(&first[..]), Bound::Included(&last[..]));
            (words.file_slice_for_range(ends, None).len() as u64 * count).div_ceil(whole.max(1))
        };
        let mut spans: Vec<RangeInclusive<u64>> = Vec::new();
        for span in asked {
            match spans.last_mut() {
                // It is in the part that is read already.
                Some(last) if read(*last.end(), *span.start()) == read(*last.end(), *last.end()) => {
                    *last = *last.start()..=*span.end();
                }
                _ => spans.push(span),
            }
        }
        let (mut cost, mut cells) = (0, 0);
        for span in &spans {
            let (first, last) = (*span.start(), *span.end());
            let (all, possible) = (read(first, last), last - first + 1);
            cells += all.min(possible);
            // To begin includes the first part.
            cost += cost::SPAN + (all - read(first, first)).min(possible) * cost::CELL;
        }
        let docs = (cells.min(count) * u64::from(end)).div_ceil(count.max(1));
        let docs = docs.min(end.into());
        (count > 0).then(|| Self { index, field, spans, docs: docs as u32, cost: cost + docs * cost::DOC })
    }

    pub fn cost_to_begin(&self) -> u64 {
        self.spans.len() as u64 * cost::SPAN
    }

    /// Shows `see` the cells there are in the runs and between those that
    /// were joined, until it says that this is enough. Tells whether it did
    /// not.
    pub fn each(&self, mut see: impl FnMut(u64, &TermInfo) -> bool) -> io::Result<bool> {
        let key = |cell: u64| Term::from_field_u64(self.field, cell);
        for span in &self.spans {
            let words = self.index.terms().range();
            let words = words.ge(key(*span.start()).serialized_value_bytes());
            let mut words = words.le(key(*span.end()).serialized_value_bytes()).into_stream()?;
            while words.advance() {
                let Ok(cell) = words.key().try_into().map(u64::from_be_bytes) else { continue };
                if !see(cell, words.value()) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub fn docs(&self, cell: &TermInfo) -> io::Result<BlockSegmentPostings> {
        self.index.read_block_postings_from_terminfo(cell, IndexRecordOption::Basic)
    }
}

/// Documents in the order that they are found in.
pub(super) enum Gathered {
    /// One bit for each document there is.
    Set(BitSet),
    /// Some may be here twice.
    List(Vec<DocId>),
}

impl Gathered {
    /// For no more than so many, of all documents up to `end`.
    pub fn with_room(most: u64, end: DocId) -> Self {
        match most > u64::from(end) / 64 {
            true => Self::Set(BitSet::with_max_value(end)),
            false => Self::List(Vec::with_capacity(most as usize)),
        }
    }

    pub fn add(&mut self, docs: &[DocId]) {
        match self {
            Self::Set(set) => {
                for doc in docs {
                    set.insert(*doc);
                }
            }
            Self::List(list) => list.extend_from_slice(docs),
        }
    }

    pub fn sorted(self) -> Sorted {
        match self {
            Self::Set(set) => Sorted::Set(BitSetDocSet::from(set)),
            Self::List(mut docs) => {
                docs.sort_unstable();
                docs.dedup();
                Sorted::List { docs, at: 0 }
            }
        }
    }
}

/// Documents in their order.
pub(super) enum Sorted {
    List { docs: Vec<DocId>, at: usize },
    Set(BitSetDocSet),
}

impl Sorted {
    /// The next one that is not before `first`. Of those before it nobody
    /// asks again.
    pub fn go_on_from(&mut self, first: DocId) -> DocId {
        match self {
            Self::Set(docs) => match docs.doc() {
                doc if doc >= first => doc,
                _ => docs.seek(first),
            },
            Self::List { docs, at } => {
                // Most often it is the next one.
                while docs.get(*at).is_some_and(|doc| *doc < first) {
                    *at += 1;
                    if docs.get(*at + 8).is_some_and(|doc| *doc < first) {
                        *at += docs[*at..].partition_point(|doc| *doc < first);
                    }
                }
                docs.get(*at).copied().unwrap_or(TERMINATED)
            }
        }
    }

    pub fn count(&self) -> u32 {
        match self {
            Self::List { docs, .. } => docs.len() as u32,
            Self::Set(docs) => docs.size_hint(),
        }
    }
}
