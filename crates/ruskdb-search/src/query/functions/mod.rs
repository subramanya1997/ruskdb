//! `function_score`: the scores of a query, changed by functions that look at
//! each document it finds.

mod decay;
mod factor;
mod numbers;
mod parse;
mod random;

use std::fmt;
use std::sync::Arc;

use ruskdb_common::Problem;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::Schema;
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED, Term};

use self::decay::{Decay, DecayHere};
use self::factor::{Factor, FactorHere};
pub(super) use self::numbers::{FieldColumn, Numbers};
use self::random::{Random, RandomHere};
use super::constant::{no_match, unscored};
use super::mishap::Mishap;
use super::pattern::boosted;
use super::scripts::{ScoreRun, ScoreScript, asks_script};
use crate::aggs::java_double;
use crate::describe::describe;
use crate::together::Together;

/// What a document counts for, whatever its score.
#[derive(Debug, Clone)]
enum Function {
    /// Of which only the weight counts.
    One,
    Factor(Factor),
    Decay(Decay),
    Random(Random),
    Script(ScoreScript),
}

#[derive(Debug, Clone)]
struct Part {
    /// The documents it goes for, if not all.
    filter: Option<Arc<dyn Query>>,
    function: Function,
    weight: Option<f32>,
}

/// How the functions of a document become one factor.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ScoreMode {
    First,
    Multiply,
    Sum,
    Avg,
    Max,
    Min,
}

/// How that and the score of the query become one score.
#[derive(Debug, Clone, Copy, PartialEq)]
enum BoostMode {
    Multiply,
    Replace,
    Sum,
    Avg,
    Max,
    Min,
}

impl BoostMode {
    fn join(self, score: Score, factor: f64) -> Score {
        let score = f64::from(score);
        (match self {
            Self::Multiply => score * factor,
            Self::Replace => factor,
            Self::Sum => score + factor,
            Self::Avg => (score + factor) / 2.0,
            Self::Max => score.max(factor),
            Self::Min => score.min(factor),
        }) as Score
    }
}

#[derive(Debug, Clone)]
struct Modes {
    /// None for a function that is alone and goes for all documents.
    score: Option<ScoreMode>,
    boost: BoostMode,
    max_boost: f32,
    min_score: Option<f32>,
}

#[derive(Debug, Clone)]
pub(crate) struct FunctionScoreQuery {
    query: Arc<dyn Query>,
    parts: Vec<Part>,
    modes: Modes,
    /// What scores go by where only this asks for them.
    together: Arc<Together>,
    mishap: Mishap,
}

impl FunctionScoreQuery {
    /// A boost goes to the query. The functions count as they are.
    pub fn boosted(&self, boost: Score) -> Box<dyn Query> {
        Box::new(Self { query: boosted(self.query.box_clone(), boost).into(), ..self.clone() })
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.query
    }

    fn filters(&self) -> impl Iterator<Item = &dyn Query> {
        self.parts.iter().filter_map(|part| part.filter.as_deref())
    }

    /// Whether a script has a say in what it finds.
    pub fn asks_script(&self) -> bool {
        let runs_script = |part: &Part| matches!(part.function, Function::Script(_));
        asks_script(self.inner())
            || self.modes.min_score.is_some()
                && (self.parts.iter().any(runs_script) || self.filters().any(asks_script))
    }
}

impl fmt::Display for FunctionScoreQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for part in &self.parts {
            match &part.function {
                Function::One => f.write_str("{weight}")?,
                Function::Factor(factor) => write!(f, "{{{factor}}}")?,
                Function::Decay(decay) => write!(f, "{{{decay}}}")?,
                Function::Random(random) => write!(f, "{{{random}}}")?,
                Function::Script(script) => write!(f, "{{script{script}}}")?,
            }
        }
        Ok(())
    }
}

