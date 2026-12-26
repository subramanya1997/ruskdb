//! Clauses that ask a script: which documents match, or what they score.

use std::fmt;
use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_script::{Asked, Context};
use serde_json::Value;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{EnableScoring, Explanation, Query, Weight};
use tantivy::{DocId, Score, SegmentReader, TERMINATED, Term};

use super::compound::DemotingQuery;
use super::constant::{ConstantQuery, unscored};
use super::covering::CoveringQuery;
use super::distance;
use super::functions::FunctionScoreQuery;
use super::guarded::clauses_of;
use super::options::{Options, illegal, token, uncreated, unreadable};
use super::runtime::RuntimeQuery;
use super::telling::{BestOf, Boosted};
use super::two_steps::{COST, Clause, Judge, Judged, Judging, Stepping, SteppingWeight, TwoSteps};
use super::word_stats::{Words, WordsHere};
use super::{Building, Occasion, QueryBuilder};
use crate::nested::inside::InsideQuery;
use crate::nested::query::NestedQuery;
use crate::scripts::{Ready, Run};
use crate::together::{Choice, Together};

fn malformed(reason: String) -> Error {
    Problem::bad("x_content_parse_exception", reason).into()
}

impl Building<'_> {
    pub(super) fn compiled(&self, asked: Asked, context: Context) -> Result<Ready> {
        Ready::new(asked, context, &self.index.fields, self.occasion).map_err(uncreated)
    }

    /// A script that scores documents. `value` is what stands under `script`,
    /// and `parser` names the clause in errors about its shape.
    pub(super) fn score_script(&self, parser: &str, value: &Value) -> Result<ScoreScript> {
        let script = self.compiled(Asked::read_field(parser, "script", value)?, Context::Score)?;
        Ok(ScoreScript::of(script, self.splits()))
    }

    pub(super) fn script_score(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("script_score", body)?;
        let known = ["query", "script", "min_score", "boost", "_name"];
        if let Some((key, _)) = options.iter().find(|(key, _)| !known.contains(&key.as_str())) {
            return Err(malformed(format!("[script_score] unknown field [{key}]")));
        }
        let query = self.inner(&options, "query")?;
        let (query, script) = match (query, options.get("script")) {
            (_, Some(script)) if !script.is_object() => {
                let given = token(script);
                let reason = format!("[script_score] script doesn't support values of type: {given}");
                return Err(malformed(reason));
            }
            (Some(query), Some(script)) => (query, script),
            (None, Some(_)) => return Err(illegal("Required [query]")),
            (Some(_), None) => return Err(illegal("Required [script]")),
            (None, None) => return Err(illegal("Required [query, script]")),
        };
        let query = ScriptScoreQuery {
            query: query.into(),
            script: self.score_script("script_score", script)?,
            min_score: options.float("min_score")?,
            boost: 1.0,
        };
        if query.min_score.is_some() {
            // Counting goes by scores too, and has to come to the same ones.
            self.splits().need();
        }
        self.finish(&options, Box::new(query))
    }

    pub(super) fn script(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("script", body)?;
        if matches!(options.get("script"), Some(Value::Array(_))) {
            return Err(unreadable(
                "[script] query does not support an array of scripts. Use a bool query with a clause per script \
                 instead.",
            ));
        }
        options.only(&["script"])?;
        let asked = match options.get("script") {
            None => return Err(unreadable("script must be provided with a [script] filter")),
            Some(script) => crate::request::script(script)?,
        };
        let query = ScriptQuery(self.compiled(asked, Context::Filter)?);
        self.finish(&options, ConstantQuery::boxed(Box::new(query), 1.0))
    }
}

/// Whether a script has a say in what a query finds. The scorers of all these
/// have [`TwoSteps`], and a query that is made of others has to know.
pub(crate) fn asks_script(query: &dyn Query) -> bool {
    asks(query, false)
}

/// Whether finding out what a query finds may go wrong with a document, as
/// it does where a script or a function cannot make sense of it.
pub(super) fn may_fail(query: &dyn Query) -> bool {
    asks(query, true)
}

/// Whether a script, or a function if these count as well, has a say in what
/// a query finds.
fn asks(query: &dyn Query, functions: bool) -> bool {
    let asks = |query: &dyn Query| asks(query, functions);
    if let Some((clauses, _)) = clauses_of(query) {
        clauses.iter().any(|(_, clause)| asks(&**clause))
    } else if let Some(query) = query.downcast_ref::<BestOf>() {
        query.each().any(asks)
    } else if let Some(query) = query.downcast_ref::<Boosted>() {
        asks(query.inner())
    } else if let Some(query) = query.downcast_ref::<DemotingQuery>() {
        asks(&*query.positive)
    } else if let Some(query) = query.downcast_ref::<ConstantQuery>() {
        asks(query.inner())
    } else if let Some(query) = query.downcast_ref::<ScriptScoreQuery>() {
        query.min_score.is_some() || asks(query.inner())
    } else if let Some(query) = query.downcast_ref::<NestedQuery>() {
        asks(&*query.objects)
    } else if let Some(query) = query.downcast_ref::<InsideQuery>() {
        asks(&*query.around)
    } else if let Some(query) = query.downcast_ref::<FunctionScoreQuery>() {
        query.asks_script() || functions && (query.has_least() || asks(query.inner()))
    } else if let Some(query) = query.downcast_ref::<CoveringQuery>() {
        query.asks_script() || query.each().any(asks)
    } else {
        query.is::<ScriptQuery>() || query.is::<RuntimeQuery>() || distance::asks_script(query)
    }
}

