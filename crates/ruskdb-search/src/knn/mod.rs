//! Finding the documents whose vectors are nearest to a given one.
//!
//! It is asked for by [`Knn`]: a `knn` section of a search, or a `knn` clause
//! in its query. Which documents are the nearest of an index is not up to any
//! one split, so it is found out first, by comparing vectors a [`Unit`] at a
//! time, and what comes of it is a [`Nearest`]. The query that then runs like
//! any other has a [`NearestQuery`] in its place, whatever else is combined
//! with it. Where every vector counts, however far away it is, there is
//! nothing to find out first: a [`VectorQuery`] scores them as it goes.

mod parse;
mod query;
mod scan;
mod sought;

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tantivy::index::SegmentId;
use tantivy::{DocId, Score};

pub(crate) use parse::{ExactClause, Lookup, asks_lookup, lookups};
pub(crate) use query::{NearestQuery, Trouble, VectorQuery};
pub(crate) use scan::{Best, Found, Unit};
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
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Given {
    Vector(Value),
    /// To be replaced by the vector before anything is searched.
    Lookup(Lookup),
}

/// The documents of an index that are nearest to a vector, by segment and in
/// order, with their scores.
#[derive(Debug, Default)]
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

/// What has been found out about the `knn` clauses of a request by the time
/// its query is built.
#[derive(Default)]
pub(crate) struct Findings {
    /// How many hits the request wants, which is what clauses go for that do
    /// not say it themselves.
    pub size: usize,
    pub found: Vec<(Knn, Arc<Nearest>)>,
    /// Where a query leaves word of what went wrong while it ran.
    pub trouble: Trouble,
    /// Not everything was looked at.
    pub timed_out: bool,
}

impl Findings {
    pub fn nearest(&self, knn: &Knn) -> Option<&Arc<Nearest>> {
        self.found.iter().find(|(known, _)| known == knn).map(|(_, nearest)| nearest)
    }
}

/// Whether there is a `knn` clause somewhere in a query.
pub(crate) fn mentions(dsl: &Value) -> bool {
    match dsl {
        Value::Object(object) => object.iter().any(|(key, value)| key == "knn" || mentions(value)),
        Value::Array(items) => items.iter().any(mentions),
        _ => false,
    }
}
