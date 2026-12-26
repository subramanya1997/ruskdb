//! Documents by the nested objects they have.

use std::fmt;
use std::sync::Arc;

use serde_json::Value;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::Schema;
use tantivy::{COLLECT_BLOCK_BUFFER_LEN, DocId, DocSet, Score, SegmentReader, TERMINATED};

use super::levels::{Levels, OpenLevel, Way, levels_of};
use crate::describe::with_names;
use crate::query::constant::no_match;
use crate::query::scripts::asks_script;
use crate::query::two_steps::{TwoSteps, in_steps, steps_of};
use crate::together::Together;

/// What the score of a document is made of those of its objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Avg,
    Max,
    Min,
    Sum,
    /// Nothing: it is zero.
    None,
}

impl Mode {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "avg" => Self::Avg,
            "max" => Self::Max,
            "min" => Self::Min,
            "sum" => Self::Sum,
            "none" => Self::None,
            _ => return None,
        })
    }
}

/// The scores of the objects of one parent, as they come.
struct Scores {
    mode: Mode,
    sum: f64,
    count: u32,
}

impl Scores {
    fn new(mode: Mode) -> Self {
        Self { mode, sum: 0.0, count: 0 }
    }

    fn add(&mut self, score: Score) {
        let score = f64::from(score);
        self.sum = match self.mode {
            _ if self.count == 0 => score,
            Mode::Avg | Mode::Sum => self.sum + score,
            Mode::Max => self.sum.max(score),
            Mode::Min => self.sum.min(score),
            Mode::None => 0.0,
        };
        self.count += 1;
    }

    fn result(&self) -> Score {
        match self.mode {
            Mode::None => 0.0,
            Mode::Avg => (self.sum / f64::from(self.count.max(1))) as Score,
            _ => self.sum as Score,
        }
    }
}

/// Finds what has an object that `objects` finds, among the documents or
/// among the objects of the level around.
#[derive(Clone)]
pub(crate) struct NestedQuery {
    pub objects: Arc<dyn Query>,
    pub mode: Mode,
    /// The number of the level that is asked for what it is in. `None` for
    /// the documents.
    pub around: Option<usize>,
    /// The number of the level of the objects, and their schema.
    pub level: usize,
    pub schema: Schema,
    /// These objects in all splits.
    pub together: Arc<Together>,
}

impl fmt::Debug for NestedQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { objects, mode, level, .. } = self;
        f.debug_struct("Nested").field("level", level).field("mode", mode).field("objects", objects).finish()
    }
}

impl Query for NestedQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let searcher = match scoring {
            EnableScoring::Enabled { searcher, .. } => searcher,
            EnableScoring::Disabled { searcher_opt: Some(searcher), .. } => searcher,
            EnableScoring::Disabled { .. } => {
                return Err(tantivy::TantivyError::InternalError("nested objects without a searcher".into()));
            }
        };
        let mode = if scoring.is_scoring_enabled() { self.mode } else { Mode::None };
        let Some(levels) = levels_of(searcher)? else { return Ok(Box::new(Nothing)) };
        let Some(level) = levels.level(self.level).map_err(internal)?.cloned() else {
            return Ok(Box::new(Nothing));
        };
        let stats = level.stats.within(&self.together);
        let searcher = stats.searcher();
        let objects = self.objects.weight(match mode {
            Mode::None => EnableScoring::disabled_from_searcher(searcher),
            _ => EnableScoring::enabled_from_statistics_provider(&stats, searcher),
        })?;
        let asks_script = asks_script(&*self.objects);
        Ok(Box::new(NestedWeight { query: self.clone(), mode, objects, asks_script, levels, level }))
    }
}

pub(crate) fn internal(error: ruskdb_common::Error) -> tantivy::TantivyError {
    match error {
        // Trouble with the bucket stays what it is.
        storage @ ruskdb_common::Error::Storage(_) => std::io::Error::other(storage).into(),
        other => tantivy::TantivyError::InternalError(other.to_string()),
    }
}

/// For a split without such objects.
struct Nothing;

impl Weight for Nothing {
    fn scorer(&self, _: &SegmentReader, _: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(EmptyScorer))
    }

    fn explain(&self, _: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        Err(no_match(doc))
    }
}

struct NestedWeight {
    query: NestedQuery,
    mode: Mode,
    objects: Box<dyn Weight>,
    /// Whether a script has a say in which objects match.
    asks_script: bool,
    levels: Arc<Levels>,
    level: Arc<OpenLevel>,
}

impl NestedWeight {
    fn way(&self, reader: &SegmentReader) -> tantivy::Result<Option<Way>> {
        self.levels.way(self.query.around, self.query.level, reader.segment_id()).map_err(internal)
    }
}