/// A script that scores documents.
#[derive(Debug, Clone)]
pub(crate) struct ScoreScript {
    script: Ready,
    together: Arc<Together>,
    /// The words of its query and how common they are, if it asks.
    counted: Option<Choice<Words>>,
    words: Option<Arc<Words>>,
}

impl fmt::Display for ScoreScript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.script.fmt(f)
    }
}

impl ScoreScript {
    /// For use outside of a query.
    pub fn new(asked: &Asked, builder: &QueryBuilder, occasion: &Occasion) -> Result<Self> {
        let script = Ready::new(asked.clone(), Context::Score, builder.fields(), occasion);
        Ok(Self::of(script.map_err(uncreated)?, &builder.among(occasion)))
    }

    pub fn of(script: Ready, together: &Arc<Together>) -> Self {
        let counted = script.script().uses().term_stats.then(|| together.choice());
        Self { script, together: together.clone(), counted, words: None }
    }

    /// Whether it looks at the score a document has without it.
    pub fn needs_score(&self) -> bool {
        self.script.script().uses().score
    }

    /// The same script for the matches of `query` in a split, whose words it
    /// may ask about.
    pub fn about(&self, query: &dyn Query, scoring: EnableScoring<'_>) -> tantivy::Result<Self> {
        let words = match (&self.counted, scoring.searcher()) {
            (Some(counted), Some(searcher)) => {
                let statistics = self.together.statistics(searcher);
                Some(counted.of(searcher, |segments| Words::of(query, statistics, segments))?)
            }
            _ => None,
        };
        Ok(Self { words, ..self.clone() })
    }

    pub fn on(&self, segment: &SegmentReader) -> tantivy::Result<ScoreRun> {
        Ok(ScoreRun {
            run: self.script.on(segment),
            words: self.words.as_ref().map(|words| words.on(segment)).transpose()?,
            alive: segment.alive_bitset().cloned(),
        })
    }

    /// Ends the search because of a score that is none.
    pub fn refuse(&self, problem: Problem) {
        self.script.mishap().set(problem);
    }

    /// The same for one that is less than nothing or no number.
    pub fn refuse_score(&self, score: Score, doc: DocId) {
        let reason = format!(
            "script_score script returned an invalid score [{score:?}] for doc [{doc}]. Must be a non-negative \
             score!"
        );
        self.refuse(Problem::bad("illegal_argument_exception", reason));
    }
}

/// The scores a script gives the documents of a segment, which are asked for
/// in their order.
pub(crate) struct ScoreRun {
    run: Run,
    words: Option<WordsHere>,
    alive: Option<AliveBitSet>,
}

impl ScoreRun {
    /// The score of a document that has another one without the script. It is
    /// zero after a mishap, and for documents that are deleted: nobody wants
    /// to hear what is wrong with those.
    pub fn score(&mut self, doc: DocId, score: Score) -> f64 {
        if self.alive.as_ref().is_some_and(|alive| alive.is_deleted(doc)) {
            return 0.0;
        }
        let stats = self.words.as_mut().map(|words| words.stats(doc));
        let run = self.run.on(doc, |env| {
            if let Some(stats) = &stats {
                env.set_term_stats(stats);
            }
            env.set_score(f64::from(score));
            env.run_double()
        });
        run.unwrap_or(0.0)
    }

    /// Whether the search has come to an end.
    pub fn is_over(&self) -> bool {
        self.run.is_over()
    }
}

/// The matches of a query with the scores a script gives them.
#[derive(Debug, Clone)]
pub(crate) struct ScriptScoreQuery {
    query: Arc<dyn Query>,
    script: ScoreScript,
    min_score: Option<Score>,
    boost: Score,
}

impl ScriptScoreQuery {
    pub fn boosted(&self, boost: Score) -> Box<dyn Query> {
        Box::new(Self { boost: self.boost * boost, ..self.clone() })
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.query
    }

    pub fn script(&self) -> &ScoreScript {
        &self.script
    }

    pub fn boost(&self) -> Score {
        self.boost
    }
}