impl Query for FunctionScoreQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        // Scores also decide on what matches where there is a least one.
        if !scoring.is_scoring_enabled() && self.modes.min_score.is_none() {
            return self.query.weight(scoring);
        }
        let scoring = match scoring {
            EnableScoring::Disabled { searcher_opt: Some(searcher), .. } => {
                let statistics = self.together.statistics(searcher);
                EnableScoring::enabled_from_statistics_provider(statistics, searcher)
            }
            scoring => scoring,
        };
        let mut needs_score = self.parts.is_empty() || self.modes.boost != BoostMode::Replace;
        let mut parts = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            let filter = part.filter.as_ref().map(|filter| filter.weight(unscored(scoring))).transpose()?;
            let mut part = part.clone();
            if let Function::Script(script) = &mut part.function {
                needs_score |= script.needs_score();
                *script = script.about(self.inner(), scoring)?;
            }
            parts.push((part, filter));
        }
        let inner = self.query.weight(if needs_score { scoring } else { unscored(scoring) })?;
        let (modes, mishap) = (self.modes.clone(), self.mishap.clone());
        Ok(Box::new(FunctionScoreWeight { inner, needs_score, parts, modes, mishap }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
        self.parts
            .iter()
            .filter_map(|part| part.filter.as_ref())
            .for_each(|query| query.query_terms(visitor));
    }
}

struct FunctionScoreWeight {
    inner: Box<dyn Weight>,
    /// Whether anybody looks at what the query says.
    needs_score: bool,
    parts: Vec<(Part, Option<Box<dyn Weight>>)>,
    modes: Modes,
    mishap: Mishap,
}

impl FunctionScoreWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<FunctionScorer> {
        let part = |(part, filter): &(Part, Option<Box<dyn Weight>>)| {
            Ok(PartHere {
                filter: filter
                    .as_ref()
                    .map(|filter| Matches::new(filter.scorer(segment, 1.0)?))
                    .transpose()?,
                function: match &part.function {
                    Function::One => Here::One,
                    Function::Factor(factor) => Here::Factor(factor.on(segment)?),
                    Function::Decay(decay) => Here::Decay(decay.on(segment)?),
                    Function::Random(random) => Here::Random(random.on(segment)?),
                    Function::Script(script) => Here::Script(Box::new(script.on(segment)?)),
                },
                weight: part.weight.map(f64::from),
            })
        };
        Ok(FunctionScorer {
            inner: self.inner.scorer(segment, boost)?,
            needs_score: self.needs_score,
            parts: self.parts.iter().map(part).collect::<tantivy::Result<_>>()?,
            modes: self.modes.clone(),
            mishap: self.mishap.clone(),
            alive: segment.alive_bitset().cloned(),
            known: None,
            is_over: false,
        })
    }
}

impl Weight for FunctionScoreWeight {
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
        let score = scorer.scored();
        if self.modes.min_score.is_some_and(|least| score < least) {
            return Err(no_match(doc));
        }
        if self.parts.is_empty() {
            return self.inner.explain(segment, doc);
        }
        let before = scorer.before();
        let Ok(factor) = scorer.factor(doc, before) else { return Err(no_match(doc)) };
        let functions = self.explain_functions(&mut scorer, segment.schema(), doc, (before, factor));
        let most = f64::from(self.modes.max_boost);
        let mut at_most = Explanation::new("min of:", factor.min(most) as Score);
        at_most.add_detail(functions);
        at_most.add_const("maxBoost", self.modes.max_boost);
        let what = match self.modes.boost {
            BoostMode::Replace => return Ok(at_most),
            BoostMode::Multiply => "function score, product of:",
            BoostMode::Sum => "sum of",
            BoostMode::Avg => "avg of",
            BoostMode::Max => "max of",
            BoostMode::Min => "min of",
        };
        let mut both = Explanation::new(what, score);
        both.add_detail(self.inner.explain(segment, doc)?);
        both.add_detail(at_most);
        Ok(both)
    }
}