impl Weight for NestedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let Some(way) = self.way(reader)? else { return Ok(Box::new(EmptyScorer)) };
        let objects = self.objects.scorer(self.level.segment(&way), boost)?;
        if self.asks_script {
            return Ok(in_steps(AskedParents::new(steps_of(objects), way, self.mode), reader));
        }
        Ok(match self.mode {
            Mode::None => Box::new(Parents::new(objects, way)),
            mode => Box::new(ScoredParents::new(objects, way, mode)),
        })
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let way = self.way(reader)?.ok_or_else(|| no_match(doc))?;
        let (range, segment) = (way.objects(doc), self.level.segment(&way));
        let mut objects = steps_of(self.objects.scorer(segment, 1.0)?);
        let (mut scores, mut best) = (Scores::new(self.mode), None);
        let mut next = objects.first_within(range.clone());
        while let Some(object) = next {
            let score = if self.mode == Mode::None { 0.0 } else { objects.score() };
            scores.add(score);
            if best.is_none_or(|(_, most)| score > most) {
                best = Some((object, score));
            }
            next = objects.first_within(object + 1..range.end);
        }
        let Some((best, _)) = best else { return Err(no_match(doc)) };
        let text = format!(
            "Score based on {} child docs in range from {} to {}, using score mode {:?}",
            scores.count,
            range.start,
            range.end - 1,
            self.mode
        );
        let mut explanation = Explanation::new_with_string(text, scores.result());
        if self.mode != Mode::None {
            explanation.add_detail(renamed(&self.objects.explain(segment, best)?, &self.query.schema)?);
        }
        Ok(explanation)
    }
}

/// Puts the names of fields where their numbers are, which nobody further
/// out could tell from those of other fields.
fn renamed(explanation: &Explanation, schema: &Schema) -> tantivy::Result<Explanation> {
    fn copy(node: &Value, schema: &Schema) -> Explanation {
        let text = |node: &Value| with_names(node.as_str().unwrap_or_default(), schema);
        let value = node["value"].as_f64().unwrap_or_default() as Score;
        let mut out = Explanation::new_with_string(text(&node["description"]), value);
        node["context"].as_array().into_iter().flatten().for_each(|line| out.add_context(text(line)));
        let details = node["details"].as_array().into_iter().flatten();
        details.for_each(|node| out.add_detail(copy(node, schema)));
        out
    }
    // Its parts cannot be reached but by writing it.
    let internal = |error: serde_json::Error| tantivy::TantivyError::InternalError(error.to_string());
    let written = serde_json::to_string(explanation).map_err(internal)?;
    Ok(copy(&serde_json::from_str(&written).map_err(internal)?, schema))
}

/// The parents of objects, by the block.
struct Parents {
    objects: Box<dyn Scorer>,
    way: Way,
    found: [DocId; COLLECT_BLOCK_BUFFER_LEN],
    at: usize,
    len: usize,
    /// How many objects to look up next. After a jump they may be in vain.
    batch: usize,
    room: Vec<u64>,
}

impl Parents {
    fn new(objects: Box<dyn Scorer>, way: Way) -> Self {
        let found = [TERMINATED; COLLECT_BLOCK_BUFFER_LEN];
        let mut parents = Self { objects, way, found, at: 0, len: 0, batch: 1, room: Vec::new() };
        parents.fill(None);
        parents
    }

    /// Finds the next ones after `last`.
    fn fill(&mut self, last: Option<DocId>) {
        (self.at, self.len) = (0, 0);
        while self.objects.doc() != TERMINATED {
            let mut objects = [0; COLLECT_BLOCK_BUFFER_LEN];
            let count = match self.batch {
                COLLECT_BLOCK_BUFFER_LEN => self.objects.fill_buffer(&mut objects),
                batch => {
                    let mut count = 0;
                    while count < batch && self.objects.doc() != TERMINATED {
                        objects[count] = self.objects.doc();
                        count += 1;
                        self.objects.advance();
                    }
                    count
                }
            };
            self.batch = (self.batch * 2).min(COLLECT_BLOCK_BUFFER_LEN);
            self.way.parents(&mut objects[..count], &mut self.room);
            let mut before = last;
            for parent in &objects[..count] {
                if before != Some(*parent) {
                    self.found[self.len] = *parent;
                    self.len += 1;
                    before = Some(*parent);
                }
            }
            if self.len > 0 {
                return;
            }
            // All of them are in one that has many.
            let next = last.map_or(0, |last| self.way.first(last + 1));
            if self.objects.doc() < next {
                self.objects.seek(next);
            }
        }
    }
}

impl DocSet for Parents {
    fn advance(&mut self) -> DocId {
        let last = self.doc();
        self.at += 1;
        if self.at >= self.len && last != TERMINATED {
            self.fill(Some(last));
        }
        self.doc()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() >= target {
            return self.doc();
        }
        if self.found[self.len - 1] >= target {
            self.at += self.found[self.at..self.len].partition_point(|parent| *parent < target);
            return self.doc();
        }
        let last = self.found[self.len - 1];
        let first = self.way.first(target);
        if first >= self.way.num_objects() {
            self.objects.seek(TERMINATED);
        } else if self.objects.doc() < first {
            self.objects.seek(first);
        }
        self.batch = 1;
        self.fill(Some(last));
        self.doc()
    }

