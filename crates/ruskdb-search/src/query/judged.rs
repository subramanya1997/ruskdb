//! Queries that no index helps with: something decides about one document
//! after the other.

use std::cell::{Cell, RefCell};

use tantivy::fastfield::AliveBitSet;
use tantivy::query::{ConstScorer, Explanation, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED};

use super::constant::no_match;

/// What running a script on a document costs, compared to finding the
/// document in a list.
pub(super) const COST: u64 = 1000;

/// Makes something that decides about the documents of a segment.
pub(super) trait Judging: Send + Sync + 'static {
    type Judge: Judge;
    fn on(&self, segment: &SegmentReader) -> Self::Judge;
}

pub(super) trait Judge: Send + 'static {
    fn accepts(&mut self, doc: DocId) -> bool;
    /// Whether nobody wants to know about more documents.
    fn is_over(&self) -> bool;
}

pub(super) struct JudgedWeight<J>(pub J);

impl<J: Judging> Weight for JudgedWeight<J> {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(ConstScorer::new(Matches::new(self.0.on(segment), segment), boost)))
    }

    fn scorer_danger(
        &self,
        segment: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let mut matches = Matches::new(self.0.on(segment), segment);
        let found = matches.seek_danger(target);
        Ok((found, Box::new(ConstScorer::new(matches, boost))))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        match Matches::new(self.0.on(segment), segment).seek_danger(doc) {
            SeekDangerResult::Found => Ok(Explanation::new("accepted by itself", 1.0)),
            SeekDangerResult::SeekLowerBound(_) => Err(no_match(doc)),
        }
    }
}

/// Looks at no document before it has to. Among other clauses it is asked
/// last, about what all of them have found: people rely on it not to
/// see the documents that another clause excludes.
struct Matches<J> {
    judge: RefCell<J>,
    alive: Option<AliveBitSet>,
    /// Documents before this one are of no interest any more.
    at: Cell<DocId>,
    /// Whether that one is known to match.
    is_match: Cell<bool>,
    end: DocId,
}

impl<J: Judge> Matches<J> {
    fn new(judge: J, segment: &SegmentReader) -> Self {
        Self {
            judge: RefCell::new(judge),
            alive: segment.alive_bitset().cloned(),
            at: Cell::new(0),
            is_match: Cell::new(false),
            end: segment.max_doc(),
        }
    }

    fn has(&self, doc: DocId) -> bool {
        self.alive.as_ref().is_none_or(|alive| alive.is_alive(doc)) && self.judge.borrow_mut().accepts(doc)
    }

    fn go_to(&self, doc: DocId, is_match: bool) {
        self.at.set(doc);
        self.is_match.set(is_match);
    }

    /// Finds the next match, unless it is there.
    fn settle(&self) -> DocId {
        while !self.is_match.get() {
            let doc = self.at.get();
            if doc >= self.end || self.judge.borrow().is_over() {
                self.go_to(TERMINATED, true);
            } else if self.has(doc) {
                self.go_to(doc, true);
            } else {
                self.go_to(doc + 1, false);
            }
        }
        self.at.get()
    }
}

impl<J: Judge> DocSet for Matches<J> {
    fn advance(&mut self) -> DocId {
        let doc = self.settle();
        if doc != TERMINATED {
            self.go_to(doc + 1, false);
        }
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.at.get() < target {
            self.go_to(target, target >= TERMINATED);
        }
        self.settle()
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        let at = self.at.get();
        if self.is_match.get() && at >= target {
            return match at == target && target != TERMINATED {
                true => SeekDangerResult::Found,
                false => SeekDangerResult::SeekLowerBound(at),
            };
        }
        if target >= self.end || self.judge.borrow().is_over() {
            self.go_to(TERMINATED, true);
            return SeekDangerResult::SeekLowerBound(TERMINATED);
        }
        // It may have been asked about documents up to here, and said no.
        if at <= target && self.has(target) {
            self.go_to(target, true);
            return SeekDangerResult::Found;
        }
        self.go_to(at.max(target + 1), false);
        SeekDangerResult::SeekLowerBound(self.at.get())
    }

    fn doc(&self) -> DocId {
        self.settle()
    }

    fn size_hint(&self) -> u32 {
        self.end
    }

    fn cost(&self) -> u64 {
        u64::from(self.end) * COST
    }
}
