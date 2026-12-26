//! Adding up what each token contributes to the scores of documents.

use ruskdb_split::features::{Weighed, WeightsFile};
use tantivy::postings::TermInfo;
use tantivy::query::Scorer;
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};

use std::sync::Arc;

use super::bests::Bests;
use super::{Feature, Function, in_tantivy};
use crate::query::mishap::Mishap;
use crate::turn::Pace;

/// Documents in a window.
const WINDOW: usize = 4096;
/// Those looked at first by who asks for documents here and there.
const FIRST: u32 = 128;
/// How much more a sum may come to if its parts are added in another order.
const ROUNDING: f64 = 1.0 + 1e-12;

/// Some documents side by side, and what they have got so far.
pub(super) struct Window {
    base: DocId,
    marks: [u64; WINDOW / 64],
    sums: [f64; WINDOW],
}

impl Window {
    fn boxed() -> Box<Self> {
        Box::new(Self { base: 0, marks: [0; WINDOW / 64], sums: [0.0; WINDOW] })
    }

    fn clear(&mut self, base: DocId) {
        for (word, sums) in self.marks.iter_mut().zip(self.sums.as_chunks_mut::<64>().0) {
            if std::mem::take(word) != 0 {
                sums.fill(0.0);
            }
        }
        self.base = base;
    }

    fn mark(&mut self, docs: &[DocId]) {
        for doc in docs {
            let at = (doc - self.base) as usize % WINDOW;
            self.marks[at / 64] |= 1 << (at % 64);
        }
    }

    fn add(&mut self, docs: &[DocId], scores: &[f32]) {
        for (doc, score) in docs.iter().zip(scores) {
            let at = (doc - self.base) as usize % WINDOW;
            self.sums[at] += f64::from(*score);
        }
    }

    fn sum(&self, doc: DocId) -> f64 {
        self.sums[(doc - self.base) as usize % WINDOW]
    }

    /// How many documents have been found.
    pub fn len(&self) -> u32 {
        self.marks.iter().map(|word| word.count_ones()).sum()
    }

    /// Those that have been found, in their order.
    pub fn docs(&self) -> impl Iterator<Item = DocId> + '_ {
        (self.base..).step_by(64).zip(self.marks).flat_map(|(first, mut word)| {
            std::iter::from_fn(move || {
                let bit = word.trailing_zeros();
                word &= word.wrapping_sub(1);
                (bit < 64).then_some(first + bit)
            })
        })
    }

    pub fn score(&self, doc: DocId) -> Score {
        self.sum(doc) as f32
    }

    /// The first document found from `target` on.
    fn first(&self, target: DocId) -> Option<DocId> {
        let from = target.saturating_sub(self.base) as usize;
        let mut word = from / 64;
        let mut bits = self.marks.get(word)? & (u64::MAX << (from % 64));
        while bits == 0 {
            word += 1;
            bits = *self.marks.get(word)?;
        }
        Some(self.base + (word * 64) as u32 + bits.trailing_zeros())
    }
}

/// A token on the way through the documents that have it.
pub(super) struct Cursor {
    weighed: Weighed,
    /// The place in the block of the first document not accounted for.
    at: usize,
    factor: f32,
    function: Function,
    scored: bool,
    place: TermInfo,
    bests: Arc<Bests>,
    /// The block of `bests` it has come to.
    block: usize,
}

impl Cursor {
    pub fn open(
        segment: &SegmentReader,
        file: &WeightsFile,
        place: &TermInfo,
        feature: &Feature,
        factor: f32,
        scored: bool,
    ) -> tantivy::Result<Self> {
        Ok(Self {
            weighed: Weighed::open(segment, feature.term.field(), file, place).map_err(in_tantivy)?,
            at: 0,
            factor,
            function: feature.function,
            scored,
            place: place.clone(),
            bests: Arc::default(),
            block: 0,
        })
    }

    /// The first document not accounted for.
    fn doc(&self) -> DocId {
        self.weighed.docs().get(self.at).copied().unwrap_or(TERMINATED)
    }

