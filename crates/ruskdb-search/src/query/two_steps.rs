//! Queries that run a script to find out whether a document matches.
//!
//! People rely on it that a script sees no document that another clause
//! leaves out: one clause says that a field exists, and the script reads it.
//! So these match in two steps. The first finds documents that may match and
//! runs no script. The second is about one of them at a time, and only taken
//! when everybody else has agreed to it.

use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::binary_heap::PeekMut;

use tantivy::fastfield::AliveBitSet;
use tantivy::query::{ConstScorer, Explanation, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED};

use super::constant::no_match;

/// What running a script on a document costs, compared to finding the
/// document in a list.
pub(super) const COST: u64 = 1000;

pub(crate) trait TwoSteps: Send + 'static {
    /// Goes to the first document from `target` on that may match, unless it
    /// is at one already. Targets do not decrease.
    fn propose(&mut self, target: DocId) -> DocId;
    /// Told when others say from now on which documents to look at. To look
    /// for the next match is of no use then.
    fn follow(&mut self) {}
    /// Whether the document it is at matches. Asked once at most.
    fn confirm(&mut self) -> bool;
    /// The score of that document, once it is confirmed.
    fn score(&mut self) -> Score;
    fn size_hint(&self) -> u32;
    fn cost(&self) -> u64;
}

type Boxed = Box<dyn TwoSteps>;

impl TwoSteps for Boxed {
    fn propose(&mut self, target: DocId) -> DocId {
        (**self).propose(target)
    }

    fn follow(&mut self) {
        (**self).follow();
    }

    fn confirm(&mut self) -> bool {
        (**self).confirm()
    }

    fn score(&mut self) -> Score {
        (**self).score()
    }

    fn size_hint(&self) -> u32 {
        (**self).size_hint()
    }

    fn cost(&self) -> u64 {
        (**self).cost()
    }
}

/// The steps of a clause that others are made of.
pub(super) trait Clause: TwoSteps + Sized {
    fn of(scorer: Box<dyn Scorer>) -> Self;
}

/// Of one that may run a script.
impl Clause for Boxed {
    fn of(scorer: Box<dyn Scorer>) -> Self {
        match scorer.downcast::<InSteps<Boxed>>() {
            Ok(scorer) => scorer.steps.into_inner(),
            Err(scorer) => Box::new(Plain::of(scorer)),
        }
    }
}

/// Of one that runs none.
pub(super) struct Plain {
    scorer: Box<dyn Scorer>,
    at: DocId,
    /// Whether that one is known to match. If not, the scorer may only be
    /// asked whether some document does.
    is_match: bool,
    /// Whether others say which documents to look at. A scorer gets either
    /// all its documents from it or questions about some, but no mixture:
    /// that of a range reads many ahead for the first, and forgets them with
    /// the second.
    follows: bool,
}

impl Clause for Plain {
    fn of(scorer: Box<dyn Scorer>) -> Self {
        let at = scorer.doc();
        Self { scorer, at, is_match: true, follows: false }
    }
}

impl Plain {
    fn look_at(&mut self, doc: DocId) {
        (self.at, self.is_match) = match self.scorer.seek_danger(doc) {
            SeekDangerResult::Found => (doc, true),
            SeekDangerResult::SeekLowerBound(next) => (next, next == TERMINATED),
        };
    }
}

impl TwoSteps for Plain {
    fn propose(&mut self, target: DocId) -> DocId {
        if self.at < target {
            if self.follows {
                self.look_at(target);
            } else if self.at + 1 == target {
                self.at = self.scorer.advance();
            } else {
                self.at = self.scorer.seek(target);
            }
        }
        self.at
    }

    fn follow(&mut self) {
        self.follows = true;
    }

    fn confirm(&mut self) -> bool {
        let doc = self.at;
        if !self.is_match {
            self.look_at(doc);
        }
        self.at == doc && self.is_match
    }

    fn score(&mut self) -> Score {
        self.scorer.score()
    }

    fn size_hint(&self) -> u32 {
        self.scorer.size_hint()
    }

    fn cost(&self) -> u64 {
        self.scorer.cost()
    }
}

/// A scorer that takes both steps. Being asked where it is, it may have to
/// run a script, so it does no more than it has to.
pub(super) struct InSteps<S> {
    steps: RefCell<S>,
    /// Nobody wants to hear what a script has to say about deleted ones.
    alive: Option<AliveBitSet>,
    /// Documents before this one are of no interest any more.
    at: Cell<DocId>,
    /// Whether that one is known to match.
    is_match: Cell<bool>,
    follows: bool,
}

