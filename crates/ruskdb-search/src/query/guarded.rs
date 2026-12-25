//! `bool` and `dis_max` with clauses that run a script. The others guard
//! those: no script sees a document that they leave out.

use std::sync::Arc;

use tantivy::query::{BooleanQuery, EmptyQuery, EnableScoring, Explanation, Occur, Query, Weight};
use tantivy::{DocId, Score, SegmentReader, TERMINATED, Term};

use super::constant::unscored;
use super::scripts::asks_script;
use super::two_steps::{Clause, Several, Stepping, SteppingWeight, TwoSteps};

type Clauses = [(Occur, Box<dyn Query>)];

/// A `bool` that runs a script.
#[derive(Debug)]
pub(crate) struct GuardedQuery {
    clauses: Vec<(Occur, Box<dyn Query>)>,
    /// How many of the optional clauses have to match.
    needed: usize,
}

/// The clauses as a `bool`, of whose optional ones so many are needed.
pub(super) fn bool_of(clauses: Vec<(Occur, Box<dyn Query>)>, needed: usize) -> Box<dyn Query> {
    match clauses.iter().any(|(_, clause)| asks_script(&**clause)) {
        true => Box::new(GuardedQuery { clauses, needed }),
        false => Box::new(BooleanQuery::with_minimum_required_clauses(clauses, needed)),
    }
}

/// Documents that match any of `each`.
pub(crate) fn union(mut each: Vec<Box<dyn Query>>) -> Box<dyn Query> {
    match each.len() {
        0 => Box::new(EmptyQuery),
        1 => each.pop().expect("length checked"),
        _ => bool_of(each.into_iter().map(|query| (Occur::Should, query)).collect(), 1),
    }
}

/// What a `bool` is made of, and how many of the optional clauses it needs.
pub(crate) fn clauses_of(query: &dyn Query) -> Option<(&Clauses, usize)> {
    if let Some(query) = query.downcast_ref::<GuardedQuery>() {
        return Some((&query.clauses, query.needed));
    }
    let query = query.downcast_ref::<BooleanQuery>()?;
    Some((query.clauses(), query.get_minimum_number_should_match()))
}

impl Clone for GuardedQuery {
    fn clone(&self) -> Self {
        let clauses = self.clauses.iter().map(|(occur, clause)| (*occur, clause.box_clone()));
        Self { clauses: clauses.collect(), needed: self.needed }
    }
}

impl Query for GuardedQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let clauses = self.clauses.iter().map(|(occur, clause)| (*occur, &**clause));
        GuardedWeight::boxed(clauses, self.needed, Scores::Sum, scoring)
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.clauses.iter().for_each(|(_, clause)| clause.query_terms(visitor));
    }
}

/// How the scores of clauses become one.
#[derive(Clone, Copy)]
enum Scores {
    Sum,
    /// The best one, and this share of the others.
    Best(Score),
}

struct Guard {
    occur: Occur,
    weight: Box<dyn Weight>,
    asks_script: bool,
}

struct GuardedWeight {
    clauses: Vec<Guard>,
    needed: usize,
    scores: Scores,
}

impl GuardedWeight {
    fn boxed<'a>(
        clauses: impl Iterator<Item = (Occur, &'a dyn Query)>,
        needed: usize,
        scores: Scores,
        scoring: EnableScoring<'_>,
    ) -> tantivy::Result<Box<dyn Weight>> {
        let clauses = clauses.map(|(occur, clause)| {
            let scoring = if occur == Occur::MustNot { unscored(scoring) } else { scoring };
            Ok(Guard { occur, weight: clause.weight(scoring)?, asks_script: asks_script(clause) })
        });
        let clauses = clauses.collect::<tantivy::Result<_>>()?;
        Ok(Box::new(SteppingWeight(Self { clauses, needed, scores })))
    }

    /// The clauses of a kind, those without a script first, and how many
    /// these are.
    fn all<C: Clause>(
        &self,
        occur: Occur,
        segment: &SegmentReader,
        boost: Score,
    ) -> tantivy::Result<(Vec<C>, usize)> {
        let mut all = Vec::new();
        for asks_script in [false, true] {
            let first = all.len();
            for guard in self.clauses.iter().filter(|it| it.occur == occur && it.asks_script == asks_script) {
                all.push(C::of(guard.weight.scorer(segment, boost)?));
            }
            if occur == Occur::Must {
                // Whoever has the fewest documents leads.
                all[first..].sort_by_key(C::cost);
            }
        }
        let plain = self.clauses.iter().filter(|it| it.occur == occur && !it.asks_script).count();
        Ok((all, plain))
    }
}

