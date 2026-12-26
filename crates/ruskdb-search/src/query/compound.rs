//! Clauses made of other clauses.

use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use serde_json::Value;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{
    AllQuery, BoostWeight, EmptyQuery, EnableScoring, Explanation, Occur, Query, Scorer, Weight,
};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, Term};

use super::Building;
use super::constant::{ConstantQuery, everything_scored, unscored};
use super::guarded::bool_of;
use super::options::{Minimum, ON_SHARDS, Options, token, unreadable};
use super::scripts::{asks_script, may_fail};
use super::telling::BestOf;
use super::two_steps::{Among, Clause, Stepping, SteppingWeight, TwoSteps, explained};

impl Building<'_> {
    /// The clause in `body` under `key`, if there is one.
    pub(super) fn inner(&self, options: &Options<'_>, key: &str) -> Result<Option<Box<dyn Query>>> {
        match options.get(key) {
            None => Ok(None),
            Some(Value::Array(_)) => Err(unreadable("unexpected token [START_ARRAY]")),
            Some(clause) => self.clause(clause).map(Some),
        }
    }

    pub(super) fn constant_score(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("constant_score", body)?;
        options.only(&["filter"])?;
        let filter = self.inner(&options, "filter")?;
        let filter = filter.ok_or_else(|| unreadable("[constant_score] requires a 'filter' element"))?;
        self.finish(&options, ConstantQuery::boxed(filter, 1.0))
    }

    pub(super) fn dis_max(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("dis_max", body)?;
        options.only(&["queries", "tie_breaker"])?;
        let queries: Vec<Box<dyn Query>> = match options.get("queries") {
            None => Vec::new(),
            Some(Value::Array(clauses)) => {
                clauses.iter().map(|clause| self.clause(clause)).collect::<Result<_>>()?
            }
            Some(clause) => vec![self.clause(clause)?],
        };
        if queries.is_empty() {
            return Err(unreadable("[dis_max] requires 'queries' field with at least one clause"));
        }
        let queries = queries.into_iter().map(everything_scored).collect();
        let tie_breaker = options.float("tie_breaker")?.unwrap_or(0.0);
        self.finish(&options, BestOf::boxed(queries, tie_breaker))
    }

    pub(super) fn boosting(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("boosting", body)?;
        options.only(&["positive", "negative", "negative_boost"])?;
        let positive = self.inner(&options, "positive")?;
        let positive =
            positive.ok_or_else(|| unreadable("[boosting] query requires 'positive' query to be set'"))?;
        let negative = self.inner(&options, "negative")?;
        let negative =
            negative.ok_or_else(|| unreadable("[boosting] query requires 'negative' query to be set'"))?;
        let factor = options.float("negative_boost")?.filter(|factor| *factor >= 0.0);
        let factor = factor.ok_or_else(|| {
            unreadable("[boosting] query requires 'negative_boost' to be set to be a positive value'")
        })?;
        self.finish(
            &options,
            Box::new(DemotingQuery { positive: positive.into(), negative: negative.into(), factor }),
        )
    }

    pub(super) fn bool_clause(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("bool", body)?;
        let known = [
            "must",
            "filter",
            "should",
            "must_not",
            "mustNot",
            "minimum_should_match",
            "adjust_pure_negative",
            "boost",
            "_name",
        ];
        if let Some((key, _)) = options.iter().find(|(key, _)| !known.contains(&key.as_str())) {
            let why = format!("[bool] unknown field [{key}]");
            return Err(Problem::bad("x_content_parse_exception", why).into());
        }
        let clauses_of = |key: &str| -> Result<Vec<Box<dyn Query>>> {
            let within = |clause: &Value| self.clause(clause).map_err(|error| in_field(key, error));
            match options.get(key) {
                None => Ok(Vec::new()),
                Some(Value::Array(clauses)) => clauses.iter().map(within).collect(),
                Some(clause @ Value::Object(_)) => Ok(vec![within(clause)?]),
                Some(other) => {
                    let why = format!("[bool] {key} doesn't support values of type: {}", token(other));
                    Err(Problem::bad("x_content_parse_exception", why).into())
                }
            }
        };
        let must = clauses_of("must")?;
        let filter = clauses_of("filter")?;
        let should = clauses_of("should")?;
        // There is nothing to show of what is not there.
        let mut must_not = self.hidden(|| clauses_of("must_not"))?;
        must_not.extend(self.hidden(|| clauses_of("mustNot"))?);

        let optional = should.len();
        let none_needed = must.is_empty() && filter.is_empty();
        if none_needed && optional == 0 && must_not.is_empty() {
            return self.finish(&options, Box::new(AllQuery));
        }
        // Exclusions alone ask for nothing that could be there too rarely.
        let applies = |_: &Minimum| optional > 0 || !none_needed;
        let required = match Minimum::parse(options.get("minimum_should_match"))?.filter(applies) {
            // Older indexes took a minimum above their number for all.
            Some(minimum) if self.index.is_old() => minimum.required(optional).min(optional),
            Some(minimum) => minimum.required(optional),
            None => 0,
        };
        if required > optional {
            return self.finish(&options, Box::new(EmptyQuery));
        }
        // Everything that the filters let through, all with the same score.
        let same = !filter.is_empty() && optional == 0 && must.iter().all(|query| query.is::<AllQuery>());
        let same = same.then_some(must.len() as Score);
        let must = if same.is_some() { Vec::new() } else { must };
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        clauses.extend(must.into_iter().map(|query| (Occur::Must, everything_scored(query))));
        // Filters select documents without contributing to the score.
        clauses.extend(filter.into_iter().map(|query| (Occur::Must, ConstantQuery::boxed(query, 0.0))));
        clauses.extend(should.into_iter().map(|query| (Occur::Should, everything_scored(query))));
        if none_needed && optional == 0 {
            if !options.flag("adjust_pure_negative", true)? {
                return self.finish(&options, Box::new(EmptyQuery));
            }
            if self.index.is_old() {
                clauses.push((Occur::Must, Box::new(AllQuery)));
            }
        }
        clauses.extend(must_not.into_iter().map(|query| (Occur::MustNot, query)));
        let query = combined(clauses, required);
        self.finish(
            &options,
            match same {
                Some(score) => ConstantQuery::boxed(query, score),
                None => query,
            },
        )
    }
}

