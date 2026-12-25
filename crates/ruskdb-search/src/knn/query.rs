//! Vectors as a part of a query.

use std::ops::Range;
use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_split::{DocIds, FieldVectors, Magnitudes};
use tantivy::directory::OwnedBytes;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED, TantivyError};

use super::{Nearest, Sought, scan};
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
        let docs = field.docs().map_err(in_tantivy)?;
        let mut scorer = VectorScorer {
            field,
            docs,
            sought: sought.clone(),
            mishap: mishap.clone(),
            pace: Pace::new(),
            boost,
            at: 0,
            doc: TERMINATED,
            score: None,
            window: None,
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

/// Bytes read at first, and at most where all are needed one after another.
const FIRST_WINDOW: usize = 64 << 10;
const LAST_WINDOW: usize = 4 << 20;

/// Some vectors, read together.
struct Window {
    numbers: Range<usize>,
    vectors: OwnedBytes,
    magnitudes: Magnitudes,
}

struct VectorScorer {
    field: FieldVectors,
    docs: DocIds,
    sought: Sought,
    mishap: Mishap,
    pace: Pace,
    boost: Score,
    /// The number of the vector this is at, the document that has it, and
    /// its score once somebody has asked.
    at: usize,
    doc: DocId,
    score: Option<Score>,
    window: Option<Window>,
}

impl VectorScorer {
    /// Goes on from `at` to the first vector that is near enough.
    fn settle(&mut self) -> DocId {
        self.score = None;
        while self.at < self.docs.len() {
            self.pace.step(&self.mishap);
            if self.mishap.is_set() {
                self.at = self.docs.len();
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
        self.doc = if self.at < self.docs.len() { self.docs.get(self.at) } else { TERMINATED };
        self.doc
    }

    /// What cannot be read ends the search.
    fn fail(&self, error: Error) {
        self.mishap.set(match error {
            Error::Problem(problem) => *problem,
            error => Problem::new(500, "exception", error.to_string()),
        });
    }

    fn compare(&mut self) -> Result<Score> {
        let each = self.sought.space.bytes();
        if !self.window.as_ref().is_some_and(|window| window.numbers.contains(&self.at)) {
            let size = match &self.window {
                Some(before) if before.numbers.end == self.at => {
                    (before.vectors.len() * 2).clamp(FIRST_WINDOW, LAST_WINDOW)
                }
                _ => FIRST_WINDOW,
            };
            let numbers = self.at..(self.at + (size / each).max(1)).min(self.docs.len());
            let vectors = self.field.vectors(numbers.clone())?;
            let magnitudes = self.field.magnitudes(numbers.clone())?;
            self.window = Some(Window { numbers, vectors, magnitudes });
        }
        let Some(Window { numbers, vectors, magnitudes }) = &self.window else { return Ok(0.0) };
        let place = self.at - numbers.start;
        Ok(self.sought.scorer.score(&vectors[place * each..(place + 1) * each], magnitudes.get(place)))
    }
}

impl DocSet for VectorScorer {
    fn advance(&mut self) -> DocId {
        if self.at < self.docs.len() {
            self.at += 1;
        }
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        self.at = self.docs.at_or_after(target, self.at);
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.docs.len() as u32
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
