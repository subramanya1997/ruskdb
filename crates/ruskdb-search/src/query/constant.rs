//! The same score for every match.

use std::sync::Arc;

use tantivy::query::{AllQuery, EnableScoring, Explanation, Occur, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED, Term};

use super::guarded::bool_of;
use super::runtime::RuntimeQuery;
use super::scripts::ScriptQuery;
use super::two_steps::all_scored;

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
    bool_of(vec![(Occur::Must, query), (Occur::Must, ConstantQuery::boxed(filter, 0.0))], 0)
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
        if !scored {
            return Ok(inner);
        }
        let explained = match (self.inner.downcast_ref::<ScriptQuery>(), self.inner.downcast_ref()) {
            (Some(script), _) if self.score == 1.0 => {
                Some(Explanation::new_with_string(script.to_string(), 1.0))
            }
            (Some(script), _) => {
                Some(Explanation::new_with_string(format!("{script}^{:?}", self.score), self.score))
            }
            (_, Some(runtime)) => Some(RuntimeQuery::explain(runtime, self.score)),
            _ => None,
        };
        Ok(Box::new(ConstantWeight { inner, score: self.score, explained }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct ConstantWeight {
    inner: Box<dyn Weight>,
    score: Score,
    /// Why a match has this score, if there is more to say about it.
    explained: Option<Explanation>,
}

impl Weight for ConstantWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(all_scored(self.inner.scorer(reader, 1.0)?, self.score * boost))
    }

    fn scorer_danger(
        &self,
        reader: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let (found, inner) = self.inner.scorer_danger(reader, target, 1.0)?;
        Ok((found, all_scored(inner, self.score * boost)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        match self.inner.scorer_danger(reader, doc, 1.0)?.0 {
            SeekDangerResult::Found => Ok(match &self.explained {
                Some(explained) => explained.clone(),
                None => Explanation::new("the same score for every match", self.score),
            }),
            SeekDangerResult::SeekLowerBound(_) => Err(no_match(doc)),
        }
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        self.inner.count(reader)
    }

    /// Asks for many documents at a time, as there is nothing to ask about
    /// each of them.
    fn for_each(
        &self,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        self.inner
            .for_each_no_score(reader, &mut |docs| docs.iter().for_each(|doc| callback(*doc, self.score)))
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
        threshold: Score,
        reader: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        if self.score > threshold {
            first_of_same(&mut *self.inner.scorer(reader, 1.0)?, self.score, threshold, callback);
        }
        Ok(())
    }
}

/// Documents that all score the same, until that is not enough any more.
fn first_of_same(
    docs: &mut dyn DocSet,
    score: Score,
    mut threshold: Score,
    callback: &mut dyn FnMut(DocId, Score) -> Score,
) {
    let mut doc = docs.doc();
    while doc != TERMINATED && score > threshold {
        threshold = callback(doc, score);
        doc = docs.advance();
    }
}

pub(crate) fn no_match(doc: DocId) -> tantivy::TantivyError {
    tantivy::TantivyError::InvalidArgument(format!("document #{doc} does not match"))
}
