//! Vectors as a part of a query.

use std::sync::Arc;

use ruskdb_common::{Error, Result};
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED, TantivyError, Term};

use super::{Nearest, Sought, VectorReader, scan};
use crate::query::mishap::Mishap;
use crate::query::no_match;
use crate::turn::Pace;

/// The documents that have been found to be nearest.
#[derive(Debug, Clone)]
pub(crate) struct NearestQuery(pub Arc<Nearest>);

impl Query for NearestQuery {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for NearestQuery {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let docs = self.0.in_segment(reader.segment_id()).to_vec();
        Ok(Box::new(NearestScorer { docs, at: 0, boost }))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let docs = self.0.in_segment(reader.segment_id());
        match docs.binary_search_by_key(&doc, |(doc, _)| *doc) {
            Ok(at) => Ok(Explanation::new("within top k documents", docs[at].1)),
            Err(_) => Err(no_match(doc)),
        }
    }
}

/// The same with what they were found by, to explain it.
#[derive(Debug)]
pub(crate) struct RankedQuery {
    pub ranked: NearestQuery,
    pub by: Box<dyn Query>,
}

impl Clone for RankedQuery {
    fn clone(&self) -> Self {
        Self { ranked: self.ranked.clone(), by: self.by.box_clone() }
    }
}

impl Query for RankedQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(RankedWeight { ranked: self.ranked.clone(), by: self.by.weight(scoring)? }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.by.query_terms(visitor);
    }
}

struct RankedWeight {
    ranked: NearestQuery,
    by: Box<dyn Weight>,
}

impl Weight for RankedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        self.ranked.scorer(reader, boost)
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let score = Weight::explain(&self.ranked, reader, doc)?.value();
        let mut told = Explanation::new("the score its retrievers gave it, after it was found by:", score);
        // Documents may have been put there that it does not match.
        let by = self.by.explain(reader, doc);
        told.add_detail(by.unwrap_or_else(|_| Explanation::new("no match in the query", 0.0)));
        Ok(told)
    }
}

struct NearestScorer {
    docs: Vec<(DocId, Score)>,
    at: usize,
    boost: Score,
}

impl DocSet for NearestScorer {
    fn advance(&mut self) -> DocId {
        self.at = (self.at + 1).min(self.docs.len());
        self.doc()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.at += self.docs[self.at..].partition_point(|(doc, _)| *doc < target);
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.docs.get(self.at).map_or(TERMINATED, |(doc, _)| *doc)
    }

    fn size_hint(&self) -> u32 {
        self.docs.len() as u32
    }
}

impl Scorer for NearestScorer {
    fn score(&mut self) -> Score {
        self.docs.get(self.at).map_or(0.0, |(_, score)| score * self.boost)
    }
}

/// Every document that has a vector, with how near it is.
#[derive(Debug, Clone)]
pub(crate) struct VectorQuery {
    pub sought: Sought,
    pub mishap: Mishap,
}

impl Query for VectorQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let searcher = scoring.searcher().ok_or_else(|| {
            TantivyError::InvalidArgument("vectors are only to be had from an index".into())
        })?;
        Ok(Box::new(VectorWeight { query: self.clone(), searcher: searcher.clone() }))
    }
}

struct VectorWeight {
    query: VectorQuery,
    searcher: Searcher,
}

fn in_tantivy(error: Error) -> TantivyError {
    TantivyError::InternalError(error.to_string())
}

impl Weight for VectorWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let VectorQuery { sought, mishap } = &self.query;
        let directory = self.searcher.index().directory();
        let Some(field) = scan::open(directory, reader, sought).map_err(in_tantivy)? else {
            return Ok(Box::new(EmptyScorer));
        };
        let mut scorer = VectorScorer {
            vectors: VectorReader::new(field).map_err(in_tantivy)?,
            sought: sought.clone(),
            mishap: mishap.clone(),
            pace: Pace::new(),
            boost,
            at: 0,
            doc: TERMINATED,
            score: None,
        };
        scorer.settle();
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        match scorer.doc() <= doc && scorer.seek(doc) == doc {
            true => {
                let score = scorer.score();
                let said = format!("found vector with calculated similarity: {score:?}");
                Ok(Explanation::new_with_string(said, score))
            }
            false => Err(no_match(doc)),
        }
    }
}

struct VectorScorer {
    vectors: VectorReader,
    sought: Sought,
    mishap: Mishap,
    pace: Pace,
    boost: Score,
    /// The number of the vector this is at, the document that has it, and
    /// its score once somebody has asked.
    at: usize,
    doc: DocId,
    score: Option<Score>,
}

impl VectorScorer {
    /// Goes on from `at` to the first vector that is near enough.
    fn settle(&mut self) -> DocId {
        self.score = None;
        while self.at < self.vectors.docs().len() {
            self.pace.step(&self.mishap);
            if self.mishap.is_set() {
                self.at = self.vectors.docs().len();
                break;
            }
            let Some(least) = self.sought.least else { break };
            match self.compare() {
                Ok(score) if score < least => self.at += 1,
                Ok(score) => {
                    self.score = Some(score);
                    break;
                }
                Err(error) => self.fail(error),
            }
        }
        self.doc =
            if self.at < self.vectors.docs().len() { self.vectors.docs().get(self.at) } else { TERMINATED };
        self.doc
    }

    /// What cannot be read ends the search.
    fn fail(&self, error: Error) {
        self.mishap.unreadable(error);
    }

    fn compare(&mut self) -> Result<Score> {
        let (vector, magnitude) = self.vectors.get(self.at)?;
        Ok(self.sought.scorer.score(vector, magnitude))
    }
}

impl DocSet for VectorScorer {
    fn advance(&mut self) -> DocId {
        if self.at < self.vectors.docs().len() {
            self.at += 1;
        }
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        self.at = self.vectors.docs().at_or_after(target, self.at);
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.vectors.docs().len() as u32
    }
}

impl Scorer for VectorScorer {
    fn score(&mut self) -> Score {
        if self.score.is_none() && self.doc != TERMINATED {
            let score = self.compare().unwrap_or_else(|error| {
                self.fail(error);
                0.0
            });
            self.score = Some(score);
        }
        self.score.unwrap_or(0.0) * self.boost
    }
}