impl<S: TwoSteps> InSteps<S> {
    fn new(steps: S, segment: &SegmentReader) -> Self {
        let alive = segment.alive_bitset().cloned();
        let (at, is_match) = (Cell::new(0), Cell::new(false));
        Self { steps: RefCell::new(steps), alive, at, is_match, follows: false }
    }

    fn confirms(&self, steps: &mut S, doc: DocId) -> bool {
        self.alive.as_ref().is_none_or(|alive| alive.is_alive(doc)) && steps.confirm()
    }

    fn go_to(&self, doc: DocId, is_match: bool) {
        self.at.set(doc);
        self.is_match.set(is_match);
    }

    /// Finds the next match, unless it is there.
    fn settle(&self) -> DocId {
        while !self.is_match.get() {
            let mut steps = self.steps.borrow_mut();
            let doc = steps.propose(self.at.get());
            let is_match = doc == TERMINATED || self.confirms(&mut steps, doc);
            self.go_to(if is_match { doc } else { doc + 1 }, is_match);
        }
        self.at.get()
    }
}

impl<S: TwoSteps> DocSet for InSteps<S> {
    fn advance(&mut self) -> DocId {
        let doc = self.settle();
        if doc != TERMINATED {
            self.go_to(doc + 1, false);
        }
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.at.get() < target {
            self.go_to(target, false);
        }
        self.settle()
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if !self.follows {
            self.follows = true;
            self.steps.get_mut().follow();
        }
        // It may have been asked about documents up to here, and said no.
        if self.at.get() < target || (self.at.get() == target && !self.is_match.get()) {
            let steps = &mut *self.steps.borrow_mut();
            let doc = steps.propose(target);
            let is_match = doc == TERMINATED || (doc == target && self.confirms(steps, doc));
            self.go_to(if is_match { doc } else { doc.max(target + 1) }, is_match);
        }
        match self.at.get() {
            at if at == target && target != TERMINATED => SeekDangerResult::Found,
            at => SeekDangerResult::SeekLowerBound(at),
        }
    }

    fn doc(&self) -> DocId {
        self.settle()
    }

    fn size_hint(&self) -> u32 {
        self.steps.borrow().size_hint()
    }

    fn cost(&self) -> u64 {
        self.steps.borrow().cost()
    }
}

impl<S: TwoSteps> Scorer for InSteps<S> {
    fn score(&mut self) -> Score {
        self.settle();
        self.steps.get_mut().score()
    }
}

/// What makes such scorers.
pub(super) trait Stepping: Send + Sync + 'static {
    type Steps<C: Clause>: TwoSteps;

    /// Whether a script has a say in what matches. If not, nobody has to
    /// know about the steps.
    fn asks_script(&self) -> bool;

    fn on<C: Clause>(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Self::Steps<C>>;

    /// Why the document matches that `steps` have confirmed.
    fn explain<C: Clause>(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        steps: Self::Steps<C>,
    ) -> tantivy::Result<Explanation>;
}

pub(super) struct SteppingWeight<W>(pub W);

