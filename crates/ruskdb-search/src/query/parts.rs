//! Queries made of others that say what these are. Those of tantivy that do
//! the same keep their parts to themselves, and could not be described.

use std::sync::Arc;

use tantivy::query::{
    BooleanWeight, BoostWeight, DisjunctionMaxCombiner, EnableScoring, Occur, Query, Weight,
};
use tantivy::{Score, Term};

/// The best score any of some queries gives, and a share of those of the
/// others.
#[derive(Debug, Clone)]
pub(crate) struct BestOf {
    parts: Arc<[Box<dyn Query>]>,
    tie_breaker: Score,
}

impl BestOf {
    pub fn boxed(parts: Vec<Box<dyn Query>>, tie_breaker: Score) -> Box<dyn Query> {
        Box::new(Self { parts: parts.into(), tie_breaker })
    }

    pub fn parts(&self) -> &[Box<dyn Query>] {
        &self.parts
    }

    pub fn tie_breaker(&self) -> Score {
        self.tie_breaker
    }
}

impl Query for BestOf {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let parts = self.parts.iter().map(|part| Ok((Occur::Should, part.weight(scoring)?)));
        let tie_breaker = self.tie_breaker;
        Ok(Box::new(BooleanWeight::with_minimum_number_should_match(
            parts.collect::<tantivy::Result<_>>()?,
            1,
            scoring.is_scoring_enabled(),
            Box::new(move || DisjunctionMaxCombiner::with_tie_breaker(tie_breaker)),
        )))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.parts.iter().for_each(|part| part.query_terms(visitor));
    }
}

/// A query with its scores multiplied.
#[derive(Debug, Clone)]
pub(crate) struct Boosted {
    inner: Arc<dyn Query>,
    boost: Score,
}

impl Boosted {
    pub fn boxed(inner: Box<dyn Query>, boost: Score) -> Box<dyn Query> {
        Box::new(Self { inner: inner.into(), boost })
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.inner
    }

    pub fn boost(&self) -> Score {
        self.boost
    }
}

impl Query for Boosted {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let inner = self.inner.weight(scoring)?;
        Ok(if scoring.is_scoring_enabled() { Box::new(BoostWeight::new(inner, self.boost)) } else { inner })
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}
