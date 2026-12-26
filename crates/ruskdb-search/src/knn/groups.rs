//! Nested objects of which only the nearest counts in what they are in.

use std::ops::Range;
use std::sync::Arc;

use ruskdb_common::Result;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentOrdinal, SegmentReader, TERMINATED};

use super::Place;
use crate::nested::levels::{Levels, Way, levels_of};
use crate::query::no_match;

/// What the objects of a segment are in.
#[derive(Clone)]
pub(crate) struct Within {
    documents: SegmentReader,
    to_objects: Way,
    /// From what is found once only, if that is not the document.
    groups: Option<Way>,
}

impl Within {
    /// For a segment of the level in `place`.
    pub fn open(levels: &Levels, place: &Place, segment: SegmentOrdinal) -> Result<Option<Self>> {
        let Some(level) = place.level else { return Ok(None) };
        let Some((home, to_objects)) = levels.home(level, segment)? else { return Ok(None) };
        let documents = levels.documents().segment_reader(home).clone();
        let groups = match place.around.filter(|_| place.is_grouped()) {
            None => None,
            Some(around) => {
                let way = levels.way(None, around, documents.segment_id())?;
                match (way, levels.level(around)?) {
                    (Some(way), Some(outer)) => {
                        levels.way(Some(around), level, outer.segment(&way).segment_id())?
                    }
                    _ => return Ok(None),
                }
            }
        };
        Ok(Some(Self { documents, to_objects, groups }))
    }

    pub fn documents(&self) -> &SegmentReader {
        &self.documents
    }

    /// The document that an object is in.
    #[inline]
    pub fn document(&self, object: DocId) -> DocId {
        self.to_objects.parent(object)
    }

    /// Whether that has not been deleted.
    #[inline]
    pub fn is_alive(&self, object: DocId) -> bool {
        self.documents.alive_bitset().is_none_or(|alive| alive.is_alive(self.document(object)))
    }

    /// What is found by the nearest object in it.
    #[inline]
    pub fn group(&self, object: DocId) -> DocId {
        self.groups.as_ref().unwrap_or(&self.to_objects).parent(object)
    }

    /// The objects that are in the same as `object`.
    fn beside(&self, object: DocId) -> Range<DocId> {
        self.groups.as_ref().unwrap_or(&self.to_objects).objects(self.group(object))
    }
}

/// Of the objects that a query finds in the same document, or in the same
/// object further out, the one with the best score.
#[derive(Debug, Clone)]
pub(crate) struct BestOfEach {
    pub objects: Arc<dyn Query>,
    pub place: Place,
}

impl Query for BestOfEach {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let searcher = scoring.searcher().ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument("vectors are only to be had from an index".into())
        })?;
        let (searcher, place) = (searcher.clone(), self.place.clone());
        Ok(Box::new(BestWeight { objects: self.objects.weight(scoring)?, searcher, place }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a tantivy::Term, bool)) {
        self.objects.query_terms(visitor);
    }
}

struct BestWeight {
    objects: Box<dyn Weight>,
    searcher: Searcher,
    place: Place,
}

impl Weight for BestWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let id = reader.segment_id();
        let segment = self.searcher.segment_readers().iter().position(|segment| segment.segment_id() == id);
        let within = match (levels_of(&self.searcher)?, segment) {
            (Some(levels), Some(segment)) => Within::open(&levels, &self.place, segment as SegmentOrdinal)
                .map_err(crate::nested::query::internal)?,
            _ => None,
        };
        let Some(within) = within else { return Ok(Box::new(EmptyScorer)) };
        let objects = self.objects.scorer(reader, boost)?;
        let mut best = BestScorer { objects, within, doc: TERMINATED, score: 0.0 };
        best.settle();
        Ok(Box::new(best))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        match scorer.doc() <= doc && scorer.seek(doc) == doc {
            true => self.objects.explain(reader, doc),
            false => Err(no_match(doc)),
        }
    }
}

struct BestScorer {
    /// At the first one of those that have not been looked at.
    objects: Box<dyn Scorer>,
    within: Within,
    doc: DocId,
    score: Score,
}

impl BestScorer {
    /// Goes through all that are in the same as the next one.
    fn settle(&mut self) -> DocId {
        self.doc = self.objects.doc();
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.score = self.objects.score();
        let end = self.within.beside(self.doc).end;
        loop {
            let object = self.objects.advance();
            if object >= end {
                return self.doc;
            }
            let score = self.objects.score();
            if score > self.score {
                (self.doc, self.score) = (object, score);
            }
        }
    }
}

impl DocSet for BestScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED { TERMINATED } else { self.settle() }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        if target >= self.within.to_objects.num_objects() {
            self.doc = TERMINATED;
            return TERMINATED;
        }
        // Which one is the best does not depend on where one starts to look.
        let first = self.within.beside(target).start;
        if self.objects.doc() < first {
            self.objects.seek(first);
        }
        while self.settle() < target {}
        self.doc
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.objects.size_hint()
    }
}

impl Scorer for BestScorer {
    fn score(&mut self) -> Score {
        self.score
    }
}