impl<W: Stepping> SteppingWeight<W> {
    fn asking(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<InSteps<Boxed>> {
        Ok(InSteps::new(Box::new(self.0.on::<Boxed>(segment, boost)?), segment))
    }
}

impl<W: Stepping> Weight for SteppingWeight<W> {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.0.asks_script() {
            true => Box::new(self.asking(segment, boost)?),
            false => Box::new(InSteps::new(self.0.on::<Plain>(segment, boost)?, segment)),
        })
    }

    fn scorer_danger(
        &self,
        segment: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let mut scorer = self.asking(segment, boost)?;
        Ok((scorer.seek_danger(target), Box::new(scorer)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut steps = self.0.on::<Boxed>(segment, 1.0)?;
        if steps.propose(doc) != doc || !steps.confirm() {
            return Err(no_match(doc));
        }
        self.0.explain(segment, doc, steps)
    }
}

/// The same documents, all with one score.
pub(super) fn all_scored(scorer: Box<dyn Scorer>, score: Score) -> Box<dyn Scorer> {
    match scorer.downcast::<InSteps<Boxed>>() {
        Ok(scorer) => {
            let InSteps { steps, alive, at, is_match, follows } = *scorer;
            let steps: Boxed = Box::new(Constant { steps: steps.into_inner(), score });
            Box::new(InSteps { steps: RefCell::new(steps), alive, at, is_match, follows })
        }
        Err(scorer) => Box::new(ConstScorer::new(scorer, score)),
    }
}

struct Constant {
    steps: Boxed,
    score: Score,
}

impl TwoSteps for Constant {
    fn propose(&mut self, target: DocId) -> DocId {
        self.steps.propose(target)
    }

    fn follow(&mut self) {
        self.steps.follow();
    }

    fn confirm(&mut self) -> bool {
        self.steps.confirm()
    }

    fn score(&mut self) -> Score {
        self.score
    }

    fn size_hint(&self) -> u32 {
        self.steps.size_hint()
    }

    fn cost(&self) -> u64 {
        self.steps.cost()
    }
}

/// Tells whether documents are among the matches of a query. No script is
/// run for any others.
pub(crate) struct Among {
    steps: Boxed,
    /// The document asked for last.
    at: DocId,
    is_match: bool,
}

impl Among {
    pub fn new(scorer: Box<dyn Scorer>) -> Self {
        let mut steps = Boxed::of(scorer);
        steps.follow();
        Self { steps, at: TERMINATED, is_match: false }
    }

    /// Whether it can still be asked about a document, as it only goes
    /// forward.
    pub fn is_before(&self, doc: DocId) -> bool {
        self.at == TERMINATED || self.at <= doc
    }

    /// Documents are asked for in their order.
    pub fn has(&mut self, doc: DocId) -> bool {
        if self.at != doc {
            self.at = doc;
            self.is_match = self.steps.propose(doc) == doc && self.steps.confirm();
        }
        self.is_match
    }

    /// The score of the document that it was asked about, if it has it.
    pub fn score(&mut self) -> Score {
        self.steps.score()
    }
}

/// Clauses of which a document may match several.
pub(super) struct Several<C> {
    /// Those that run no script come first.
    each: Vec<C>,
    plain: usize,
    /// How many have to propose a document.
    least: usize,
    /// The next document of every clause that has one and is not `here`.
    queue: BinaryHeap<Reverse<(DocId, usize)>>,
    doc: DocId,
    /// The clauses that propose this document.
    here: Vec<usize>,
    /// How many of these have been asked to confirm it, and which did.
    asked: usize,
    matched: Vec<usize>,
}

impl<C: TwoSteps> Several<C> {
    pub fn new(each: Vec<C>, plain: usize, least: usize) -> Self {
        let here = (0..each.len()).collect();
        let (queue, matched) = (BinaryHeap::with_capacity(each.len()), Vec::new());
        let mut several = Self { each, plain, least, queue, doc: 0, here, asked: 0, matched };
        several.go_to(0);
        several
    }

    /// The first document from `target` on that so many clauses propose.
    pub fn propose(&mut self, target: DocId) -> DocId {
        if self.doc < target {
            self.go_to(target);
        }
        while self.here.len() < self.least && self.doc != TERMINATED {
            self.go_to(self.doc + 1);
        }
        self.doc
    }

    fn go_to(&mut self, target: DocId) {
        self.matched.clear();
        self.asked = 0;
        for n in self.here.drain(..) {
            let next = self.each[n].propose(target);
            if next != TERMINATED {
                self.queue.push(Reverse((next, n)));
            }
        }
        while let Some(mut first) = self.queue.peek_mut() {
            let Reverse((doc, n)) = *first;
            if doc >= target {
                break;
            }
            match self.each[n].propose(target) {
                TERMINATED => drop(PeekMut::pop(first)),
                next => first.0.0 = next,
            }
        }
        self.doc = self.queue.peek().map_or(TERMINATED, |Reverse((doc, _))| *doc);
        while let Some(first) = self.queue.peek_mut().filter(|first| first.0.0 == self.doc) {
            self.here.push(PeekMut::pop(first).0.1);
        }
    }

    /// Whether so many match the document. As long as no script is to be
    /// asked, those that ask one are taken to match.
    pub fn have(&mut self, needed: usize, may_ask: bool) -> bool {
        while self.matched.len() < needed && self.matched.len() + self.here.len() - self.asked >= needed {
            let Some(&n) = self.here.get(self.asked).filter(|n| may_ask || **n < self.plain) else {
                return true;
            };
            self.asked += 1;
            if self.each[n].confirm() {
                self.matched.push(n);
            }
        }
        self.matched.len() >= needed
    }

    /// The scores of all that match.
    pub fn scores(&mut self) -> impl Iterator<Item = Score> {
        while let Some(&n) = self.here.get(self.asked) {
            self.asked += 1;
            if self.each[n].confirm() {
                self.matched.push(n);
            }
        }
        self.matched.iter().map(|&n| self.each[n].score())
    }

    pub fn follow(&mut self) {
        self.each.iter_mut().for_each(C::follow);
    }

    pub fn at(&self) -> DocId {
        self.doc
    }

    pub fn matched(&self) -> usize {
        self.matched.len()
    }

    pub fn size_hint(&self) -> u32 {
        self.each.iter().map(C::size_hint).max().unwrap_or(0)
    }

    pub fn cost(&self) -> u64 {
        self.each.iter().map(C::cost).sum()
    }
}

/// Makes something that decides about the documents of a segment by itself.
pub(super) trait Judging: Send + Sync + 'static {
    type Judge: Judge;
    fn on(&self, segment: &SegmentReader) -> Self::Judge;
}

