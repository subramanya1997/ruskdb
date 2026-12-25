//! Scoring documents by the weights of their features.
//!
//! What a `sparse_vector` query, a `rank_feature` query and a word looked
//! for in such a field have in common is that the score is a sum over tokens,
//! each of which adds what a [`Function`] makes of the weight it has in the
//! document. That is a [`FeatureQuery`]. It goes through the documents of a
//! segment a [window](sums) at a time and adds up one token after the other.
//! Where only the best hits are wanted, it leaves out windows and tokens that
//! cannot make a difference, by the best weight in each block of a token
//! ([`bests`]).

mod bests;
mod sums;
mod tally;

use std::sync::Arc;

use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, Score, SegmentReader, Term};

use crate::query::mishap::Mishap;
use crate::query::no_match;
use sums::{Cursor, Cursors, SumScorer};

pub(crate) use tally::{Ask, Tally};

/// What becomes of a weight in a document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Function {
    Linear,
    /// `None` before it is known what is usual in the index.
    Saturation(Option<f32>),
    Log(f32),
    Sigmoid {
        pivot: f32,
        exponent: f32,
    },
}

impl Function {
    /// Scores as many weights as there are places in `out`. Rounds where
    /// Elasticsearch does.
    fn score(self, factor: f32, weights: &[f32], out: &mut [f32]) {
        let all = out.iter_mut().zip(weights);
        match self {
            Self::Linear => all.for_each(|(out, weight)| *out = factor * weight),
            Self::Saturation(pivot) => {
                let pivot = pivot.unwrap_or(1.0);
                all.for_each(|(out, weight)| *out = factor * (1.0 - pivot / (weight + pivot)));
            }
            Self::Log(scaling) => {
                all.for_each(|(out, weight)| {
                    *out = (f64::from(factor) * f64::from(scaling + weight).ln()) as f32;
                });
            }
            Self::Sigmoid { pivot, exponent } => {
                let exponent = f64::from(exponent);
                let pivot = f64::from(pivot).powf(exponent);
                all.for_each(|(out, weight)| {
                    let share = pivot / (f64::from(*weight).powf(exponent) + pivot);
                    *out = (f64::from(factor) * (1.0 - share)) as f32;
                });
            }
        }
    }

    fn one(self, factor: f32, weight: f32) -> f32 {
        let mut score = [0.0];
        self.score(factor, &[weight], &mut score);
        score[0]
    }
}

/// A token that is looked for.
#[derive(Debug, Clone)]
pub(crate) struct Feature {
    pub term: Term,
    /// How much it counts.
    pub factor: f32,
    pub function: Function,
}

impl Feature {
    fn token(&self) -> &str {
        std::str::from_utf8(self.term.serialized_value_bytes()).unwrap_or_default()
    }
}

/// Finds documents with any of some tokens.
#[derive(Debug, Clone)]
pub(crate) struct FeatureQuery {
    /// The name of the field, and of its feature if it is one without tokens.
    field: Arc<str>,
    names_field: bool,
    features: Arc<[Feature]>,
    boost: Score,
    mishap: Mishap,
}

impl FeatureQuery {
    /// Tokens with their weights in the query.
    pub fn of_tokens(field: &Arc<str>, features: Vec<Feature>, mishap: &Mishap) -> Self {
        Self {
            field: field.clone(),
            names_field: false,
            features: features.into(),
            boost: 1.0,
            mishap: mishap.clone(),
        }
    }

    /// The weight that `field` has itself.
    pub fn of_field(field: &Arc<str>, feature: Feature, mishap: &Mishap) -> Self {
        Self { names_field: true, ..Self::of_tokens(field, vec![feature], mishap) }
    }

    pub fn boosted(&self, boost: Score) -> Box<dyn Query> {
        Box::new(Self { boost: self.boost * boost, ..self.clone() })
    }

    /// How Lucene writes one of the tokens.
    fn describe(&self, feature: &Feature) -> String {
        let function = match feature.function {
            Function::Linear => "LinearFunction".to_string(),
            Function::Saturation(None) => "SaturationFunction(pivot=null)".into(),
            Function::Saturation(Some(pivot)) => format!("SaturationFunction(pivot={pivot:?})"),
            Function::Log(scaling) => format!("LogFunction(scalingFactor={scaling:?})"),
            Function::Sigmoid { pivot, exponent } => {
                format!("SigmoidFunction(pivot={pivot:?}, a={exponent:?})")
            }
        };
        let (field, name) = self.names(feature);
        format!("FeatureQuery(field={field}, feature={name}, function={function})")
    }