impl FunctionScoreWeight {
    fn explain_functions(
        &self,
        scorer: &mut FunctionScorer,
        schema: &Schema,
        doc: DocId,
        (score, factor): (Score, f64),
    ) -> Explanation {
        let mut each = Vec::new();
        for ((part, _), here) in self.parts.iter().zip(&mut scorer.parts) {
            if !here.is_about(doc) {
                continue;
            }
            let value = here.function.value(doc, score).unwrap_or(0.0) as Score;
            let mut function = match (&part.function, &mut here.function) {
                (Function::Factor(factor), _) => Explanation::new_with_string(factor.to_string(), value),
                (Function::Decay(decay), Here::Decay(here)) => {
                    let mut out = Explanation::new_with_string(decay.to_string(), value);
                    out.add_detail(Explanation::new_with_string(here.formula(doc), value));
                    out
                }
                (Function::Random(random), _) => Explanation::new_with_string(random.to_string(), value),
                (Function::Script(script), _) => {
                    let what = format!("script score function, computed with script:\"{script}\"");
                    Explanation::new_with_string(what, value)
                }
                _ => Explanation::new("constant score 1.0 - no function provided", 1.0),
            };
            if let Some(weight) = part.weight {
                let mut product = Explanation::new("product of:", value * weight);
                product.add_detail(function);
                product.add_const("weight", weight);
                function = product;
            }
            if let Some(filter) = &part.filter {
                let filter = describe(&**filter, schema).text;
                let mut product = Explanation::new("function score, product of:", function.value());
                product.add_detail(Explanation::new_with_string(format!("match filter: {filter}"), 1.0));
                product.add_detail(function);
                function = product;
            }
            each.push(function);
            if self.modes.score == Some(ScoreMode::First) {
                break;
            }
        }
        match (self.modes.score, each.len()) {
            (_, 0) => Explanation::new("No function matched", factor as Score),
            (None, _) => each.swap_remove(0),
            (Some(mode), _) => {
                let mode = format!("{mode:?}").to_lowercase();
                let what = format!("function score, score mode [{mode}]");
                let mut all = Explanation::new_with_string(what, factor as Score);
                each.into_iter().for_each(|function| all.add_detail(function));
                all
            }
        }
    }
}

/// Tells whether documents, asked for in their order, are among some.
struct Matches {
    docs: Box<dyn Scorer>,
    /// The next of them, or a document before it.
    next: DocId,
    is_match: bool,
}

impl Matches {
    fn new(docs: Box<dyn Scorer>) -> tantivy::Result<Self> {
        let next = docs.doc();
        Ok(Self { docs, next, is_match: next != TERMINATED })
    }

    fn has(&mut self, doc: DocId) -> bool {
        if doc > self.next || (doc == self.next && !self.is_match) {
            (self.next, self.is_match) = match self.docs.seek_danger(doc) {
                SeekDangerResult::Found => (doc, true),
                SeekDangerResult::SeekLowerBound(next) => (next.max(doc + 1), false),
            };
        }
        doc == self.next && self.is_match
    }
}

/// A function on the documents of a segment, which are asked for in their
/// order.
enum Here {
    One,
    Factor(FactorHere),
    Decay(DecayHere),
    Random(RandomHere),
    Script(Box<ScoreRun>),
}

impl Here {
    fn value(&mut self, doc: DocId, score: Score) -> Result<f64, Problem> {
        match self {
            Here::One => Ok(1.0),
            Here::Factor(factor) => factor.value(doc),
            Here::Decay(decay) => Ok(decay.value(doc)),
            Here::Random(random) => random.value(doc),
            Here::Script(run) => {
                let given = run.score(doc, score);
                if given < 0.0 {
                    return Err(Problem::bad(
                        "illegal_argument_exception",
                        format!(
                            "script score function must not produce negative scores, but got: [{}]",
                            java_double(given)
                        ),
                    ));
                }
                Ok(given)
            }
        }
    }
}

struct PartHere {
    filter: Option<Matches>,
    function: Here,
    weight: Option<f64>,
}

