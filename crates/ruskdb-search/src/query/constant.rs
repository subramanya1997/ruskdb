//! The same score for every match.

use std::sync::Arc;

use tantivy::query::{
    AllQuery, BooleanQuery, ConstScorer, EnableScoring, Explanation, Occur, Query, Scorer, Weight,
};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, Term};

/// Finds what `inner` finds and scores it `score`. The scores of `inner`
/// are never worked out, and the best hits are simply the first ones.
#[derive(Debug, Clone)]
pub(crate) struct ConstantQuery {
    inner: Arc<dyn Query>,
    score: Score,
}

impl ConstantQuery {
    pub fn boxed(inner: Box<dyn Query>, score: Score) -> Box<dyn Query> {
        match inner.downcast_ref::<Self>() {
            Some(same) => Box::new(Self { inner: same.inner.clone(), score }),
            None => Box::new(Self { inner: inner.into(), score }),
        }
    }

    pub fn inner(&self) -> &dyn Query {
        &*self.inner
    }

    pub fn score(&self) -> Score {
        self.score
    }

    /// `query` with its scores multiplied, if they are not constant already.
    pub fn boosted(&self, boost: Score) -> Box<dyn Query> {
        Box::new(Self { inner: self.inner.clone(), score: self.score * boost })
    }
}

/// What everything matches, with the score it gives. As a part of a boolean
/// query [`AllQuery`] is left out by tantivy, and its score with it.
pub(crate) fn everything_scored(query: Box<dyn Query>) -> Box<dyn Query> {
    if query.is::<AllQuery>() { ConstantQuery::boxed(query, 1.0) } else { query }
}

/// The matches of `query` that `filter` lets through, with their scores.
pub(crate) fn narrowed(query: Box<dyn Query>, filter: Box<dyn Query>) -> Box<dyn Query> {
    if query.is::<AllQuery>() {
        return ConstantQuery::boxed(filter, 1.0);
    }
    let both = vec![(Occur::Must, query), (Occur::Must, ConstantQuery::boxed(filter, 0.0))];
    Box::new(BooleanQuery::new(both))
}

/// Scoring turned off.
pub(crate) fn unscored(scoring: EnableScoring<'_>) -> EnableScoring<'_> {
    match scoring {
        EnableScoring::Enabled { searcher, .. } => EnableScoring::disabled_from_searcher(searcher),
        disabled => disabled,
    }
}

impl Query for ConstantQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let scored = scoring.is_scoring_enabled();
        let inner = self.inner.weight(unscored(scoring))?;
        Ok(if scored { Box::new(ConstantWeight { inner, score: self.score }) } else { inner })
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct ConstantWeight {
    inner: Box<dyn Weight>,
    score: Score,
}

impl Weight for ConstantWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(ConstScorer::new(self.inner.scorer(reader, 1.0)?, self.score * boost)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.inner.scorer(reader, 1.0)?;
        match scorer.doc() <= doc && scorer.seek(doc) == doc {
            true => Ok(Explanation::new("the same score for every match", self.score)),
            false => Err(no_match(doc)),
        }
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        self.inner.count(reader)
    }

    fn for_each_no_score(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(&[DocId]),
    ) -> tantivy::Result<()> {
        self.inner.for_each_no_score(reader, callback)
    }

    fn for_each_pruning(
        &self,
        mut threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        if self.score <= threshold {
            return Ok(());
        }
        let mut scorer = self.inner.scorer(reader, 1.0)?;
        let mut doc = scorer.doc();
        while doc != TERMINATED {
            threshold = callback(doc, self.score);
            // No other match is better than those there are.
            if self.score <= threshold {
                break;
            }
            doc = scorer.advance();
        }
        Ok(())
    }
}

pub(crate) fn no_match(doc: DocId) -> tantivy::TantivyError {
    tantivy::TantivyError::InvalidArgument(format!("document #{doc} does not match"))
}
