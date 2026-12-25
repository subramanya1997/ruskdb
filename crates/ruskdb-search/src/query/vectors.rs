//! Clauses about vectors.

use std::cell::RefCell;
use std::sync::Arc;

use ruskdb_common::{DenseVector, Error, Problem, Result};
use serde_json::Value;
use tantivy::query::{EmptyQuery, Query};

use super::options::{not_yet, unfit};
use super::pattern::boosted;
use super::{Building, QueryBuilder, narrowed};
use crate::knn::{ExactClause, Findings, Given, Knn, NearestQuery, Sought, Trouble, VectorQuery, refused};
use crate::query::{ON_SHARDS, UNMAPPED};

/// What a builder makes of `knn` clauses.
pub(super) enum Clauses<'a> {
    /// Nothing: there is no search that could find the nearest first.
    Refused,
    /// What they stand for. The query is looked at, and never run.
    Unasked,
    /// They are only listed, to be looked into before the query is built.
    Listed(RefCell<Vec<Knn>>),
    Known(&'a Findings),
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

    /// The `knn` clauses in a query whose nearest documents have to be known
    /// before it can be built.
    pub(crate) fn nearest_needed(&self, dsl: &Value, now: i128) -> Result<Vec<Knn>> {
        let building = Building::new(self, now, Clauses::Listed(RefCell::default()));
        building.clause(dsl)?;
        match building.nearest {
            Clauses::Listed(listed) => Ok(listed.into_inner()),
            _ => Ok(Vec::new()),
        }
    }

    /// Whether a clause compares every vector there is, and finds all of
    /// them.
    fn finds_all(&self, knn: &Knn) -> bool {
        let Some(field) = self.mapper().vector(&knn.field) else { return false };
        let oversample = knn.oversample.or(field.vector.oversample).unwrap_or(0.0);
        field.vector.flat && oversample == 0.0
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
        let trouble = match &self.nearest {
            Clauses::Refused => return Err(not_yet("query [knn] here")),
            Clauses::Unasked | Clauses::Listed(_) => Trouble::default(),
            Clauses::Known(known) => known.trouble.clone(),
        };
        let all = matches!(self.nearest, Clauses::Unasked) || self.index.finds_all(&knn);
        let query: Box<dyn Query> = if all {
            let filters = knn.filter.iter().map(|filter| self.clause(filter).map_err(in_filter));
            let filters = filters.collect::<Result<Vec<_>>>()?;
            match self.index.sought(&knn)? {
                None => Box::new(EmptyQuery),
                Some(sought) => {
                    let all: Box<dyn Query> = Box::new(VectorQuery { sought, trouble });
                    filters.into_iter().fold(all, narrowed)
                }
            }
        } else {
            match &self.nearest {
                Clauses::Known(known) => {
                    let nearest = known.nearest(&knn);
                    let nearest = nearest.ok_or_else(|| unfit("a [knn] clause nobody has looked into"))?;
                    Box::new(NearestQuery(nearest.clone()))
                }
                Clauses::Listed(listed) => {
                    listed.borrow_mut().push(knn.clone());
                    Box::new(EmptyQuery)
                }
                Clauses::Refused | Clauses::Unasked => Box::new(EmptyQuery),
            }
        };
        self.named_as(&knn.name, boosted(query, knn.boost))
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
                let trouble = match &self.nearest {
                    Clauses::Known(known) => known.trouble.clone(),
                    _ => Trouble::default(),
                };
                sought.map_or(Box::new(EmptyQuery) as Box<dyn Query>, |sought| {
                    Box::new(VectorQuery { sought, trouble })
                })
            }
        };
        self.finish(&options, query)
    }
}
