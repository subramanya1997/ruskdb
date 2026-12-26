//! Clauses made of other clauses.

use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use serde_json::Value;
use tantivy::query::{
    AllQuery, BooleanQuery, EmptyQuery, EnableScoring, Explanation, Occur, Query, Scorer, Weight,
};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term};

use super::Building;
use super::constant::{ConstantQuery, everything_scored, unscored};
use super::options::{Minimum, ON_SHARDS, Options, token, unreadable};
use super::scripts::asks_script;
use super::telling::BestOf;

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
        let shown = self.shown.borrow().len();
        let mut must_not = clauses_of("must_not")?;
        must_not.extend(clauses_of("mustNot")?);
        // There is nothing to show of what is not there.
        self.shown.borrow_mut().truncate(shown);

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
    // A script is not to see what another clause leaves out. The clauses are
    // asked in their order about where to begin, but about what they exclude
    // only after that.
    let asks = |(_, query): &(Occur, Box<dyn Query>)| asks_script(&**query);
    if clauses.iter().any(|clause| clause.0 != Occur::MustNot && asks(clause)) {
        clauses =
            clauses.into_iter().map(|clause| if asks(&clause) { clause } else { sooner(clause) }).collect();
        clauses.sort_by_key(asks);
    }
    Box::new(BooleanQuery::with_minimum_required_clauses(clauses, required))
}

/// An exclusion as something that documents have to match.
fn sooner((occur, query): (Occur, Box<dyn Query>)) -> (Occur, Box<dyn Query>) {
    match occur {
        Occur::MustNot => (Occur::Must, ConstantQuery::boxed(Box::new(AllBut(query)), 0.0)),
        _ => (occur, query),
    }
}

/// The clause of a `bool` that [`sooner`] may have made this one from.
pub(crate) fn as_asked((occur, query): &(Occur, Box<dyn Query>)) -> (Occur, &dyn Query) {
    let filter = query.downcast_ref::<ConstantQuery>().map(ConstantQuery::inner);
    match filter.and_then(|filter| filter.downcast_ref::<AllBut>()) {
        Some(AllBut(excluded)) => (Occur::MustNot, &**excluded),
        None => (*occur, &**query),
    }
}

/// All documents that a query does not match, whose terms are of no interest.
#[derive(Debug)]
struct AllBut(Box<dyn Query>);

impl Clone for AllBut {
    fn clone(&self) -> Self {
        Self(self.0.box_clone())
    }
}

impl Query for AllBut {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let clauses = vec![(Occur::Must, Box::new(AllQuery) as _), (Occur::MustNot, self.0.box_clone())];
        BooleanQuery::new(clauses).weight(unscored(scoring))
    }
}

/// The matches of `query`, better if they match any of `beside` as well.
pub(super) fn with_beside(query: Box<dyn Query>, beside: Vec<Box<dyn Query>>) -> Box<dyn Query> {
    if beside.is_empty() {
        return query;
    }
    let beside = beside.into_iter().map(|query| (Occur::Should, query));
    Box::new(BooleanQuery::new([(Occur::Must, query)].into_iter().chain(beside).collect()))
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

impl Query for DemotingQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let scored = scoring.is_scoring_enabled();
        let positive = self.positive.weight(scoring)?;
        if !scored {
            return Ok(positive);
        }
        let negative = self.negative.weight(unscored(scoring))?;
        Ok(Box::new(DemotingWeight { positive, negative, factor: self.factor }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.positive.query_terms(visitor);
        self.negative.query_terms(visitor);
    }
}

struct DemotingWeight {
    positive: Box<dyn Weight>,
    negative: Box<dyn Weight>,
    factor: Score,
}

impl Weight for DemotingWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let positive = self.positive.scorer(reader, boost)?;
        let negative = self.negative.scorer(reader, 1.0)?;
        Ok(Box::new(DemotingScorer { positive, negative, factor: self.factor }))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let positive = self.positive.explain(reader, doc)?;
        let mut negative = self.negative.scorer(reader, 1.0)?;
        if !(negative.doc() <= doc && negative.seek(doc) == doc) {
            return Ok(positive);
        }
        let mut out = Explanation::new("product of:", positive.value() * self.factor);
        out.add_detail(positive);
        out.add_const("negative_boost, as [negative] matches", self.factor);
        Ok(out)
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        self.positive.count(reader)
    }
}

struct DemotingScorer {
    positive: Box<dyn Scorer>,
    negative: Box<dyn Scorer>,
    factor: Score,
}

impl DocSet for DemotingScorer {
    fn advance(&mut self) -> DocId {
        self.positive.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.positive.seek(target)
    }

    fn doc(&self) -> DocId {
        self.positive.doc()
    }

    fn size_hint(&self) -> u32 {
        self.positive.size_hint()
    }
}

impl Scorer for DemotingScorer {
    fn score(&mut self) -> Score {
        let doc = self.positive.doc();
        let score = self.positive.score();
        let matches = self.negative.doc() <= doc && self.negative.seek(doc) == doc;
        if matches { score * self.factor } else { score }
    }
}
