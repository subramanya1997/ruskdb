//! Nested objects by what they are in: the way back from [`super::query`].

use std::fmt;
use std::sync::Arc;

use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};

use super::levels::{Levels, Way, levels_of};
use super::query::internal;
use crate::query::constant::no_match;
use crate::query::scripts::asks_script;
use crate::query::two_steps::{TwoSteps, in_steps, steps_of};

/// Finds the objects of a level in what `around` finds, all with the same
/// score.
#[derive(Clone)]
pub(crate) struct InsideQuery {
    pub around: Arc<dyn Query>,
    /// The number of the level that `around` looks at, `None` for documents.
    pub from: Option<usize>,
    pub level: usize,
}

impl fmt::Debug for InsideQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { around, level, .. } = self;
        f.debug_struct("Inside").field("level", level).field("around", around).finish()
    }
}

impl Query for InsideQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let searcher = match scoring {
            EnableScoring::Enabled { searcher, .. } => Some(searcher),
            EnableScoring::Disabled { searcher_opt, .. } => searcher_opt,
        };
        let searcher = searcher.ok_or_else(|| {
            tantivy::TantivyError::InternalError("nested objects without a searcher".into())
        })?;
        // There are objects to look at, so the split has levels.
        let levels = levels_of(searcher)?
            .ok_or_else(|| tantivy::TantivyError::InternalError("a split without nested objects".into()))?;
        let around = match self.from {
            None => levels.documents().clone(),
            Some(from) => match levels.level(from).map_err(internal)? {
                Some(level) => level.stats.searcher().clone(),
                None => return Err(tantivy::TantivyError::InternalError("objects in no others".into())),
            },
        };
        let weight = self.around.weight(EnableScoring::disabled_from_searcher(&around))?;
        let asks_script = asks_script(&*self.around);
        Ok(Box::new(InsideWeight { from: self.from, level: self.level, weight, asks_script, levels }))
    }
}

struct InsideWeight {
    from: Option<usize>,
    level: usize,
    weight: Box<dyn Weight>,
    /// Whether a script has a say in what these are in.
    asks_script: bool,
    levels: Arc<Levels>,
}

impl InsideWeight {
    /// The segment around the objects in `reader`, and the way from there.
    fn open(&self, reader: &SegmentReader) -> tantivy::Result<Option<(SegmentReader, Way)>> {
        let levels = &self.levels;
        for documents in levels.documents().segment_readers() {
            let around = match self.from {
                None => documents.clone(),
                Some(from) => {
                    let way = levels.way(None, from, documents.segment_id()).map_err(internal)?;
                    match (way, levels.level(from).map_err(internal)?) {
                        (Some(way), Some(level)) => level.segment(&way).clone(),
                        _ => continue,
                    }
                }
            };
            let way = levels.way(self.from, self.level, around.segment_id()).map_err(internal)?;
            let level = levels.level(self.level).map_err(internal)?;
            if let (Some(way), Some(level)) = (way, level)
                && level.segment(&way).segment_id() == reader.segment_id()
            {
                return Ok(Some((around, way)));
            }
        }
        Ok(None)
    }
}

impl Weight for InsideWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let Some((around, way)) = self.open(reader)? else { return Ok(Box::new(EmptyScorer)) };
        let around = self.weight.scorer(&around, 1.0)?;
        if self.asks_script {
            return Ok(in_steps(AskedObjects::new(steps_of(around), way, boost), reader));
        }
        let mut objects = Objects { around, way, doc: TERMINATED, end: 0, score: boost };
        objects.settle(0);
        Ok(Box::new(objects))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        if steps_of(self.scorer(reader, 1.0)?).first_within(doc..doc + 1).is_none() {
            return Err(no_match(doc));
        }
        Ok(Explanation::new("nested objects of what matches", 1.0))
    }
}

struct Objects {
    around: Box<dyn Scorer>,
    way: Way,
    doc: DocId,
    /// Behind the last object in the current one around.
    end: DocId,
    score: Score,
}

impl Objects {
    /// Goes to the first object from `target` on that is in the current one
    /// around, or in one after it.
    fn settle(&mut self, target: DocId) -> DocId {
        while self.around.doc() != TERMINATED {
            let range = self.way.objects(self.around.doc());
            let first = range.start.max(target);
            if first < range.end {
                (self.doc, self.end) = (first, range.end);
                return first;
            }
            self.around.advance();
        }
        self.doc = TERMINATED;
        TERMINATED
    }
}

impl DocSet for Objects {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.doc += 1;
        if self.doc == self.end {
            self.around.advance();
            return self.settle(self.end);
        }
        self.doc
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        if target >= self.way.num_objects() {
            self.doc = TERMINATED;
            return TERMINATED;
        }
        let around = self.way.parent(target);
        if self.around.doc() < around {
            self.around.seek(around);
        }
        self.settle(target)
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        // As if there were as many in each.
        self.around.size_hint().saturating_mul(2).min(self.way.num_objects())
    }

    fn cost(&self) -> u64 {
        self.around.cost()
    }
}

impl Scorer for Objects {
    fn score(&mut self) -> Score {
        self.score
    }
}

/// The objects in others, or in documents, that a script is asked about.
struct AskedObjects {
    around: Box<dyn TwoSteps>,
    way: Way,
    doc: DocId,
    /// Behind the last object in the current one around.
    end: DocId,
    /// Whether that one matches, once somebody has asked.
    is_match: Option<bool>,
    score: Score,
}

impl AskedObjects {
    fn new(around: Box<dyn TwoSteps>, way: Way, score: Score) -> Self {
        let mut objects = Self { around, way, doc: 0, end: 0, is_match: None, score };
        objects.go_to(0);
        objects
    }

    /// Goes to the first object from `target` on in another one around.
    fn go_to(&mut self, target: DocId) {
        (self.doc, self.is_match) = (TERMINATED, None);
        if target >= self.way.num_objects() {
            return;
        }
        let mut around = self.around.propose(self.way.parent(target));
        while around != TERMINATED {
            let range = self.way.objects(around);
            let first = range.start.max(target);
            if first < range.end {
                (self.doc, self.end) = (first, range.end);
                return;
            }
            around = self.around.propose(around + 1);
        }
    }
}

impl TwoSteps for AskedObjects {
    fn propose(&mut self, target: DocId) -> DocId {
        if self.doc < target {
            match target < self.end {
                true if self.is_match != Some(false) => self.doc = target,
                true => self.go_to(self.end),
                false => self.go_to(target),
            }
        }
        self.doc
    }

    fn follow(&mut self) {
        self.around.follow();
    }

    fn confirm(&mut self) -> bool {
        *self.is_match.get_or_insert_with(|| self.around.confirm())
    }

    fn score(&mut self) -> Score {
        self.score
    }

    fn size_hint(&self) -> u32 {
        self.around.size_hint().saturating_mul(2).min(self.way.num_objects())
    }

    fn cost(&self) -> u64 {
        self.around.cost()
    }
}
