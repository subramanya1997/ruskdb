//! Clauses that ask a script: which documents match, or what they score.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_script::{Asked, Context};
use serde_json::Value;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{BooleanQuery, ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED, Term};

use super::constant::{ConstantQuery, no_match, unscored};
use super::covering::CoveringQuery;
use super::functions::FunctionScoreQuery;
use super::options::{Options, illegal, on_shard, token, unreadable};
use super::word_stats::{Words, WordsHere};
use super::{Building, Occasion, QueryBuilder};
use crate::scripts::{Ready, Run};
use crate::together::{Choice, Together};

/// What running a script on a document costs, compared to finding the
/// document in a list.
pub(super) const COST: u64 = 1000;

fn malformed(reason: String) -> Error {
    Problem::bad("x_content_parse_exception", reason).into()
}

fn uncreated(why: Problem) -> Error {
    let reason = format!("failed to create query: {}", why.reason);
    on_shard(Problem::bad("query_shard_exception", reason).because(why))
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

/// Whether a script has a say in what a query finds.
pub(super) fn asks_script(query: &dyn Query) -> bool {
    if let Some(query) = query.downcast_ref::<BooleanQuery>() {
        query.clauses().iter().any(|(_, clause)| asks_script(&**clause))
    } else if let Some(query) = query.downcast_ref::<ConstantQuery>() {
        asks_script(query.inner())
    } else if let Some(query) = query.downcast_ref::<ScriptScoreQuery>() {
        query.min_score.is_some() || asks_script(query.inner())
    } else if let Some(query) = query.downcast_ref::<FunctionScoreQuery>() {
        query.asks_script()
    } else if let Some(query) = query.downcast_ref::<CoveringQuery>() {
        query.asks_script()
    } else {
        query.is::<ScriptQuery>()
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
        Ok(Self::of(script.map_err(uncreated)?, &occasion.together))
    }

    fn of(script: Ready, together: &Arc<Together>) -> Self {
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
        Ok(Box::new(ScriptScoreWeight {
            inner: self.query.weight(scoring)?,
            script,
            min_score: self.min_score,
            boost: if scored { self.boost } else { 1.0 },
        }))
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
}

impl ScriptScoreWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<ScriptScorer> {
        Ok(ScriptScorer {
            inner: self.inner.scorer(segment, 1.0)?,
            run: self.script.on(segment)?,
            script: self.script.clone(),
            min_score: self.min_score,
            boost: self.boost * boost,
            known: None,
        })
    }
}

impl Weight for ScriptScoreWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut scorer = self.open(segment, boost)?;
        scorer.settle();
        Ok(Box::new(scorer))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.open(segment, 1.0)?;
        if scorer.inner.doc() > doc || scorer.inner.seek(doc) != doc {
            return Err(no_match(doc));
        }
        let Scored { given, boosted } = scorer.scored();
        if self.min_score.is_some_and(|least| boosted < least) {
            return Err(no_match(doc));
        }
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

struct ScriptScorer {
    inner: Box<dyn Scorer>,
    run: ScoreRun,
    script: ScoreScript,
    min_score: Option<Score>,
    boost: Score,
    /// About the document it is at, once somebody has asked.
    known: Option<Scored>,
}

impl ScriptScorer {
    fn scored(&mut self) -> Scored {
        if let Some(scored) = self.known {
            return scored;
        }
        let doc = self.inner.doc();
        let before = if self.script.needs_score() { self.inner.score() } else { 0.0 };
        let given = self.run.score(doc, before) as Score;
        let mut scored = Scored { given, boosted: given * self.boost };
        if scored.boosted < 0.0 || scored.boosted.is_nan() {
            let told = if self.min_score.is_some() { given } else { scored.boosted };
            self.script.refuse_score(told, doc);
            scored = Scored { given: 0.0, boosted: 0.0 };
        }
        *self.known.insert(scored)
    }

    /// Moves on to the next document that scores enough, if this one does
    /// not.
    fn settle(&mut self) -> DocId {
        self.known = None;
        if let Some(least) = self.min_score {
            while self.doc() != TERMINATED && self.scored().boosted < least {
                self.inner.advance();
                self.known = None;
            }
        }
        self.doc()
    }
}

impl DocSet for ScriptScorer {
    fn advance(&mut self) -> DocId {
        self.inner.advance();
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() >= target {
            return self.doc();
        }
        self.inner.seek(target);
        self.settle()
    }

    fn doc(&self) -> DocId {
        if self.run.is_over() { TERMINATED } else { self.inner.doc() }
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

impl Scorer for ScriptScorer {
    fn score(&mut self) -> Score {
        self.scored().boosted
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
        Ok(Box::new(ScriptWeight(self.0.clone())))
    }
}

struct ScriptWeight(Ready);

impl Weight for ScriptWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(ConstScorer::new(Matches::new(&self.0, segment), boost)))
    }

    fn scorer_danger(
        &self,
        segment: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let mut matches = Matches::new(&self.0, segment);
        let found = matches.seek_danger(target);
        Ok((found, Box::new(ConstScorer::new(matches, boost))))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        match Matches::new(&self.0, segment).seek_danger(doc) {
            SeekDangerResult::Found => Ok(Explanation::new("a script says yes", 1.0)),
            SeekDangerResult::SeekLowerBound(_) => Err(no_match(doc)),
        }
    }
}

/// Runs the script on no document before it has to. Among other clauses it
/// is asked last, about what all of them have found: people rely on it not to
/// see the documents that another clause excludes.
struct Matches {
    run: RefCell<Run>,
    alive: Option<AliveBitSet>,
    /// Documents before this one are of no interest any more.
    at: Cell<DocId>,
    /// Whether that one is known to match.
    is_match: Cell<bool>,
    end: DocId,
}

impl Matches {
    fn new(script: &Ready, segment: &SegmentReader) -> Self {
        Self {
            run: RefCell::new(script.on(segment)),
            alive: segment.alive_bitset().cloned(),
            at: Cell::new(0),
            is_match: Cell::new(false),
            end: segment.max_doc(),
        }
    }

    fn has(&self, doc: DocId) -> bool {
        self.alive.as_ref().is_none_or(|alive| alive.is_alive(doc))
            && self.run.borrow_mut().on(doc, |env| env.run_bool()).unwrap_or(false)
    }

    fn go_to(&self, doc: DocId, is_match: bool) {
        self.at.set(doc);
        self.is_match.set(is_match);
    }

    /// Finds the next match, unless it is there.
    fn settle(&self) -> DocId {
        while !self.is_match.get() {
            let doc = self.at.get();
            if doc >= self.end || self.run.borrow().is_over() {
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

impl DocSet for Matches {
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
        if target >= self.end || self.run.borrow().is_over() {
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