/// One query for some clauses, of whose optional ones so many are needed.
pub(super) fn combined(mut clauses: Vec<(Occur, Box<dyn Query>)>, required: usize) -> Box<dyn Query> {
    let count = |wanted: Occur| clauses.iter().filter(|(occur, _)| *occur == wanted).count();
    let (needed, optional) = (count(Occur::Must), count(Occur::Should));
    if required > optional || clauses.is_empty() {
        return Box::new(EmptyQuery);
    }
    if needed + optional == 0 {
        // Only exclusions: start from every document.
        clauses.push((Occur::Must, ConstantQuery::boxed(Box::new(AllQuery), 0.0)));
    }
    // Without anything else at least one of the optional ones is needed.
    let required = if needed == 0 && optional > 0 { required.max(1) } else { required };
    bool_of(clauses, required)
}

/// The matches of `query`, better if they match any of `beside` as well.
pub(super) fn with_beside(query: Box<dyn Query>, beside: Vec<Box<dyn Query>>) -> Box<dyn Query> {
    if beside.is_empty() {
        return query;
    }
    let beside = beside.into_iter().map(|query| (Occur::Should, query));
    bool_of([(Occur::Must, query)].into_iter().chain(beside).collect(), 0)
}

/// An error in a clause of a `bool`, told as one in the `bool`.
fn in_field(key: &str, error: Error) -> Error {
    match error {
        Error::Problem(problem) if problem.kind != ON_SHARDS && problem.kind != super::UNMAPPED => {
            let why = format!("[bool] failed to parse field [{key}]");
            Problem::bad("x_content_parse_exception", why).because(*problem).into()
        }
        other => other,
    }
}

/// `positive`, with the scores of documents that match `negative` as well
/// multiplied by `factor`.
#[derive(Debug, Clone)]
pub(super) struct DemotingQuery {
    pub positive: Arc<dyn Query>,
    negative: Arc<dyn Query>,
    factor: Score,
}

impl DemotingQuery {
    /// With `boost` for what comes out.
    pub fn boosted(&self, scoring: EnableScoring<'_>, boost: Score) -> tantivy::Result<Box<dyn Weight>> {
        let scored = scoring.is_scoring_enabled();
        let positive = self.positive.weight(scoring)?;
        if !scored {
            return Ok(positive);
        }
        let negative = self.negative.weight(unscored(scoring))?;
        let may_fail = may_fail(&*self.negative);
        let weight = DemotingWeight { positive, negative, may_fail, factor: self.factor };
        Ok(match asks_script(&*self.positive) {
            true if boost == 1.0 => Box::new(SteppingWeight(weight)),
            true => Box::new(BoostWeight::new(Box::new(SteppingWeight(weight)), boost)),
            false => Box::new(Straight { weight, boost }),
        })
    }
}

impl Query for DemotingQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        self.boosted(scoring, 1.0)
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.positive.query_terms(visitor);
        self.negative.query_terms(visitor);
    }
}

struct DemotingWeight {
    positive: Box<dyn Weight>,
    negative: Box<dyn Weight>,
    /// Whether a document may be a problem to `negative`.
    may_fail: bool,
    factor: Score,
}

/// Where no script says what matches `positive`. It is left to that how its
/// documents are gone through then, which it may do in blocks.
struct Straight {
    weight: DemotingWeight,
    boost: Score,
}

