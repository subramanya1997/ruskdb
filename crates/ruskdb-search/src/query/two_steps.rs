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
use std::ops::Range;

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

    /// The first match among these documents, which come after all that it
    /// was asked about before. No script sees any others.
    fn first_within(&mut self, docs: Range<DocId>) -> Option<DocId> {
        let mut doc = self.propose(docs.start);
        while doc < docs.end {
            if self.confirm() {
                return Some(doc);
            }
            doc = self.propose(doc + 1);
        }
        None
    }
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
        match scorer.downcast::<InSteps>() {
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

/// The steps of any scorer.
pub(crate) fn steps_of(scorer: Box<dyn Scorer>) -> Box<dyn TwoSteps> {
    Boxed::of(scorer)
}

/// A scorer that takes both steps, for whoever runs scripts.
pub(crate) fn in_steps(steps: impl TwoSteps, segment: &SegmentReader) -> Box<dyn Scorer> {
    Box::new(InSteps::new(Box::new(steps), segment))
}

/// The documents of a segment that are worth asking about.
struct Docs {
    /// Nobody wants to hear what is wrong with deleted ones.
    alive: Option<AliveBitSet>,
    end: DocId,
}

impl Docs {
    fn of(segment: &SegmentReader) -> Self {
        Self { alive: segment.alive_bitset().cloned(), end: segment.max_doc() }
    }

    fn are_alive(&self, doc: DocId) -> bool {
        self.alive.as_ref().is_none_or(|alive| alive.is_alive(doc))
    }

    /// Asked where to go on, a clause may name a document after the last.
    fn up_to_end(&self, doc: DocId) -> DocId {
        if doc < self.end { doc } else { TERMINATED }
    }
}

/// Being asked where it is, it may have to run a script, so it does no more
/// than it has to.
struct InSteps {
    steps: RefCell<Boxed>,
    docs: Docs,
    /// Documents before this one are of no interest any more.
    at: Cell<DocId>,
    /// Whether that one is known to match.
    is_match: Cell<bool>,
    follows: bool,
}

impl InSteps {
    fn new(steps: Boxed, segment: &SegmentReader) -> Self {
        let (at, is_match) = (Cell::new(0), Cell::new(false));
        Self { steps: RefCell::new(steps), docs: Docs::of(segment), at, is_match, follows: false }
    }

    fn confirms(&self, steps: &mut Boxed, doc: DocId) -> bool {
        self.docs.are_alive(doc) && steps.confirm()
    }

    fn go_to(&self, doc: DocId, is_match: bool) {
        self.at.set(doc);
        self.is_match.set(is_match);
    }

    /// Finds the next match, unless it is there.
    fn settle(&self) -> DocId {
        while !self.is_match.get() {
            let mut steps = self.steps.borrow_mut();
            let doc = self.docs.up_to_end(steps.propose(self.at.get()));
            let is_match = doc == TERMINATED || self.confirms(&mut steps, doc);
            self.go_to(if is_match { doc } else { doc + 1 }, is_match);
        }
        self.at.get()
    }
}

impl DocSet for InSteps {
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
            let doc = self.docs.up_to_end(steps.propose(target));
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

impl Scorer for InSteps {
    fn score(&mut self) -> Score {
        self.settle();
        self.steps.get_mut().score()
    }
}

/// A scorer for steps that run no script. It is always at a match, which
/// takes less looking after.
struct Straight<S> {
    steps: S,
    docs: Docs,
    doc: DocId,
    /// Whether that one matches. If not, it is after a question about
    /// another.
    is_match: bool,
    follows: bool,
}

impl<S: TwoSteps> Straight<S> {
    fn new(steps: S, docs: Docs) -> Self {
        let mut straight = Self { steps, docs, doc: 0, is_match: true, follows: false };
        straight.go_to(0);
        straight
    }

    fn confirms(&mut self) -> bool {
        self.docs.are_alive(self.doc) && self.steps.confirm()
    }

    fn go_to(&mut self, mut target: DocId) -> DocId {
        loop {
            self.doc = self.docs.up_to_end(self.steps.propose(target));
            if self.doc == TERMINATED || self.confirms() {
                self.is_match = true;
                return self.doc;
            }
            target = self.doc + 1;
        }
    }
}

impl<S: TwoSteps> DocSet for Straight<S> {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED { TERMINATED } else { self.go_to(self.doc + 1) }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc < target || !self.is_match { self.go_to(target.max(self.doc)) } else { self.doc }
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if !self.follows {
            self.follows = true;
            self.steps.follow();
        }
        if self.doc < target || !self.is_match {
            self.doc = self.docs.up_to_end(self.steps.propose(target));
            self.is_match = self.doc == TERMINATED || (self.doc == target && self.confirms());
            if !self.is_match {
                self.doc = self.doc.max(target + 1);
            }
        }
        match self.doc {
            doc if doc == target && target != TERMINATED => SeekDangerResult::Found,
            doc => SeekDangerResult::SeekLowerBound(doc),
        }
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.steps.size_hint()
    }

    fn cost(&self) -> u64 {
        self.steps.cost()
    }
}

impl<S: TwoSteps> Scorer for Straight<S> {
    fn score(&mut self) -> Score {
        self.steps.score()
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

impl<W: Stepping> Weight for SteppingWeight<W> {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.0.asks_script() {
            true => in_steps(self.0.on::<Boxed>(segment, boost)?, segment),
            false => Box::new(Straight::new(self.0.on::<Plain>(segment, boost)?, Docs::of(segment))),
        })
    }

    fn scorer_danger(
        &self,
        segment: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let mut scorer = self.scorer(segment, boost)?;
        Ok((scorer.seek_danger(target), scorer))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        explained(&self.0, segment, doc)
    }
}

/// Why a document matches. It takes the steps, whoever finds it.
pub(super) fn explained<W: Stepping>(
    weight: &W,
    segment: &SegmentReader,
    doc: DocId,
) -> tantivy::Result<Explanation> {
    let mut steps = weight.on::<Boxed>(segment, 1.0)?;
    if steps.propose(doc) != doc || !steps.confirm() {
        return Err(no_match(doc));
    }
    weight.explain(segment, doc, steps)
}

/// The same documents, all with one score.
pub(super) fn all_scored(scorer: Box<dyn Scorer>, score: Score) -> Box<dyn Scorer> {
    match scorer.downcast::<InSteps>() {
        Ok(scorer) => {
            let InSteps { steps, docs, at, is_match, follows } = *scorer;
            let steps: Boxed = Box::new(Constant { steps: steps.into_inner(), score });
            Box::new(InSteps { steps: RefCell::new(steps), docs, at, is_match, follows })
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
    query: Asked,
    /// The document asked for last.
    at: DocId,
    is_match: bool,
}

enum Asked {
    Plain(Plain),
    /// It may run a script.
    Steps(Boxed),
}

impl Among {
    pub fn new(scorer: Box<dyn Scorer>) -> Self {
        let mut among = Self::most(scorer);
        match &mut among.query {
            Asked::Plain(scorer) => scorer.follow(),
            Asked::Steps(steps) => steps.follow(),
        }
        among
    }

    /// For who asks about most documents, one after the other. It is worth
    /// reading them ahead then.
    pub fn most(scorer: Box<dyn Scorer>) -> Self {
        let query = match scorer.is::<InSteps>() {
            true => Asked::Steps(Boxed::of(scorer)),
            false => Asked::Plain(Plain::of(scorer)),
        };
        Self { query, at: TERMINATED, is_match: false }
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
            self.is_match = match &mut self.query {
                Asked::Plain(scorer) => scorer.propose(doc) == doc && scorer.confirm(),
                Asked::Steps(steps) => steps.propose(doc) == doc && steps.confirm(),
            };
        }
        self.is_match
    }

    /// The score of the document that it was asked about, if it has it.
    pub fn score(&mut self) -> Score {
        match &mut self.query {
            Asked::Plain(scorer) => scorer.score(),
            Asked::Steps(steps) => steps.score(),
        }
    }
}

/// Where each of some clauses is.
enum Places {
    /// The next document of each. To look at all of them is the fastest way
    /// as long as there are few.
    Few(Vec<DocId>),
    /// The next document of every clause that has one, and which it is.
    Many(BinaryHeap<Reverse<(DocId, usize)>>),
}

pub(super) const FEW: usize = 12;

/// Clauses of which a document may match several.
pub(super) struct Several<C> {
    /// Those that run no script come first.
    each: Vec<C>,
    plain: usize,
    /// How many have to propose a document.
    least: usize,
    places: Places,
    doc: DocId,
    /// The clauses that propose this document.
    here: Vec<usize>,
    /// How many of these have been asked to confirm it, and which did.
    asked: usize,
    matched: Vec<usize>,
}

impl<C: TwoSteps> Several<C> {
    pub fn new(each: Vec<C>, plain: usize, least: usize) -> Self {
        let mut each = each;
        let first: Vec<DocId> = each.iter_mut().map(|clause| clause.propose(0)).collect();
        let places = match each.len() <= FEW {
            true => Places::Few(first),
            false => {
                let known = first.into_iter().zip(0..).filter(|(doc, _)| *doc != TERMINATED);
                Places::Many(known.map(Reverse).collect())
            }
        };
        let (here, matched) = (Vec::new(), Vec::new());
        let mut several = Self { each, plain, least, places, doc: 0, here, asked: 0, matched };
        several.settle();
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
        match &mut self.places {
            Places::Few(places) => {
                for (at, clause) in places.iter_mut().zip(&mut self.each) {
                    if *at < target {
                        *at = clause.propose(target);
                    }
                }
            }
            Places::Many(queue) => {
                while let Some(mut first) = queue.peek_mut().filter(|first| first.0.0 < target) {
                    match self.each[first.0.1].propose(target) {
                        TERMINATED => drop(PeekMut::pop(first)),
                        next => first.0.0 = next,
                    }
                }
            }
        }
        self.settle();
    }

    /// Finds the first document that a clause is at, and all that are there.
    fn settle(&mut self) {
        self.asked = 0;
        self.matched.clear();
        self.here.clear();
        match &self.places {
            Places::Few(places) => {
                self.doc = places.iter().copied().min().unwrap_or(TERMINATED);
                let is_here = |(n, at): (usize, &DocId)| (*at == self.doc).then_some(n);
                if self.doc != TERMINATED {
                    self.here.extend(places.iter().enumerate().filter_map(is_here));
                }
            }
            Places::Many(queue) => {
                self.doc = queue.peek().map_or(TERMINATED, |first| first.0.0);
                all_first(queue.as_slice(), &mut self.here);
            }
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

/// The clauses that are at the first document of a queue, in their order.
/// They stay where they are: whatever is not after another in the queue has a
/// parent there that is not either.
fn all_first(queue: &[Reverse<(DocId, usize)>], here: &mut Vec<usize>) {
    let Some(Reverse((doc, _))) = queue.first() else { return };
    // First where they are in the queue, then which they are.
    here.push(0);
    let mut seen = 0;
    while let Some(at) = here.get(seen).copied() {
        let is_first = |at: &usize| queue.get(*at).is_some_and(|next| next.0.0 == *doc);
        here.extend([2 * at + 1, 2 * at + 2].into_iter().filter(is_first));
        seen += 1;
    }
    here.iter_mut().for_each(|at| *at = queue[*at].0.1);
    here.sort_unstable();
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

    /// Every so many documents one. Once asked about some, it wants to hear
    /// nothing but questions.
    struct Every {
        step: DocId,
        at: DocId,
        is_asked: bool,
    }

    const END: DocId = 100;

    fn even() -> Box<dyn Scorer> {
        every(2)
    }

    fn every(step: DocId) -> Box<dyn Scorer> {
        Box::new(Every { step, at: 0, is_asked: false })
    }

    impl DocSet for Every {
        fn advance(&mut self) -> DocId {
            self.seek(self.at + 1)
        }

        fn seek(&mut self, target: DocId) -> DocId {
            assert!(!self.is_asked, "asked about {} and then told to go to {target}", self.at);
            let next = target.next_multiple_of(self.step);
            self.at = if next < END { next } else { TERMINATED };
            self.at
        }

        fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
            (self.is_asked, self.at) = (true, target);
            match target {
                END.. => SeekDangerResult::SeekLowerBound(TERMINATED),
                _ if target.is_multiple_of(self.step) => SeekDangerResult::Found,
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

    impl Scorer for Every {
        fn score(&mut self) -> Score {
            1.0
        }
    }

    fn all() -> Docs {
        Docs { alive: None, end: END }
    }

    fn scorers() -> [Box<dyn Scorer>; 2] {
        let (at, is_match) = (Cell::new(0), Cell::new(false));
        let steps = RefCell::new(Boxed::of(even()));
        let asking = InSteps { steps, docs: all(), at, is_match, follows: false };
        [Box::new(asking), Box::new(Straight::new(Plain::of(even()), all()))]
    }

    #[test]
    fn who_is_asked_about_documents_is_not_told_to_go_on() {
        let mut among = Among::new(even());
        let mut scorers = scorers();
        for doc in (0..20).chain([41, 42, 43, 98, 99, 100, 101]) {
            let is_even = doc < END && doc % 2 == 0;
            assert_eq!(among.has(doc), is_even, "{doc}");
            for scorer in &mut scorers {
                assert_eq!(scorer.seek_danger(doc) == SeekDangerResult::Found, is_even, "{doc}");
            }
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
        for mut scorer in scorers() {
            let mut found = vec![scorer.doc()];
            while scorer.doc() != TERMINATED {
                found.push(scorer.advance());
            }
            assert_eq!(found, (0..END).step_by(2).chain([TERMINATED]).collect::<Vec<_>>());
        }
        for mut scorer in scorers() {
            assert_eq!([scorer.seek(7), scorer.advance(), scorer.seek(99)], [8, 10, TERMINATED]);
        }
    }

    #[test]
    fn several_clauses_meet() {
        for n in [3, FEW + 5] {
            let mut several = Several::new((0..n).map(|_| Plain::of(even())).collect(), n, 2);
            assert_eq!([several.propose(0), several.propose(3), several.propose(4)], [0, 4, 4]);
            assert!(several.here.iter().copied().eq(0..n));
            assert!(several.have(n, false) && !several.have(n + 1, false));
            assert_eq!((several.scores().sum::<Score>(), several.matched()), (n as Score, n));
            assert_eq!([several.propose(99), several.propose(TERMINATED)], [TERMINATED; 2]);
            assert!(several.here.is_empty());
        }
    }

    #[test]
    fn few_and_many_clauses_are_found_alike() {
        for n in [5, FEW + 5] {
            let steps = || (0..n).map(|n| 2 + (n as DocId * 7) % 13);
            let mut several = Several::new(steps().map(|step| Plain::of(every(step))).collect(), n, 2);
            let at = |doc: DocId| steps().enumerate().filter(move |(_, step)| doc.is_multiple_of(*step));
            for doc in (0..END).filter(|doc| at(*doc).nth(1).is_some()) {
                assert_eq!(several.propose(doc.saturating_sub(1)).max(doc), doc);
                assert_eq!(several.propose(doc), doc);
                assert!(several.here.iter().copied().eq(at(doc).map(|(n, _)| n)), "{doc}");
            }
            assert_eq!(several.propose(END), TERMINATED);
        }
    }
}