    /// The names of the field and of the feature.
    fn names<'a>(&'a self, feature: &'a Feature) -> (&'a str, &'a str) {
        if self.names_field { ("_feature", &self.field) } else { (&self.field, feature.token()) }
    }

    /// The query in words, and whether it is one of several clauses.
    pub fn text(&self) -> (String, bool) {
        let several = self.features.len() > 1;
        let each = self.features.iter().map(|feature| {
            let text = self.describe(feature);
            match feature.factor {
                1.0 if !several => text,
                factor => format!("({text})^{factor:?}"),
            }
        });
        let text = each.collect::<Vec<_>>().join(" ");
        let text = if several { format!("({text})~1") } else { text };
        (if self.boost == 1.0 { text } else { format!("({text})^{:?}", self.boost) }, several)
    }

    /// Where its tokens are in a segment, with their factors.
    fn cursors(&self, segment: &SegmentReader, boost: Score, scored: bool) -> tantivy::Result<Cursors> {
        let Some(first) = self.features.first() else { return Ok(Cursors::default()) };
        let field = first.term.field();
        let file = match ruskdb_split::features::WeightsFile::open(segment, field).map_err(in_tantivy)? {
            Some(file) => file,
            None => return Ok(Cursors::default()),
        };
        let mut cursors = Vec::with_capacity(self.features.len());
        for feature in self.features.iter() {
            if let Some(place) = crate::term::term_info(segment, &feature.term)? {
                let factor = boost * self.boost * feature.factor;
                cursors.push(Cursor::open(segment, &file, &place, feature, factor, scored)?);
            }
        }
        Ok(Cursors::new(cursors, self.mishap.clone()))
    }
}

pub(crate) fn in_tantivy(error: ruskdb_common::Error) -> tantivy::TantivyError {
    tantivy::TantivyError::InternalError(error.to_string())
}

impl Query for FeatureQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(FeatureWeight { query: self.clone(), scored: scoring.is_scoring_enabled() }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.features.iter().for_each(|feature| visitor(&feature.term, true));
    }
}

struct FeatureWeight {
    query: FeatureQuery,
    /// Whether anybody looks at the weights in the documents.
    scored: bool,
}

impl Weight for FeatureWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let cursors = self.query.cursors(segment, boost, self.scored)?;
        match cursors.is_empty() {
            true => Ok(Box::new(EmptyScorer)),
            false => Ok(Box::new(SumScorer::new(cursors))),
        }
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let query = &self.query;
        let mut parts = Vec::new();
        for feature in query.features.iter() {
            let one = FeatureQuery { features: Arc::new([feature.clone()]), ..query.clone() };
            let Some(weight) = one.cursors(segment, 1.0, true)?.weight_in(doc) else { continue };
            parts.push(explain(query, feature, weight));
        }
        match parts.len() {
            0 => Err(no_match(doc)),
            1 if query.features.len() == 1 => Ok(parts.remove(0)),
            _ => {
                let sum: f64 = parts.iter().map(|part| f64::from(part.value())).sum();
                let mut whole = Explanation::new("sum of:", sum as f32);
                parts.into_iter().for_each(|part| whole.add_detail(part));
                Ok(whole)
            }
        }
    }

    fn count(&self, segment: &SegmentReader) -> tantivy::Result<u32> {
        if let ([only], None) = (&self.query.features[..], segment.alive_bitset()) {
            return Ok(crate::term::term_info(segment, &only.term)?.map_or(0, |place| place.doc_freq));
        }
        let mut count = 0;
        let alive = segment.alive_bitset();
        self.query.cursors(segment, 1.0, false)?.each_window(|window| {
            count += match alive {
                None => window.len(),
                Some(alive) => window.docs().filter(|doc| alive.is_alive(*doc)).count() as u32,
            };
        });
        Ok(count)
    }

    fn for_each(
        &self,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        self.query.cursors(segment, 1.0, self.scored)?.each_window(|window| {
            window.docs().for_each(|doc| callback(doc, window.score(doc)));
        });
        Ok(())
    }

    fn for_each_no_score(
        &self,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        let mut docs = Vec::new();
        self.query.cursors(segment, 1.0, false)?.each_window(|window| {
            docs.clear();
            docs.extend(window.docs());
            docs.chunks(64).for_each(&mut *callback);
        });
        Ok(())
    }

    fn for_each_pruning(
        &self,
        threshold: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let mut cursors = self.query.cursors(segment, 1.0, self.scored)?;
        cursors.know_bests(segment, &self.query.features)?;
        cursors.best(threshold, callback);
        Ok(())
    }
}

/// How the weight that a feature has in a document became its score.
fn explain(query: &FeatureQuery, feature: &Feature, weight: f32) -> Explanation {
    let factor = query.boost * feature.factor;
    let pivot = "k, pivot feature value that would give a score contribution equal to w/2";
    let (function, formula, numbers) = match feature.function {
        Function::Linear => ("Linear", "w * S", vec![]),
        Function::Saturation(k) => ("Saturation", "w * S / (S + k)", vec![(pivot, k.unwrap_or(1.0))]),
        Function::Log(a) => ("Log", "w * log(a + S)", vec![("a, scaling factor", a)]),
        Function::Sigmoid { pivot: k, exponent } => (
            "Sigmoid",
            "w * S^a / (S^a + k^a)",
            vec![
                (pivot, k),
                (
                    "a, exponent, higher values make the function grow slower before k and faster after k",
                    exponent,
                ),
            ],
        ),
    };
    let (field, name) = query.names(feature);
    let what = format!(
        "{function} function on the {field} field for the {name} feature, computed as {formula} from:"
    );
    let mut told = Explanation::new_with_string(what, feature.function.one(factor, weight));
    told.add_const("w, weight of this function", factor);
    numbers.into_iter().for_each(|(what, number)| told.add_const(what, number));
    told.add_const("S, feature value", weight);
    told
}
