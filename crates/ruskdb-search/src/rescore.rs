//! Scoring the best hits once more, with queries too slow to run on all.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruskdb_common::Result;
use serde_json::{Value, json};
use tantivy::query::{EnableScoring, Query, Scorer, Weight};
use tantivy::schema::Schema;
use tantivy::{DocId, SegmentReader};

use crate::describe::{Described, describe};
use crate::leaf::{SplitStats, err};
use crate::query::scripts::{ScoreRun, ScoreScript};
use crate::query::{Occasion, QueryBuilder};
use crate::request::{Rescore, Rescorer, ScoreMode};
use crate::response::single;
use crate::top::Candidate;

/// One pass over the best hits, ready to run.
pub(crate) struct Pass {
    window: usize,
    by: By,
}

enum By {
    Query { query: Box<dyn Query>, query_weight: f32, rescore_weight: f32, mode: ScoreMode },
    Script(ScoreScript),
}

/// What the score of a hit comes from.
pub(crate) struct Scoring {
    pub query: Box<dyn Query>,
    pub passes: Arc<Vec<Pass>>,
}

/// Makes the passes ready, and adds clauses in them that have a name to
/// `named`.
pub(crate) fn passes(
    asked: &[Rescore],
    builder: &QueryBuilder,
    occasion: &Occasion,
    named: &mut Vec<(String, Box<dyn Query>)>,
) -> Result<Vec<Pass>> {
    let pass = |asked: &Rescore| {
        let by = match &asked.by {
            Rescorer::Script(script) => By::Script(ScoreScript::new(script, builder, occasion)?),
            &Rescorer::Query { ref query, query_weight, rescore_weight, mode } => {
                let built = builder.build_on(query, occasion)?;
                named.extend(built.named);
                By::Query { query: built.query, query_weight, rescore_weight, mode }
            }
        };
        Ok(Pass { window: asked.window, by })
    };
    asked.iter().map(pass).collect()
}

impl Pass {
    /// Its query in words, and how many hits it looks at.
    pub fn described(&self, schema: &Schema) -> (Described, usize) {
        let described = match &self.by {
            By::Query { query, .. } => describe(&**query, schema),
            By::Script(script) => {
                Described::new("ScriptScoreQuery", format!("script_score (*:*, script: {{{script}}}"))
            }
        };
        (described, self.window)
    }

    /// Gets ready for the documents of a split.
    fn begin(&self, split: &SplitStats) -> Result<Begun<'_>> {
        match &self.by {
            By::Query { query, .. } => {
                let scoring = EnableScoring::enabled_from_statistics_provider(split, split.searcher());
                Ok(Begun::Query(query.weight(scoring).map_err(err)?))
            }
            By::Script(script) => Ok(Begun::Script(script)),
        }
    }

    /// The score of a hit from what it was and what it is this time, or from
    /// what it was alone if this pass has nothing to say about it.
    fn combine(&self, first: f32, second: Option<f32>) -> f32 {
        let &By::Query { query_weight, rescore_weight, mode, .. } = &self.by else {
            return second.unwrap_or(first);
        };
        let first = first * query_weight;
        let Some(second) = second.map(|second| second * rescore_weight) else { return first };
        match mode {
            ScoreMode::Total => first + second,
            ScoreMode::Multiply => first * second,
            ScoreMode::Avg => (first + second) / 2.0,
            ScoreMode::Max => first.max(second),
            ScoreMode::Min => first.min(second),
        }
    }
}

enum Begun<'a> {
    Query(Box<dyn Weight>),
    Script(&'a ScoreScript),
}

impl<'a> Begun<'a> {
    fn on(&self, segment: &SegmentReader) -> tantivy::Result<Again<'a>> {
        Ok(match self {
            Begun::Query(weight) => Again::Query(weight.scorer(segment, 1.0)?),
            Begun::Script(script) => Again::Script(script, script.on(segment)?.into()),
        })
    }
}

/// Scores documents of one segment again, which it takes in their order.
enum Again<'a> {
    Query(Box<dyn Scorer>),
    Script(&'a ScoreScript, Box<ScoreRun>),
}

impl Again<'_> {
    fn score(&mut self, doc: DocId, first: f32) -> Option<f32> {
        match self {
            Again::Query(scorer) => {
                let found = scorer.doc() == doc || (scorer.doc() < doc && scorer.seek(doc) == doc);
                found.then(|| scorer.score())
            }
            Again::Script(script, run) => {
                let score = run.score(doc, first) as f32;
                if score < 0.0 || score.is_nan() {
                    script.refuse_score(score, doc);
                }
                Some(score)
            }
        }
    }
}