    fn fill_buffer(&mut self, buffer: &mut [DocId; COLLECT_BLOCK_BUFFER_LEN]) -> usize {
        let mut count = 0;
        while self.doc() != TERMINATED {
            let ready = &self.found[self.at..self.len];
            let taken = ready.len().min(buffer.len() - count);
            buffer[count..count + taken].copy_from_slice(&ready[..taken]);
            count += taken;
            self.at += taken - 1;
            self.advance();
            if count == buffer.len() {
                break;
            }
        }
        count
    }

    fn doc(&self) -> DocId {
        if self.at < self.len { self.found[self.at] } else { TERMINATED }
    }

    fn size_hint(&self) -> u32 {
        self.objects.size_hint()
    }

    fn cost(&self) -> u64 {
        self.objects.cost()
    }
}

impl Scorer for Parents {
    fn score(&mut self) -> Score {
        0.0
    }
}

/// The parents of objects, with scores.
struct ScoredParents {
    objects: Box<dyn Scorer>,
    way: Way,
    mode: Mode,
    doc: DocId,
    /// Of the current one, once somebody has asked for it. The objects are
    /// then behind those of it.
    score: Option<Score>,
}

impl ScoredParents {
    fn new(objects: Box<dyn Scorer>, way: Way, mode: Mode) -> Self {
        let mut parents = Self { objects, way, mode, doc: TERMINATED, score: None };
        parents.settle();
        parents
    }

    /// Goes to the parent of the current object.
    fn settle(&mut self) -> DocId {
        self.score = None;
        self.doc = match self.objects.doc() {
            TERMINATED => TERMINATED,
            object => self.way.parent(object),
        };
        self.doc
    }
}

impl DocSet for ScoredParents {
    fn advance(&mut self) -> DocId {
        match (self.doc, self.score) {
            (TERMINATED, _) => TERMINATED,
            (_, Some(_)) => self.settle(),
            (doc, None) => self.seek(doc + 1),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target {
            return self.doc;
        }
        let first = self.way.first(target);
        if first >= self.way.num_objects() {
            self.objects.seek(TERMINATED);
        } else if self.objects.doc() < first {
            self.objects.seek(first);
        }
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.objects.size_hint()
    }

    fn cost(&self) -> u64 {
        self.objects.cost()
    }
}

impl Scorer for ScoredParents {
    fn score(&mut self) -> Score {
        if let Some(score) = self.score {
            return score;
        }
        if self.doc == TERMINATED {
            return 0.0;
        }
        let end = self.way.first(self.doc + 1);
        let mut scores = Scores::new(self.mode);
        while self.objects.doc() < end {
            scores.add(self.objects.score());
            self.objects.advance();
        }
        *self.score.insert(scores.result())
    }
}

/// The parents of objects that a script is asked about. It sees none of a
/// parent that some other clause leaves out.
struct AskedParents {
    objects: Box<dyn TwoSteps>,
    way: Way,
    mode: Mode,
    doc: DocId,
    /// Behind the last object of that one.
    end: DocId,
    /// The first of its objects that may match, and then the first that does.
    object: DocId,
    score: Option<Score>,
}

impl AskedParents {
    fn new(objects: Box<dyn TwoSteps>, way: Way, mode: Mode) -> Self {
        let mut parents = Self { objects, way, mode, doc: 0, end: 0, object: 0, score: None };
        parents.go_to(0);
        parents
    }

    /// Goes to the parent of the next object from `first` on.
    fn go_to(&mut self, first: DocId) {
        self.score = None;
        self.object = self.objects.propose(if first < self.way.num_objects() { first } else { TERMINATED });
        (self.doc, self.end) = match self.object {
            TERMINATED => (TERMINATED, TERMINATED),
            object => {
                let doc = self.way.parent(object);
                (doc, self.way.first(doc + 1))
            }
        };
    }
}

impl TwoSteps for AskedParents {
    fn propose(&mut self, target: DocId) -> DocId {
        if self.doc < target {
            self.go_to(self.way.first(target));
        }
        self.doc
    }

    fn follow(&mut self) {
        self.objects.follow();
    }

    fn confirm(&mut self) -> bool {
        let found = self.objects.first_within(self.object..self.end);
        found.inspect(|object| self.object = *object).is_some()
    }

    fn score(&mut self) -> Score {
        if let Some(score) = self.score {
            return score;
        }
        let mut scores = Scores::new(self.mode);
        let mut next = Some(self.object).filter(|_| self.mode != Mode::None);
        while let Some(object) = next {
            scores.add(self.objects.score());
            next = self.objects.first_within(object + 1..self.end);
        }
        *self.score.insert(scores.result())
    }

    fn size_hint(&self) -> u32 {
        self.objects.size_hint()
    }

    fn cost(&self) -> u64 {
        self.objects.cost()
    }
}