impl Query for ScriptScoreQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let scored = scoring.is_scoring_enabled();
        // Scores also decide on what matches where there is a least one.
        if !scored && self.min_score.is_none() {
            return self.query.weight(scoring);
        }
        if scored && self.boost == 0.0 {
            // As good as a filter, in which nothing is boosted.
            return ConstantQuery::boxed(Box::new(self.clone()), 0.0).weight(scoring);
        }
        let script = self.script.about(self.inner(), scoring)?;
        let scoring = match scoring {
            scoring if !script.needs_score() => unscored(scoring),
            EnableScoring::Disabled { searcher_opt: Some(searcher), .. } => {
                let statistics = self.script.together.statistics(searcher);
                EnableScoring::enabled_from_statistics_provider(statistics, searcher)
            }
            scoring => scoring,
        };
        Ok(Box::new(SteppingWeight(ScriptScoreWeight {
            inner: self.query.weight(scoring)?,
            script,
            min_score: self.min_score,
            boost: if scored { self.boost } else { 1.0 },
            asks_script: asks_script(self),
        })))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct ScriptScoreWeight {
    inner: Box<dyn Weight>,
    script: ScoreScript,
    min_score: Option<Score>,
    boost: Score,
    asks_script: bool,
}

impl Stepping for ScriptScoreWeight {
    type Steps<C: Clause> = ScriptScoreSteps<C>;

    fn asks_script(&self) -> bool {
        self.asks_script
    }

    fn on<C: Clause>(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<ScriptScoreSteps<C>> {
        Ok(ScriptScoreSteps {
            inner: C::of(self.inner.scorer(segment, 1.0)?),
            run: self.script.on(segment)?,
            script: self.script.clone(),
            min_score: self.min_score,
            boost: self.boost * boost,
            at: 0,
            known: None,
        })
    }

    fn explain<C: Clause>(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        mut steps: ScriptScoreSteps<C>,
    ) -> tantivy::Result<Explanation> {
        let Scored { given, boosted } = steps.scored();
        let what = format!("script score function, computed with script:\"{}\"", self.script);
        let mut explanation = Explanation::new_with_string(what, given);
        if self.script.needs_score() {
            let inner = self.inner.explain(segment, doc)?;
            let mut before = Explanation::new("_score: ", inner.value());
            before.add_detail(inner);
            explanation.add_detail(before);
        }
        if self.boost == 1.0 {
            return Ok(explanation);
        }
        let mut product = Explanation::new("Boosted score, product of:", boosted);
        product.add_const("boost", self.boost);
        product.add_detail(explanation);
        Ok(product)
    }
}

/// What a script makes of a document, and what that is worth.
#[derive(Clone, Copy)]
struct Scored {
    given: Score,
    boosted: Score,
}

struct ScriptScoreSteps<C> {
    inner: C,
    run: ScoreRun,
    script: ScoreScript,
    min_score: Option<Score>,
    boost: Score,
    at: DocId,
    /// About the document it is at, once somebody has asked.
    known: Option<Scored>,
}

impl<C: TwoSteps> ScriptScoreSteps<C> {
    fn scored(&mut self) -> Scored {
        if let Some(scored) = self.known {
            return scored;
        }
        let before = if self.script.needs_score() { self.inner.score() } else { 0.0 };
        let given = self.run.score(self.at, before) as Score;
        let mut scored = Scored { given, boosted: given * self.boost };
        if scored.boosted < 0.0 || scored.boosted.is_nan() {
            let told = if self.min_score.is_some() { given } else { scored.boosted };
            self.script.refuse_score(told, self.at);
            scored = Scored { given: 0.0, boosted: 0.0 };
        }
        *self.known.insert(scored)
    }
}

impl<C: TwoSteps> TwoSteps for ScriptScoreSteps<C> {
    fn propose(&mut self, target: DocId) -> DocId {
        self.known = None;
        self.at = if self.run.is_over() { TERMINATED } else { self.inner.propose(target) };
        self.at
    }

    fn follow(&mut self) {
        self.inner.follow();
    }

    fn confirm(&mut self) -> bool {
        self.inner.confirm() && self.min_score.is_none_or(|least| self.scored().boosted >= least)
    }

    fn score(&mut self) -> Score {
        self.scored().boosted
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        match self.min_score {
            Some(_) => self.inner.cost().saturating_mul(COST),
            None => self.inner.cost(),
        }
    }
}

/// The documents a script says yes to.
#[derive(Debug, Clone)]
pub(crate) struct ScriptQuery(Ready);

impl fmt::Display for ScriptQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ScriptQuery({})", self.0)
    }
}

impl Query for ScriptQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(SteppingWeight(Judged(self.0.clone()))))
    }
}

impl Judging for Ready {
    type Judge = Run;

    fn on(&self, segment: &SegmentReader) -> Run {
        self.on(segment)
    }
}

impl Judge for Run {
    fn accepts(&mut self, doc: DocId) -> bool {
        self.on(doc, |env| env.run_bool()).unwrap_or(false)
    }

    fn is_over(&self) -> bool {
        self.is_over()
    }
}
