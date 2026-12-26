//! Finding the documents whose vectors are nearest to a given one.
//!
//! It is asked for by [`Knn`]: a `knn` section of a search, or a `knn` clause
//! in its query. Which documents are the nearest of an index is not up to any
//! one split, so it is found out first, by comparing vectors a [`Unit`] at a
//! time, and what comes of it is a [`Nearest`]. The query that then runs like
//! any other has a [`NearestQuery`] in its place, whatever else is combined
//! with it. Where every vector counts, however far away it is, there is
//! nothing to find out first: a [`VectorQuery`] scores them as it goes.

mod diverse;
mod groups;
mod parse;
mod query;
mod scan;
mod sought;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;
use tantivy::index::SegmentId;
use tantivy::{DocId, Score};

use crate::features::{Ask, Tally};

pub(crate) use diverse::{Vectors, choose};
pub(crate) use groups::{BestOfEach, Within};
pub(crate) use parse::{ExactClause, Lookup, asks_lookup, lookups};
pub(crate) use query::{NearestQuery, RankedQuery, VectorQuery};
pub(crate) use scan::{Best, Found, Read, Unit, VectorReader};
pub(crate) use sought::{Sought, refused};

/// What a `knn` section or clause asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct Knn {
    pub(crate) field: String,
    /// The vector as it was given, or the document that has it.
    pub(crate) vector: Given,
    /// How many documents to find in all of an index, and for a section in
    /// all indexes together.
    pub(crate) k: Option<usize>,
    pub(crate) candidates: Option<usize>,
    /// Only documents that match all of these count.
    pub(crate) filter: Vec<Value>,
    /// What is less similar does not count, in the terms of the similarity.
    pub(crate) similarity: Option<f32>,
    /// How many times more candidates to compare exactly.
    pub(crate) oversample: Option<f32>,
    /// The share of an index to look at, in hundredths.
    pub(crate) visit: Option<f32>,
    pub(crate) boost: Score,
    pub(crate) name: Option<String>,
    /// How a section wants to have the nested objects shown that are near.
    pub(crate) inner_hits: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Given {
    Vector(Value),
    /// To be replaced by the vector before anything is searched.
    Lookup(Lookup),
    /// There is nothing to look for any more.
    Known(Arc<Known>),
}

/// Documents that other searches have found, by the number of the index.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Known {
    pub nearest: Vec<Arc<Nearest>>,
    /// The splits they are in, by number.
    pub splits: Vec<HashSet<usize>>,
    /// The times that were looked at to find them, all if there is nothing
    /// for an index.
    pub within: Vec<(Option<i64>, Option<i64>)>,
    /// What each of the searches found that have a name.
    pub named: Vec<(String, Vec<Arc<Nearest>>)>,
}

/// Whose vectors are compared, and for whom.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Place {
    /// The number of the level of nested objects that have them. `None` for
    /// documents.
    pub level: Option<usize>,
    /// The level of what is found once only, by the nearest object in it. It
    /// is the same if each object is found by itself.
    pub around: Option<usize>,
    /// The levels of the `nested` clauses that it is in, from the outermost
    /// inwards.
    pub scopes: Vec<usize>,
}

impl Place {
    /// Whether only one of several objects counts.
    pub fn is_grouped(&self) -> bool {
        self.around != self.level
    }
}

/// The documents of an index that are nearest to a vector, or their nested
/// objects, by segment and in order, with their scores.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Nearest(HashMap<SegmentId, Vec<(DocId, Score)>>);

impl Nearest {
    pub fn of(found: impl IntoIterator<Item = (SegmentId, DocId, Score)>) -> Self {
        let mut segments: HashMap<SegmentId, Vec<(DocId, Score)>> = HashMap::new();
        for (segment, doc, score) in found {
            segments.entry(segment).or_default().push((doc, score));
        }
        segments.values_mut().for_each(|docs| docs.sort_unstable_by_key(|(doc, _)| *doc));
        Self(segments)
    }

    fn in_segment(&self, segment: SegmentId) -> &[(DocId, Score)] {
        self.0.get(&segment).map_or(&[], Vec::as_slice)
    }
}

/// What clauses of a request have to know about all of an index before its
/// query can be built.
#[derive(Debug, Default)]
pub(crate) struct Needs {
    pub nearest: Vec<(Knn, Place)>,
    pub tallies: Vec<Ask>,
}

/// What has been found out about that by the time it is built.
#[derive(Debug, Default)]
pub(crate) struct Findings {
    /// How many hits the request wants, which is what clauses go for that do
    /// not say it themselves.
    pub size: usize,
    pub found: Vec<(Knn, Place, Arc<Nearest>)>,
    pub tallies: Vec<(Ask, Tally)>,
}

impl Findings {
    pub fn nearest(&self, knn: &Knn, place: &Place) -> Option<&Arc<Nearest>> {
        let known = self.found.iter().find(|(known, at, _)| known == knn && at == place);
        known.map(|(.., nearest)| nearest)
    }

    pub fn tally(&self, ask: &Ask) -> Option<&Tally> {
        self.tallies.iter().find(|(known, _)| known == ask).map(|(_, tally)| tally)
    }
}

/// Clauses that may have to know something first.
const ASKING: &[&str] = &["knn", "rank_feature", "sparse_vector", "weighted_tokens"];

/// Whether there is any of those clauses somewhere in a query.
pub(crate) fn mentions(dsl: &Value) -> bool {
    has_any(ASKING, dsl)
}

/// Whether a query may only find what is nearest to a vector.
pub(crate) fn asks_nearest(dsl: &Value) -> bool {
    has_any(&["knn"], dsl)
}

fn has_any(names: &[&str], dsl: &Value) -> bool {
    match dsl {
        Value::Object(object) => {
            object.iter().any(|(key, value)| names.contains(&key.as_str()) || has_any(names, value))
        }
        Value::Array(items) => items.iter().any(|item| has_any(names, item)),
        _ => false,
    }
}