/// What finds the best of some queries, one of which runs a script.
pub(super) fn best_of(
    each: &[Arc<dyn Query>],
    share: Score,
    scoring: EnableScoring<'_>,
) -> tantivy::Result<Box<dyn Weight>> {
    let clauses = each.iter().map(|clause| (Occur::Should, &**clause));
    GuardedWeight::boxed(clauses, 1, Scores::Best(share), scoring)
}

pub(super) struct GuardedSteps<C> {
    required: Vec<C>,
    excluded: Vec<C>,
    /// How many of these run no script, and come first.
    plain: (usize, usize),
    optional: Several<C>,
    needed: usize,
    scores: Scores,
    at: DocId,
}

impl Stepping for GuardedWeight {
    type Steps<C: Clause> = GuardedSteps<C>;

    fn asks_script(&self) -> bool {
        true
    }

    fn on<C: Clause>(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<GuardedSteps<C>> {
        let (mut required, plain_required) = self.all::<C>(Occur::Must, segment, boost)?;
        let (mut excluded, plain_excluded) = self.all::<C>(Occur::MustNot, segment, 1.0)?;
        let (mut optional, plain_optional) = self.all::<C>(Occur::Should, segment, boost)?;
        // The first one leads, or else those of which some have to match.
        required.iter_mut().skip(1).chain(&mut excluded).for_each(C::follow);
        if !required.is_empty() {
            optional.iter_mut().for_each(C::follow);
        }
        Ok(GuardedSteps {
            required,
            excluded,
            plain: (plain_required, plain_excluded),
            optional: Several::new(optional, plain_optional, self.needed),
            needed: self.needed,
            scores: self.scores,
            at: 0,
        })
    }

    fn explain<C: Clause>(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        mut steps: GuardedSteps<C>,
    ) -> tantivy::Result<Explanation> {
        let mut sum = Explanation::new("BooleanClause. sum of ...", steps.score());
        for wanted in [Occur::Must, Occur::Should] {
            for guard in self.clauses.iter().filter(|guard| guard.occur == wanted) {
                if let Ok(clause) = guard.weight.explain(segment, doc) {
                    sum.add_detail(clause);
                }
            }
        }
        Ok(sum)
    }
}

impl<C: TwoSteps> TwoSteps for GuardedSteps<C> {
    fn propose(&mut self, target: DocId) -> DocId {
        self.at = target;
        loop {
            let mut next = self.required.iter_mut().fold(self.at, |doc, clause| clause.propose(doc));
            if self.needed > 0 {
                next = self.optional.propose(next);
            }
            if next == self.at || next == TERMINATED {
                self.at = next;
                return next;
            }
            self.at = next;
        }
    }

    fn follow(&mut self) {
        self.required.iter_mut().take(1).for_each(C::follow);
        self.optional.follow();
    }

    fn confirm(&mut self) -> bool {
        let doc = self.at;
        let excludes = |clause: &mut C| clause.propose(doc) == doc && clause.confirm();
        let (required, asking) = self.required.split_at_mut(self.plain.0);
        let (excluded, asking_not) = self.excluded.split_at_mut(self.plain.1);
        required.iter_mut().all(C::confirm)
            && !excluded.iter_mut().any(excludes)
            && self.optional.have(self.needed, false)
            && asking.iter_mut().all(C::confirm)
            && !asking_not.iter_mut().any(excludes)
            && self.optional.have(self.needed, true)
    }

    fn score(&mut self) -> Score {
        let required: Score = self.required.iter_mut().map(C::score).sum();
        if self.optional.propose(self.at) != self.at {
            return required;
        }
        let optional = self.optional.scores();
        match self.scores {
            Scores::Sum => required + optional.sum::<Score>(),
            Scores::Best(share) => {
                let (best, sum) =
                    optional.fold((0.0, 0.0), |(best, sum), score| (score.max(best), sum + score));
                best + (sum - best) * share
            }
        }
    }

    fn size_hint(&self) -> u32 {
        let required = self.required.iter().map(C::size_hint).min();
        required.unwrap_or_else(|| self.optional.size_hint())
    }

    fn cost(&self) -> u64 {
        let required = self.required.iter().map(C::cost).min();
        required.unwrap_or_else(|| self.optional.cost())
    }
}
