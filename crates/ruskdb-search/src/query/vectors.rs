//! Clauses about vectors.

use std::sync::Arc;

use parking_lot::Mutex;
use ruskdb_common::{DenseVector, Error, Problem, Result};
use serde_json::Value;
use tantivy::query::{AllQuery, EmptyQuery, Query};

use super::options::not_yet;
use super::pattern::boosted;
use super::{Building, QueryBuilder, narrowed};
use crate::knn::{ExactClause, Findings, Given, Knn, NearestQuery, Needs, Sought, VectorQuery, refused};
use crate::query::{ON_SHARDS, UNMAPPED};

/// What a builder makes of clauses that have to know about all of an index.
#[derive(Debug, Clone, Default)]
pub(crate) enum Clauses {
    /// Nothing: there is nobody who could find it out first.
    #[default]
    Refused,
    /// What they stand for. The query is looked at, and never run.
    Unasked,
    /// They are only listed, to be looked into before the query is built.
    Listed(Arc<Mutex<Needs>>),
    Known(Arc<Findings>),
}

impl QueryBuilder {
    /// The field of vectors with this name; `None` if nothing is mapped
    /// there.
    fn vectors(&self, name: &str) -> Result<Option<(&Arc<str>, &DenseVector)>> {
        match self.mapper().vector(name) {
            Some(field) => Ok(Some((&field.name, &field.vector))),
            None => match self.field(name) {
                Err(Error::Problem(problem)) if problem.kind == UNMAPPED => Ok(None),
                Err(error) if self.mapper().mapped(name).is_none() => Err(error),
                _ => Err(refused("[knn] queries are only supported on [dense_vector] fields")),
            },
        }
    }

    /// What a `knn` clause or section looks for in this index, if it has
    /// any vectors to look at.
    pub(crate) fn sought(&self, knn: &Knn) -> Result<Option<Sought>> {
        let Some((name, vector)) = self.vectors(&knn.field)? else { return Ok(None) };
        if !vector.indexed {
            return Err(refused(format!(
                "to perform knn search on field [{name}], its mapping must have [index] set to [true]"
            )));
        }
        let Given::Vector(given) = &knn.vector else {
            return Err(not_yet("[query_vector_builder] here"));
        };
        Sought::new(name, vector, given, None, knn.similarity)
    }

    /// Whether a clause compares every vector there is, and finds all of
    /// them.
    fn finds_all(&self, knn: &Knn) -> bool {
        let Some(field) = self.mapper().vector(&knn.field) else { return false };
        let oversample = knn.oversample.or(field.vector.oversample).unwrap_or(0.0);
        field.vector.flat && (oversample == 0.0 || !field.vector.quantized)
    }
}

impl Findings {
    /// How many documents a clause is to find.
    pub(crate) fn wanted(&self, knn: &Knn) -> Result<usize> {
        let wanted = knn.k.unwrap_or_else(|| self.size.min(knn.candidates.unwrap_or(self.size)));
        // Nothing is wanted of a search that only counts, unless it says how
        // much is to be looked at.
        if wanted == 0 && (self.size > 0 || knn.candidates.is_none()) {
            return Err(refused("k must be at least 1, got: 0"));
        }
        Ok(wanted)
    }
}

/// An error in the filter of a clause, told as one in the clause.
pub(crate) fn in_filter(error: Error) -> Error {
    match error {
        Error::Problem(problem) if problem.kind != ON_SHARDS && problem.kind != UNMAPPED => {
            let why = "[knn] failed to parse field [filter]";
            Problem::bad("x_content_parse_exception", why).because(*problem).into()
        }
        other => other,
    }
}

impl Building<'_> {
    pub(super) fn knn(&self, body: &Value) -> Result<Box<dyn Query>> {
        let knn = Knn::clause(body)?;
        if self.spent.is_to_mark {
            knn.filter.iter().try_for_each(|filter| self.clause(filter).map(drop).map_err(in_filter))?;
            self.index.sought(&knn)?;
            self.spent.by_words.set(true);
            return Ok(Box::new(AllQuery));
        }
        let nearest = &self.occasion.nearest;
        let not_here = || not_yet("query [knn] here");
        if let Clauses::Refused = nearest {
            return Err(not_here());
        }
        let all = matches!(nearest, Clauses::Unasked) || self.index.finds_all(&knn);
        let query: Box<dyn Query> = if all {
            let filters = knn.filter.iter().map(|filter| self.clause(filter).map_err(in_filter));
            let filters = filters.collect::<Result<Vec<_>>>()?;
            match self.index.sought(&knn)? {
                None => Box::new(EmptyQuery),
                Some(sought) => {
                    let all: Box<dyn Query> = Box::new(self.near(sought));
                    filters.into_iter().fold(all, narrowed)
                }
            }
        } else {
            match nearest {
                Clauses::Known(known) => {
                    Box::new(NearestQuery(known.nearest(&knn).ok_or_else(not_here)?.clone()))
                }
                Clauses::Listed(listed) => {
                    listed.lock().nearest.push(knn.clone());
                    Box::new(EmptyQuery)
                }
                Clauses::Refused | Clauses::Unasked => Box::new(EmptyQuery),
            }
        };
        self.named_as(&knn.name, boosted(query, knn.boost))
    }

    fn near(&self, sought: Sought) -> VectorQuery {
        VectorQuery { sought, mishap: self.occasion.mishap.clone() }
    }

    /// Every document that has a vector, by how similar it is.
    pub(super) fn dense_vector(&self, body: &Value) -> Result<Box<dyn Query>> {
        let ExactClause { field, vector: given, similarity, options } = ExactClause::read(body)?;
        let query: Box<dyn Query> = match self.index.vectors(&field)? {
            None => Box::new(EmptyQuery),
            Some((name, vector)) => {
                // Vectors that are not indexed are not of a similarity.
                let similarity = similarity.or_else(|| (!vector.indexed).then_some(vector.similarity));
                let sought = Sought::new(name, vector, &given, similarity, None)?;
                sought.map_or(Box::new(EmptyQuery) as Box<dyn Query>, |sought| Box::new(self.near(sought)))
            }
        };
        self.finish(&options, query)
    }
}