    fn seek(&mut self, target: DocId) {
        if self.doc() < target {
            self.at = self.weighed.seek(target);
        }
    }

    /// Accounts for all documents before `end` that are in the window.
    fn add_up(&mut self, window: &mut Window, end: DocId) {
        let mut scores = [0.0; 128];
        loop {
            let docs = self.weighed.docs();
            let Some(last) = docs.last() else { return };
            let to = if *last < end { docs.len() } else { docs.partition_point(|doc| *doc < end) };
            let from = self.at.min(to);
            let block_ends = to == docs.len();
            if !self.scored {
                window.mark(&docs[from..to]);
            } else if from < to {
                let (docs, weights) = self.weighed.block();
                let (docs, weights) = (&docs[from..to], &weights[from..to]);
                self.function.score(self.factor, weights, &mut scores[..docs.len()]);
                window.mark(docs);
                window.add(docs, &scores);
            }
            if !block_ends {
                self.at = to;
                return;
            }
            self.weighed.advance();
            self.at = 0;
        }
    }

    /// The weight in a document, if it has the token.
    fn weight_in(&mut self, doc: DocId) -> Option<f32> {
        self.seek(doc);
        (self.doc() == doc).then(|| self.weighed.block().1[self.at])
    }

    fn score_in(&mut self, doc: DocId) -> Option<f32> {
        self.weight_in(doc).map(|weight| self.function.one(self.factor, weight))
    }

    /// The best score a document before `end` can get of it.
    fn bound(&self, end: DocId) -> Option<f32> {
        let best = self.bests.best(self.block, end)?;
        Some(self.function.one(self.factor, best))
    }
}

/// The tokens of a query in a segment.
#[derive(Default)]
pub(super) struct Cursors {
    all: Vec<Cursor>,
    mishap: Mishap,
}

