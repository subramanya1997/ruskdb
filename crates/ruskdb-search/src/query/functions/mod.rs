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
use super::constant::{ConstantQuery, no_match, unscored};
use super::mishap::Mishap;
use super::pattern::boosted;
use super::scripts::{ScoreRun, ScoreScript, asks_script};
use super::two_steps::{Among, Clause, Stepping, SteppingWeight, TwoSteps, explained};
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
        if boost == 0.0 {
            // As good as a filter, in which nothing is boosted.
            return ConstantQuery::boxed(Box::new(self.clone()), 0.0);
        }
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
        asks_script(self.inner()) || self.has_least() && self.runs_script()
    }

    /// Whether scores decide on what it finds.
    pub fn has_least(&self) -> bool {
        self.modes.min_score.is_some()
    }

    /// Whether a script has a say in the scores.
    fn runs_script(&self) -> bool {
        let runs_script = |part: &Part| match &part.function {
            Function::One | Function::Random(_) => false,
            Function::Factor(factor) => factor.is_made(),
            Function::Decay(decay) => decay.is_made(),
            Function::Script(_) => true,
        };
        self.parts.iter().any(runs_script) || self.filters().any(asks_script)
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
        let asks_script = self.asks_script();
        // Whether something matches must not depend on its score. And who runs
        // scripts has to be able to stop anywhere.
        let is_plain = !asks_script && !self.has_least() && !self.runs_script();
        let weight = FunctionScoreWeight { inner, needs_score, parts, modes, mishap, asks_script };
        Ok(if is_plain { Box::new(Straight(weight)) } else { Box::new(SteppingWeight(weight)) })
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
    asks_script: bool,
}

impl Stepping for FunctionScoreWeight {
    type Steps<C: Clause> = FunctionScoreSteps<C>;

    fn asks_script(&self) -> bool {
        self.asks_script
    }