pub(super) trait Judge: Send + 'static {
    fn accepts(&mut self, doc: DocId) -> bool;
    /// Whether nobody wants to know about more documents.
    fn is_over(&self) -> bool;
}

pub(super) struct Judged<J>(pub J);

pub(super) struct JudgedSteps<J> {
    judge: J,
    at: DocId,
    end: DocId,
    score: Score,
}

impl<J: Judging> Stepping for Judged<J> {
    type Steps<C: Clause> = JudgedSteps<J::Judge>;

    fn asks_script(&self) -> bool {
        true
    }

    fn on<C: Clause>(&self, segment: &SegmentReader, score: Score) -> tantivy::Result<Self::Steps<C>> {
        Ok(JudgedSteps { judge: self.0.on(segment), at: 0, end: segment.max_doc(), score })
    }

    fn explain<C: Clause>(
        &self,
        _: &SegmentReader,
        _: DocId,
        _: JudgedSteps<J::Judge>,
    ) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("accepted by itself", 1.0))
    }
}

impl<J: Judge> TwoSteps for JudgedSteps<J> {
    fn propose(&mut self, target: DocId) -> DocId {
        self.at = if target < self.end && !self.judge.is_over() { target } else { TERMINATED };
        self.at
    }

    fn confirm(&mut self) -> bool {
        self.judge.accepts(self.at)
    }

    fn score(&mut self) -> Score {
        self.score
    }

    fn size_hint(&self) -> u32 {
        self.end
    }

    fn cost(&self) -> u64 {
        u64::from(self.end) * COST
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Even documents. Once asked about some, it wants to hear nothing but
    /// questions.
    struct Even {
        at: DocId,
        is_asked: bool,
    }

    const END: DocId = 100;

    fn even() -> Box<dyn Scorer> {
        Box::new(Even { at: 0, is_asked: false })
    }

    impl DocSet for Even {
        fn advance(&mut self) -> DocId {
            self.seek(self.at + 1)
        }

        fn seek(&mut self, target: DocId) -> DocId {
            assert!(!self.is_asked, "asked about {} and then told to go to {target}", self.at);
            let next = target.next_multiple_of(2);
            self.at = if next < END { next } else { TERMINATED };
            self.at
        }

        fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
            (self.is_asked, self.at) = (true, target);
            match target {
                END.. => SeekDangerResult::SeekLowerBound(TERMINATED),
                _ if target.is_multiple_of(2) => SeekDangerResult::Found,
                _ => SeekDangerResult::SeekLowerBound(target + 1),
            }
        }

        fn doc(&self) -> DocId {
            self.at
        }

        fn size_hint(&self) -> u32 {
            END / 2
        }
    }

    impl Scorer for Even {
        fn score(&mut self) -> Score {
            1.0
        }
    }

    fn in_steps() -> InSteps<Plain> {
        let (at, is_match) = (Cell::new(0), Cell::new(false));
        InSteps { steps: RefCell::new(Plain::of(even())), alive: None, at, is_match, follows: false }
    }

    #[test]
    fn who_is_asked_about_documents_is_not_told_to_go_on() {
        let mut among = Among::new(even());
        let mut clause = in_steps();
        for doc in (0..20).chain([41, 42, 43, 98, 99, 100, 101]) {
            let is_even = doc < END && doc % 2 == 0;
            assert_eq!(among.has(doc), is_even, "{doc}");
            assert_eq!(clause.seek_danger(doc) == SeekDangerResult::Found, is_even, "{doc}");
        }
    }

    #[test]
    fn the_end_stays_the_end() {
        for follows in [false, true] {
            let mut clause = Plain::of(even());
            if follows {
                clause.follow();
            }
            assert_eq!(clause.propose(TERMINATED), TERMINATED);
            assert_eq!(clause.propose(TERMINATED), TERMINATED);
        }
    }

    #[test]
    fn who_leads_goes_from_match_to_match() {
        let mut clause = in_steps();
        let mut found = vec![clause.doc()];
        while clause.doc() != TERMINATED {
            found.push(clause.advance());
        }
        assert_eq!(found, (0..END).step_by(2).chain([TERMINATED]).collect::<Vec<_>>());
        let mut clause = in_steps();
        assert_eq!([clause.seek(7), clause.advance(), clause.seek(99)], [8, 10, TERMINATED]);
    }
}