impl Cursors {
    pub fn new(all: Vec<Cursor>, mishap: Mishap) -> Self {
        Self { all, mishap }
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    /// Finds out what [`best`](Self::best) has to know. `features` are those
    /// of the query, some of which the segment may not have.
    pub fn know_bests(&mut self, segment: &SegmentReader, features: &[Feature]) -> tantivy::Result<()> {
        let Some(first) = features.first().filter(|_| !self.is_empty()) else { return Ok(()) };
        let file = WeightsFile::open(segment, first.term.field()).map_err(in_tantivy)?;
        let Some(file) = file else { return Ok(()) };
        let mut pace = Pace::new();
        let mut left = self.all.iter_mut();
        for feature in features {
            let Some(place) = crate::term::term_info(segment, &feature.term)? else { continue };
            let Some(cursor) = left.next() else { break };
            cursor.bests = Bests::of(segment, &file, &feature.term, &place).map_err(in_tantivy)?;
            pace.step(&self.mishap);
        }
        Ok(())
    }

    /// The first document that is not accounted for.
    fn next(&self) -> DocId {
        self.all.iter().map(Cursor::doc).min().unwrap_or(TERMINATED)
    }

    /// The weight that the first token has in a document.
    pub fn weight_in(&mut self, doc: DocId) -> Option<f32> {
        self.all.first_mut()?.weight_in(doc)
    }

    /// Goes through all documents that have a token.
    pub fn each_window(&mut self, mut look: impl FnMut(&Window)) {
        let mut window = Window::boxed();
        let mut pace = Pace::new();
        loop {
            let base = self.next();
            pace.step(&self.mishap);
            if base == TERMINATED || self.mishap.is_set() {
                return;
            }
            window.clear(base);
            let end = base.saturating_add(WINDOW as u32);
            self.all.iter_mut().for_each(|cursor| cursor.add_up(&mut window, end));
            look(&window);
        }
    }

    /// Tells `callback` of documents that score more than the least score it
    /// wants, which is what it returns. Others may be left out.
    pub fn best(&mut self, mut least: Score, callback: &mut dyn FnMut(DocId, Score) -> Score) {
        let mut window = Window::boxed();
        let mut pace = Pace::new();
        let mut from = 0;
        // Tokens with what they can add to a score in a window, and to all of
        // those before them.
        let mut order: Vec<(usize, f32, f64)> = Vec::with_capacity(self.all.len());
        loop {
            pace.step(&self.mishap);
            if self.mishap.is_set() {
                return;
            }
            let mut base = None;
            for cursor in &mut self.all {
                cursor.block = cursor.bests.block_of(from, cursor.block);
                let next = cursor.bests.next(from, cursor.block);
                base = base.into_iter().chain(next).min();
            }
            let Some(base) = base else { return };
            let end = base.saturating_add(WINDOW as u32);
            from = end;
            order.clear();
            let bounds = self.all.iter().enumerate();
            order.extend(bounds.filter_map(|(number, cursor)| Some((number, cursor.bound(end)?, 0.0))));
            order.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
            let mut sum = 0.0;
            for (_, bound, up_to) in &mut order {
                sum += f64::from(*bound);
                *up_to = sum * ROUNDING;
            }
            // The first of them do not get anybody over the least score, not
            // even together. They only count for who has something else.
            let few = order.partition_point(|(_, _, up_to)| *up_to as f32 <= least);
            if few == order.len() {
                continue;
            }
            window.clear(base);
            for (number, ..) in &order[few..] {
                let cursor = &mut self.all[*number];
                cursor.seek(base);
                cursor.add_up(&mut window, end);
            }
            let rest = &order[..few];
            for doc in window.docs() {
                let mut sum = window.sum(doc);
                let can_reach = |sum: f64, up_to: f64| (sum + up_to) * ROUNDING;
                let left = rest.iter().rev().try_for_each(|(number, _, up_to)| {
                    if can_reach(sum, *up_to) as f32 <= least {
                        return None;
                    }
                    sum += self.all[*number].score_in(doc).map_or(0.0, f64::from);
                    Some(())
                });
                if left.is_some() && sum as f32 > least {
                    least = callback(doc, sum as f32);
                }
            }
        }
    }
}

/// The documents one after the other, for who combines them with others.
pub(super) struct SumScorer {
    cursors: Cursors,
    window: Box<Window>,
    /// Where the documents end that the window is about.
    end: DocId,
    /// How many it is to be about the next time.
    size: u32,
    doc: DocId,
    pace: Pace,
}

impl SumScorer {
    pub fn new(cursors: Cursors) -> Self {
        let window = Window::boxed();
        let mut scorer = Self { cursors, window, end: 0, size: FIRST, doc: 0, pace: Pace::new() };
        scorer.go_to(0);
        scorer
    }

    fn go_to(&mut self, target: DocId) -> DocId {
        if target < self.end
            && let Some(doc) = self.window.first(target)
        {
            self.doc = doc;
            return doc;
        }
        // Who comes to the end of a window has read all of it. Who leaps over
        // the next one is not after most documents.
        self.size = if target <= self.end { (self.size * 2).min(WINDOW as u32) } else { FIRST };
        self.pace.step(&self.cursors.mishap);
        let target = target.max(self.end);
        self.cursors.all.iter_mut().for_each(|cursor| cursor.seek(target));
        let base = self.cursors.next();
        if base == TERMINATED || self.cursors.mishap.is_set() {
            self.end = TERMINATED;
            self.window.clear(TERMINATED);
            self.doc = TERMINATED;
            return TERMINATED;
        }
        self.window.clear(base);
        self.end = base.saturating_add(self.size);
        for cursor in &mut self.cursors.all {
            cursor.add_up(&mut self.window, self.end);
        }
        self.doc = base;
        base
    }
}

impl DocSet for SumScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED { TERMINATED } else { self.go_to(self.doc + 1) }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target <= self.doc { self.doc } else { self.go_to(target) }
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        let docs = self.cursors.all.iter().map(|cursor| cursor.place.doc_freq);
        docs.fold(0, u32::saturating_add)
    }

    fn cost(&self) -> u64 {
        self.cursors.all.iter().map(|cursor| u64::from(cursor.place.doc_freq)).sum()
    }
}

impl Scorer for SumScorer {
    fn score(&mut self) -> Score {
        if self.doc == TERMINATED { 0.0 } else { self.window.score(self.doc) }
    }
}