    fn on<C: Clause>(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<FunctionScoreSteps<C>> {
        let inner = C::of(self.inner.scorer(segment, boost)?);
        Ok(FunctionScoreSteps { inner, functions: self.functions(segment)?, at: 0, known: None })
    }

    fn explain<C: Clause>(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        mut steps: FunctionScoreSteps<C>,
    ) -> tantivy::Result<Explanation> {
        let score = steps.scored();
        if self.parts.is_empty() {
            return self.inner.explain(segment, doc);
        }
        let before = steps.before();
        let Ok(factor) = steps.functions.factor(doc, before) else { return Err(no_match(doc)) };
        let functions =
            self.explain_functions(&mut steps.functions.parts, segment.schema(), doc, (before, factor));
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
    fn functions(&self, segment: &SegmentReader) -> tantivy::Result<Functions> {
        let part = |(part, filter): &(Part, Option<Box<dyn Weight>>)| {
            Ok(PartHere {
                filter: filter
                    .as_ref()
                    .map(|filter| filter.scorer(segment, 1.0).map(Among::new))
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
        Ok(Functions {
            needs_score: self.needs_score,
            parts: self.parts.iter().map(part).collect::<tantivy::Result<_>>()?,
            modes: self.modes.clone(),
            mishap: self.mishap.clone(),
            is_over: false,
        })
    }

    fn explain_functions(
        &self,
        parts: &mut [PartHere],
        schema: &Schema,
        doc: DocId,
        (score, factor): (Score, f64),
    ) -> Explanation {
        let mut each = Vec::new();
        for ((part, _), here) in self.parts.iter().zip(parts) {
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
    filter: Option<Among>,
    function: Here,
    weight: Option<f64>,
}

impl PartHere {
    fn is_about(&mut self, doc: DocId) -> bool {
        self.filter.as_mut().is_none_or(|filter| filter.has(doc))
    }
}

/// Where no script is run, and scores have no say in what matches. It is left
/// to the query how its documents are gone through then, which it may do in
/// blocks.
struct Straight(FunctionScoreWeight);

impl Weight for Straight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let inner = self.0.inner.scorer(segment, boost)?;
        let alive = segment.alive_bitset().cloned();
        Ok(Box::new(FunctionScorer { inner, functions: self.0.functions(segment)?, alive, known: None }))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        explained(&self.0, segment, doc)
    }

    fn count(&self, segment: &SegmentReader) -> tantivy::Result<u32> {
        self.0.inner.count(segment)
    }

    fn for_each(
        &self,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        let (mut functions, alive) = (self.0.functions(segment)?, segment.alive_bitset());
        self.0.inner.for_each(segment, &mut |doc, score| {
            if !functions.is_over && alive.is_none_or(|alive| alive.is_alive(doc)) {
                callback(doc, functions.scored(doc, score));
            }
        })
    }

    fn for_each_no_score(
        &self,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        self.0.inner.for_each_no_score(segment, callback)
    }

    fn for_each_pruning(
        &self,
        mut threshold: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        self.for_each(segment, &mut |doc, score| {
            if score > threshold {
                threshold = callback(doc, score);
            }
        })
    }
}

struct FunctionScorer {
    inner: Box<dyn Scorer>,
    functions: Functions,
    alive: Option<AliveBitSet>,
    /// The document that it was asked about last, and its score.
    known: Option<(DocId, Score)>,
}

impl DocSet for FunctionScorer {
    fn advance(&mut self) -> DocId {
        self.inner.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.inner.seek(target)
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        self.inner.seek_danger(target)
    }

    fn doc(&self) -> DocId {
        self.inner.doc()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for FunctionScorer {
    fn score(&mut self) -> Score {
        let doc = self.inner.doc();
        if let Some((_, score)) = self.known.filter(|(known, _)| *known == doc) {
            return score;
        }
        // What is wrong with a deleted document is of no interest.
        if self.functions.is_over || self.alive.as_ref().is_some_and(|alive| alive.is_deleted(doc)) {
            return 0.0;
        }
        let before = if self.functions.needs_score { self.inner.score() } else { 0.0 };
        self.known.insert((doc, self.functions.scored(doc, before))).1
    }
}

/// The functions on the documents of a segment.
struct Functions {
    /// Whether anybody looks at what the query says.
    needs_score: bool,
    parts: Vec<PartHere>,
    modes: Modes,
    mishap: Mishap,
    is_over: bool,
}

impl Functions {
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

    fn score_of(&mut self, doc: DocId, before: Score) -> Result<Score, Problem> {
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

    /// The score of a document of which the query says this much.
    fn scored(&mut self, doc: DocId, before: Score) -> Score {
        self.score_of(doc, before).unwrap_or_else(|problem| {
            self.mishap.set(problem);
            self.is_over = true;
            0.0
        })
    }
}

struct FunctionScoreSteps<C> {
    inner: C,
    functions: Functions,
    at: DocId,
    /// The score of the document it is at, once somebody has asked.
    known: Option<Score>,
}

impl<C: TwoSteps> FunctionScoreSteps<C> {
    /// What the query says about the document it is at.
    fn before(&mut self) -> Score {
        if self.functions.needs_score { self.inner.score() } else { 0.0 }
    }

    fn scored(&mut self) -> Score {
        if let Some(score) = self.known {
            return score;
        }
        let before = self.before();
        *self.known.insert(self.functions.scored(self.at, before))
    }
}

impl<C: TwoSteps> TwoSteps for FunctionScoreSteps<C> {
    fn propose(&mut self, target: DocId) -> DocId {
        self.known = None;
        let is_over = |part: &PartHere| matches!(&part.function, Here::Script(run) if run.is_over());
        self.at = match self.functions.is_over || self.functions.parts.iter().any(is_over) {
            true => TERMINATED,
            false => self.inner.propose(target),
        };
        self.at
    }

    fn follow(&mut self) {
        self.inner.follow();
    }

    fn confirm(&mut self) -> bool {
        self.inner.confirm() && self.functions.modes.min_score.is_none_or(|least| self.scored() >= least)
    }

    fn score(&mut self) -> Score {
        self.scored()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        let functions = &self.functions;
        let more = if functions.modes.min_score.is_some() { 1 + functions.parts.len() as u64 } else { 1 };
        self.inner.cost().saturating_mul(more)
    }
}
