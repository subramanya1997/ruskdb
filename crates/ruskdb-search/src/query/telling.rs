//! Queries that tell what they are made of, where tantivy's own keep it to
//! themselves.

use std::sync::Arc;

use tantivy::query::{
    AllQuery, BooleanWeight, BoostWeight, DisjunctionMaxCombiner, EmptyQuery, EnableScoring, FuzzyTermQuery,
    Occur, Query, Weight,
};
use tantivy::{Score, Term};

use super::compound::DemotingQuery;
use super::guarded::best_of;
use super::handed_down::handed_down;
use super::positions::Wanted;
use super::scripts::asks_script;

/// `inner` with its scores multiplied.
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
        if !scoring.is_scoring_enabled() {
            return self.inner.weight(scoring);
        }
        if let Some(demoting) = self.inner.downcast_ref::<DemotingQuery>() {
            return demoting.boosted(scoring, self.boost);
        }
        match handed_down(self.inner(), self.boost) {
            Some(query) => query.weight(scoring),
            None => Ok(Box::new(BoostWeight::new(self.inner.weight(scoring)?, self.boost))),
        }
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

/// What matches any of some queries, by the best score it has from one of
/// them and a share of the others.
#[derive(Debug, Clone)]
pub(crate) struct BestOf {
    each: Vec<Arc<dyn Query>>,
    share: Score,
}

impl BestOf {
    pub fn boxed(each: Vec<Box<dyn Query>>, share: Score) -> Box<dyn Query> {
        Box::new(Self { each: each.into_iter().map(Arc::from).collect(), share })
    }

    pub fn each(&self) -> impl ExactSizeIterator<Item = &dyn Query> {
        self.each.iter().map(|query| &**query)
    }

    pub fn share(&self) -> Score {
        self.share
    }
}

impl Query for BestOf {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        if self.each().any(asks_script) {
            return best_of(&self.each, self.share, scoring);
        }
        let each = self.each.iter().map(|query| Ok((Occur::Should, query.weight(scoring)?)));
        let (each, share) = (each.collect::<tantivy::Result<_>>()?, self.share);
        let combined = Box::new(move || DisjunctionMaxCombiner::with_tie_breaker(share));
        let scored = scoring.is_scoring_enabled();
        Ok(Box::new(BooleanWeight::with_minimum_number_should_match(each, 1, scored, combined)))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.each.iter().for_each(|query| query.query_terms(visitor));
    }
}

/// Words that begin with a text, give or take some letters, all as good as
/// each other.
#[derive(Debug, Clone)]
pub(crate) struct BegunQuery {
    term: Term,
    edits: u8,
}

impl BegunQuery {
    pub fn boxed(term: Term, edits: u8) -> Box<dyn Query> {
        Box::new(Self { term, edits })
    }

    pub fn term(&self) -> &Term {
        &self.term
    }
}

impl Query for BegunQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        FuzzyTermQuery::new_prefix(self.term.clone(), self.edits, true).weight(scoring)
    }
}

/// A clause on a field of nested objects that is not in a `nested` clause.
/// It finds nothing, and is only made for those who look at a query.
#[derive(Debug, Clone)]
pub(crate) struct Bare {
    pub inner: Arc<dyn Query>,
    /// The number of the level of the objects.
    pub level: Option<usize>,
}

impl Query for Bare {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        EmptyQuery.weight(scoring)
    }
}

/// A clause on one field with the name the request has for it, as several
/// may share what is in the index. Only made for those who look at a query
/// and not at its results.
#[derive(Debug, Clone)]
pub(crate) struct Named {
    pub name: Arc<str>,
    /// The words it finds, where the query itself does not tell.
    pub(super) words: Option<Wanted>,
    pub inner: Arc<dyn Query>,
}

impl Named {
    pub(super) fn boxed(name: &str, words: Option<Wanted>, inner: Box<dyn Query>) -> Box<dyn Query> {
        if inner.is::<EmptyQuery>() || inner.is::<AllQuery>() || inner.is::<Self>() {
            return inner;
        }
        Box::new(Self { name: name.into(), words, inner: inner.into() })
    }
}

impl Query for Named {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        self.inner.weight(scoring)
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}