impl Weight for Straight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        // What functions in it add to a score is boosted as well.
        let positive = self.weight.positive.scorer(segment, 1.0)?;
        Ok(Box::new(DemotingScorer { positive, scores: self.weight.scores(segment, boost * self.boost)? }))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let inner = explained(&self.weight, segment, doc)?;
        if self.boost == 1.0 {
            return Ok(inner);
        }
        // As for any other query with a boost.
        let what = format!("Boost x{} of ...", self.boost);
        let mut out = Explanation::new_with_string(what, inner.value() * self.boost);
        out.add_detail(inner);
        Ok(out)
    }

    fn count(&self, segment: &SegmentReader) -> tantivy::Result<u32> {
        self.weight.positive.count(segment)
    }

    fn for_each(
        &self,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        let mut scores = self.weight.scores(segment, self.boost)?;
        self.weight.positive.for_each(segment, &mut |doc, score| callback(doc, scores.of(doc, score)))
    }

    fn for_each_no_score(
        &self,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        self.weight.positive.for_each_no_score(segment, callback)
    }

    fn for_each_pruning(
        &self,
        mut threshold: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let mut scores = self.weight.scores(segment, self.boost)?;
        // Who is demoted has no more than before, so that the score before
        // tells who cannot do. A bit less is asked for as scores are rounded.
        let boost = self.boost;
        let before = move |threshold: Score| match threshold > 0.0 {
            _ if boost == 1.0 => threshold,
            true => threshold / boost * (1.0 - 4.0 * Score::EPSILON),
            false => Score::MIN,
        };
        let first = before(threshold);
        let mut look = |doc, score| {
            let score = scores.of(doc, score);
            if score > threshold {
                threshold = callback(doc, score);
            }
            before(threshold)
        };
        // But the factor may be one that promotes. And whether a request fails
        // must not depend on how many hits it asks for.
        match self.weight.factor <= 1.0 && boost > 0.0 && !self.weight.may_fail {
            true => self.weight.positive.for_each_pruning(first, segment, &mut look),
            false => self.weight.positive.for_each(segment, &mut |doc, score| _ = look(doc, score)),
        }
    }
}

/// What becomes of the scores of `positive`.
struct Demoted {
    negative: Among,
    /// What is wrong with a deleted document is of no interest. Not known
    /// where nothing may be wrong.
    alive: Option<AliveBitSet>,
    factor: Score,
    boost: Score,
}

impl Demoted {
    /// Documents are asked for in their order.
    fn of(&mut self, doc: DocId, score: Score) -> Score {
        let is_alive = self.alive.as_ref().is_none_or(|alive| alive.is_alive(doc));
        self.boost * if is_alive && self.negative.has(doc) { score * self.factor } else { score }
    }
}

impl DemotingWeight {
    fn scores(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Demoted> {
        let negative = Among::most(self.negative.scorer(segment, 1.0)?);
        let alive = segment.alive_bitset().filter(|_| self.may_fail).cloned();
        Ok(Demoted { negative, alive, factor: self.factor, boost })
    }
}

struct DemotingScorer {
    positive: Box<dyn Scorer>,
    scores: Demoted,
}

impl DocSet for DemotingScorer {
    fn advance(&mut self) -> DocId {
        self.positive.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.positive.seek(target)
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        self.positive.seek_danger(target)
    }

    fn doc(&self) -> DocId {
        self.positive.doc()
    }

    fn size_hint(&self) -> u32 {
        self.positive.size_hint()
    }

    fn cost(&self) -> u64 {
        self.positive.cost()
    }
}

impl Scorer for DemotingScorer {
    fn score(&mut self) -> Score {
        let doc = self.positive.doc();
        self.scores.of(doc, self.positive.score())
    }
}

struct DemotingSteps<C> {
    positive: C,
    scores: Demoted,
    at: DocId,
}

impl Stepping for DemotingWeight {
    type Steps<C: Clause> = DemotingSteps<C>;

    fn asks_script(&self) -> bool {
        true
    }

    fn on<C: Clause>(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<DemotingSteps<C>> {
        let positive = C::of(self.positive.scorer(segment, 1.0)?);
        Ok(DemotingSteps { positive, scores: self.scores(segment, boost)?, at: 0 })
    }

    fn explain<C: Clause>(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        mut steps: DemotingSteps<C>,
    ) -> tantivy::Result<Explanation> {
        let positive = self.positive.explain(segment, doc)?;
        if !steps.scores.negative.has(doc) {
            return Ok(positive);
        }
        let mut out = Explanation::new("product of:", positive.value() * self.factor);
        out.add_detail(positive);
        out.add_const("negative_boost, as [negative] matches", self.factor);
        Ok(out)
    }
}

impl<C: TwoSteps> TwoSteps for DemotingSteps<C> {
    fn propose(&mut self, target: DocId) -> DocId {
        self.at = self.positive.propose(target);
        self.at
    }

    fn follow(&mut self) {
        self.positive.follow();
    }

    fn confirm(&mut self) -> bool {
        self.positive.confirm()
    }

    fn score(&mut self) -> Score {
        self.scores.of(self.at, self.positive.score())
    }

    fn size_hint(&self) -> u32 {
        self.positive.size_hint()
    }

    fn cost(&self) -> u64 {
        self.positive.cost()
    }
}
