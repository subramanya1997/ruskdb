//! Scoring the best hits once more, with queries too slow to run on all.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruskdb_common::Result;
use serde_json::{Value, json};
use tantivy::query::{EnableScoring, Query};
use tantivy::schema::Schema;
use tantivy::{DocSet, SegmentReader};

use crate::describe::{Described, describe};
use crate::leaf::{SplitStats, err};
use crate::query::QueryBuilder;
use crate::request::{Rescore, ScoreMode};
use crate::response::single;
use crate::top::Candidate;

/// One pass over the best hits, ready to run.
pub(crate) struct Pass {
    window: usize,
    query: Box<dyn Query>,
    query_weight: f32,
    rescore_weight: f32,
    mode: ScoreMode,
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
    now: i128,
    named: &mut Vec<(String, Box<dyn Query>)>,
) -> Result<Vec<Pass>> {
    let pass = |asked: &Rescore| {
        let built = builder.build_at(&asked.query, now)?;
        named.extend(built.named);
        Ok(Pass {
            window: asked.window,
            query: built.query,
            query_weight: asked.query_weight,
            rescore_weight: asked.rescore_weight,
            mode: asked.mode,
        })
    };
    asked.iter().map(pass).collect()
}

impl Pass {
    /// Its query in words, and how many hits it looks at.
    pub fn described(&self, schema: &Schema) -> (Described, usize) {
        (describe(&*self.query, schema), self.window)
    }

    fn score_of(&self, split: &SplitStats, segment: &SegmentReader, doc: u32) -> Result<Option<f32>> {
        let scoring = EnableScoring::enabled_from_statistics_provider(split, split.searcher());
        let weight = self.query.weight(scoring).map_err(err)?;
        let mut scorer = weight.scorer(segment, 1.0).map_err(err)?;
        let found = scorer.doc() == doc || (scorer.doc() < doc && scorer.seek(doc) == doc);
        Ok(found.then(|| scorer.score()))
    }

    fn combine(&self, first: f32, second: Option<f32>) -> f32 {
        let first = first * self.query_weight;
        let Some(second) = second.map(|second| second * self.rescore_weight) else { return first };
        match self.mode {
            ScoreMode::Total => first + second,
            ScoreMode::Multiply => first * second,
            ScoreMode::Avg => (first + second) / 2.0,
            ScoreMode::Max => first.max(second),
            ScoreMode::Min => first.min(second),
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
        let mut weights = HashMap::new();
        let mut scorers = HashMap::new();
        for at in order {
            let (number, hit) = &mut hits[at];
            let stats = split(*number);
            let weight = match weights.entry(*number) {
                std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
                std::collections::hash_map::Entry::Vacant(free) => {
                    let scoring = EnableScoring::enabled_from_statistics_provider(stats, stats.searcher());
                    free.insert(pass.query.weight(scoring).map_err(err)?)
                }
            };
            let segment = stats.searcher().segment_reader(hit.doc.segment_ord);
            let scorer = match scorers.entry((*number, hit.doc.segment_ord)) {
                std::collections::hash_map::Entry::Occupied(known) => known.into_mut(),
                std::collections::hash_map::Entry::Vacant(free) => {
                    free.insert(weight.scorer(segment, 1.0).map_err(err)?)
                }
            };
            let doc = hit.doc.doc_id;
            let found = scorer.doc() == doc || (scorer.doc() < doc && scorer.seek(doc) == doc);
            let second = found.then(|| scorer.score());
            hit.score = Some(pass.combine(hit.score.unwrap_or(0.0), second));
            hit.rescored.push(true);
        }
        let scoring = started.elapsed();
        // Those past the window are treated like those that do not match.
        for (_, hit) in &mut hits[window..] {
            hit.score = Some(hit.score.unwrap_or(0.0) * pass.query_weight);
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
            _ => pass.score_of(split, segment, hit.doc.doc_id)?,
        };
        let weighed = |score: f32, weight: f32, inner: Value| {
            json!({ "value": single(score * weight), "description": "product of:", "details": [
                inner, { "value": single(weight), "description": "weight", "details": [] }] })
        };
        let first_part = weighed(first, pass.query_weight, explanation);
        explanation = match second {
            None => first_part,
            Some(score) => {
                let inner = json!({ "value": single(score), "description": "rescore query", "details": [] });
                let description = match pass.mode {
                    ScoreMode::Total => "sum of:",
                    ScoreMode::Multiply => "product of:",
                    ScoreMode::Avg => "average of:",
                    ScoreMode::Max => "max of:",
                    ScoreMode::Min => "min of:",
                };
                json!({
                    "value": single(pass.combine(first, second)),
                    "description": description,
                    "details": [first_part, weighed(score, pass.rescore_weight, inner)],
                })
            }
        };
    }
    Ok(explanation)
}