impl PartHere {
    fn is_about(&mut self, doc: DocId) -> bool {
        self.filter.as_mut().is_none_or(|filter| filter.has(doc))
    }
}

struct FunctionScorer {
    inner: Box<dyn Scorer>,
    needs_score: bool,
    parts: Vec<PartHere>,
    modes: Modes,
    mishap: Mishap,
    alive: Option<AliveBitSet>,
    /// The score of the document it is at, once somebody has asked.
    known: Option<Score>,
    is_over: bool,
}

impl FunctionScorer {
    /// What the query says about the document it is at.
    fn before(&mut self) -> Score {
        if self.needs_score { self.inner.score() } else { 0.0 }
    }

    /// What the functions together make of a document.
    fn factor(&mut self, doc: DocId, score: Score) -> Result<f64, Problem> {
        let mode = self.modes.score.unwrap_or(ScoreMode::First);
        let (mut all, mut weights) = (None, 0.0);
        for part in &mut self.parts {
            if !part.is_about(doc) {
                continue;
            }
            let weight = part.weight.unwrap_or(1.0);
            let value = part.function.value(doc, score)? * weight;
            weights += weight;
            all = Some(match (all, mode) {
                (None, ScoreMode::First) => return Ok(value),
                (None, _) => value,
                (Some(before), ScoreMode::Max) => f64::max(before, value),
                (Some(before), ScoreMode::Min) => f64::min(before, value),
                (Some(before), ScoreMode::Sum | ScoreMode::Avg) => before + value,
                (Some(before), _) => before * value,
            });
        }
        Ok(match (all, mode) {
            (None, _) => 1.0,
            // Nothing of any weight is as good as nothing.
            (_, ScoreMode::Sum | ScoreMode::Avg) if weights == 0.0 => 1.0,
            (Some(sum), ScoreMode::Avg) => sum / weights,
            (Some(all), _) => all,
        })
    }

    fn score_of(&mut self, doc: DocId) -> Result<Score, Problem> {
        let before = self.before();
        if self.parts.is_empty() {
            return Ok(before);
        }
        let factor = self.factor(doc, before)?;
        // Which would hide what is no number.
        let most = f64::from(self.modes.max_boost);
        let factor = if factor > most { most } else { factor };
        let score = self.modes.boost.join(before, factor);
        if score < 0.0 || score.is_nan() || factor.is_nan() {
            let score = if factor.is_nan() { f32::NAN } else { score };
            let reason = format!(
                "function score query returned an invalid score: {score:?} for doc: {doc}; score must be a \
                 non-negative real number"
            );
            return Err(Problem::bad("illegal_argument_exception", reason));
        }
        Ok(score)
    }

    fn scored(&mut self) -> Score {
        if let Some(score) = self.known {
            return score;
        }
        let doc = self.inner.doc();
        let score = self.score_of(doc).unwrap_or_else(|problem| {
            // Nobody wants to hear what is wrong with a deleted document.
            if self.alive.as_ref().is_none_or(|alive| alive.is_alive(doc)) {
                self.mishap.set(problem);
                self.is_over = true;
            }
            0.0
        });
        *self.known.insert(score)
    }

    /// Moves on to the next document that scores enough, if this one does
    /// not.
    fn settle(&mut self) -> DocId {
        self.known = None;
        if let Some(least) = self.modes.min_score {
            while self.doc() != TERMINATED && self.scored() < least {
                self.inner.advance();
                self.known = None;
            }
        }
        self.doc()
    }
}

impl DocSet for FunctionScorer {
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
        let is_over = |part: &PartHere| matches!(&part.function, Here::Script(run) if run.is_over());
        if self.is_over || self.parts.iter().any(is_over) { TERMINATED } else { self.inner.doc() }
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        let more = if self.modes.min_score.is_some() { 1 + self.parts.len() as u64 } else { 1 };
        self.inner.cost().saturating_mul(more)
    }
}

impl Scorer for FunctionScorer {
    fn score(&mut self) -> Score {
        self.scored()
    }
}
