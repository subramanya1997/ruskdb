//! A query that matches fewer documents than the one it wraps: those within
//! certain ranges, those that score high enough, or a share of all.

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use tantivy::columnar::Column;
use tantivy::index::SegmentId;
use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term};

use crate::leaf::SplitStats;

/// The documents of each segment that count. Segments left out have none.
pub(crate) type Ranges = HashMap<SegmentId, Range<DocId>>;

/// One of `max` shares of the documents, which are told apart by a number
/// they hold. The least counts where there are several, so that no document
/// is in two shares. Those without one are in the first.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Share {
    pub field: String,
    pub id: u32,
    pub max: u32,
}

impl Share {
    fn has(&self, number: Option<u64>) -> bool {
        // Spreads numbers that have much in common.
        let mixed = number.map_or(0, |number| {
            let mixed = (number ^ (number >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            mixed ^ (mixed >> 31)
        });
        mixed % u64::from(self.max) == u64::from(self.id)
    }
}

pub(crate) struct Restricted {
    query: Box<dyn Query>,
    docs: Option<Arc<Ranges>>,
    /// The least score, and the statistics to score with even where nobody
    /// asks for scores.
    min_score: Option<(Score, Arc<SplitStats>)>,
    share: Option<Share>,
}

impl Restricted {
    pub(crate) fn to_docs(query: Box<dyn Query>, docs: Ranges) -> Self {
        Self { query, docs: Some(Arc::new(docs)), min_score: None, share: None }
    }

    pub(crate) fn to_share(query: Box<dyn Query>, share: Share) -> Self {
        Self { query, docs: None, min_score: None, share: Some(share) }
    }

    pub(crate) fn to_scores(query: Box<dyn Query>, least: Score, stats: Arc<SplitStats>) -> Self {
        Self { query, docs: None, min_score: Some((least, stats)), share: None }
    }
}

impl Clone for Restricted {
    fn clone(&self) -> Self {
        Self {
            query: self.query.box_clone(),
            docs: self.docs.clone(),
            min_score: self.min_score.clone(),
            share: self.share.clone(),
        }
    }
}

impl fmt::Debug for Restricted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let least = self.min_score.as_ref().map(|(least, _)| least);
        f.debug_struct("Restricted")
            .field("query", &self.query)
            .field("docs", &self.docs)
            .field("min_score", &least)
            .field("share", &self.share)
            .finish()
    }
}

impl Query for Restricted {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let weight = match &self.min_score {
            Some((_, stats)) => {
                let stats: &SplitStats = stats;
                self.query.weight(EnableScoring::enabled_from_statistics_provider(stats, stats.searcher()))?
            }
            None => self.query.weight(scoring)?,
        };
        let min_score = self.min_score.as_ref().map(|(least, _)| *least);
        Ok(Box::new(RestrictedWeight {
            weight,
            docs: self.docs.clone(),
            min_score,
            share: self.share.clone(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct RestrictedWeight {
    weight: Box<dyn Weight>,
    docs: Option<Arc<Ranges>>,
    min_score: Option<Score>,
    share: Option<Share>,
}

impl Weight for RestrictedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let docs = match &self.docs {
            Some(docs) => docs.get(&reader.segment_id()).cloned().unwrap_or(0..0),
            None => 0..TERMINATED,
        };
        let share = match &self.share {
            Some(share) => {
                let column = reader.fast_fields().u64_lenient(&share.field)?;
                Some((share.clone(), column.map(|(column, _)| column)))
            }
            None => None,
        };
        let mut scorer = RestrictedScorer {
            inner: self.weight.scorer(reader, boost)?,
            end: docs.end,
            min_score: self.min_score,
            share,
        };
        if scorer.inner.doc() < docs.start {
            scorer.inner.seek(docs.start);
        }
        scorer.settle();
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!("Document #({doc}) does not match")));
        }
        self.weight.explain(reader, doc)
    }
}

struct RestrictedScorer {
    inner: Box<dyn Scorer>,
    end: DocId,
    min_score: Option<Score>,
    share: Option<(Share, Option<Column<u64>>)>,
}

impl RestrictedScorer {
    /// Moves on to the next document that counts, if this one does not.
    fn settle(&mut self) -> DocId {
        if let Some(least) = self.min_score {
            while self.inner.doc() < self.end && self.inner.score() < least {
                self.inner.advance();
            }
        }
        if let Some((share, column)) = &self.share {
            let number = |doc| column.as_ref().and_then(|column| column.values_for_doc(doc).min());
            while self.inner.doc() < self.end && !share.has(number(self.inner.doc())) {
                self.inner.advance();
            }
        }
        self.doc()
    }
}

impl DocSet for RestrictedScorer {
    fn advance(&mut self) -> DocId {
        if self.doc() == TERMINATED {
            return TERMINATED;
        }
        self.inner.advance();
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() >= target {
            return self.doc();
        }
        if target >= self.end {
            // Nothing after it is of interest, so it need not get there.
            self.end = 0;
            return TERMINATED;
        }
        self.inner.seek(target);
        self.settle()
    }

    fn doc(&self) -> DocId {
        let doc = self.inner.doc();
        if doc < self.end { doc } else { TERMINATED }
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for RestrictedScorer {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}