/// Runs the passes over `hits`, the best first, each given with the split it
/// is in, and puts them in their new order. Tells how long each pass took:
/// scoring, and all of it.
pub(crate) fn rescore<'a>(
    passes: &[Pass],
    hits: &mut [(usize, Candidate)],
    split: impl Fn(usize) -> &'a SplitStats,
) -> Result<Vec<(Duration, Duration)>> {
    let mut times = Vec::with_capacity(passes.len());
    for pass in passes {
        let started = Instant::now();
        // Scorers only move forward, so documents are taken in their order.
        let window = pass.window.min(hits.len());
        let mut order: Vec<usize> = (0..window).collect();
        order.sort_by_key(|&at| (hits[at].0, hits[at].1.doc));
        let (mut splits, mut segments) = (HashMap::new(), HashMap::new());
        for at in order {
            let (number, hit) = &mut hits[at];
            let again = match segments.entry((*number, hit.doc.segment_ord)) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(free) => {
                    let stats = split(*number);
                    let begun = match splits.entry(*number) {
                        Entry::Occupied(known) => known.into_mut(),
                        Entry::Vacant(free) => free.insert(pass.begin(stats)?),
                    };
                    let segment = stats.searcher().segment_reader(hit.doc.segment_ord);
                    free.insert(begun.on(segment).map_err(err)?)
                }
            };
            let first = hit.score.unwrap_or(0.0);
            let second = again.score(hit.doc.doc_id, first);
            hit.score = Some(pass.combine(first, second));
            hit.rescored.push(true);
        }
        let scoring = started.elapsed();
        // Those past the window are treated like those that do not match.
        for (_, hit) in &mut hits[window..] {
            hit.score = Some(pass.combine(hit.score.unwrap_or(0.0), None));
            hit.rescored.push(false);
        }
        // Those that score the same go by place, for the next pass as well.
        hits.sort_by(|(at_a, a), (at_b, b)| {
            let scores = b.score.unwrap_or(0.0).total_cmp(&a.score.unwrap_or(0.0));
            scores.then_with(|| (at_a, a.doc).cmp(&(at_b, b.doc)))
        });
        times.push((scoring, started.elapsed()));
    }
    Ok(times)
}

/// Adds the passes to the explanation of the first score of a hit.
pub(crate) fn explain(
    passes: &[Pass],
    mut explanation: Value,
    split: &SplitStats,
    hit: &Candidate,
) -> Result<Value> {
    let segment = split.searcher().segment_reader(hit.doc.segment_ord);
    for (n, pass) in passes.iter().enumerate() {
        let first = explanation["value"].as_f64().unwrap_or(0.0) as f32;
        let second = match hit.rescored.get(n) {
            Some(false) => None,
            _ => pass.begin(split)?.on(segment).map_err(err)?.score(hit.doc.doc_id, first),
        };
        let (query_weight, rescore_weight, mode) = match (&pass.by, second) {
            (&By::Query { query_weight, rescore_weight, mode, .. }, _) => {
                (query_weight, rescore_weight, mode)
            }
            (By::Script(_), None) => continue,
            (By::Script(script), Some(score)) => {
                let description =
                    format!("script score function, computed with script:\"{script}\", computed as:");
                let before =
                    json!({ "value": single(first), "description": "_score: ", "details": [explanation] });
                explanation =
                    json!({ "value": single(score), "description": description, "details": [before] });
                continue;
            }
        };
        let weighed = |score: f32, weight: f32, inner: Value| {
            json!({ "value": single(score * weight), "description": "product of:", "details": [
                inner, { "value": single(weight), "description": "weight", "details": [] }] })
        };
        let first_part = weighed(first, query_weight, explanation);
        explanation = match second {
            None => first_part,
            Some(score) => {
                let inner = json!({ "value": single(score), "description": "rescore query", "details": [] });
                let description = match mode {
                    ScoreMode::Total => "sum of:",
                    ScoreMode::Multiply => "product of:",
                    ScoreMode::Avg => "average of:",
                    ScoreMode::Max => "max of:",
                    ScoreMode::Min => "min of:",
                };
                json!({
                    "value": single(pass.combine(first, second)),
                    "description": description,
                    "details": [first_part, weighed(score, rescore_weight, inner)],
                })
            }
        };
    }
    Ok(explanation)
}
