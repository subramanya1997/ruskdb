//! `terms_set`: documents with as many of some values as each of them asks
//! for.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::binary_heap::PeekMut;
use std::fmt;
use std::sync::Arc;

use ruskdb_common::{Problem, Result};
use ruskdb_script::Context;
use serde_json::Value;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{EmptyQuery, EnableScoring, Explanation, Occur, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, TERMINATED, Term};

use super::Building;
use super::compound::combined;
use super::constant::no_match;
use super::functions::{FieldColumn, Numbers};
use super::judged::COST;
use super::options::{Minimum, Options, failed_to_create, illegal, on_shard, token, unreadable};
use super::scripts::asks_script;
use crate::scripts::{Ready, Run};

/// Where it is said how many matches a document needs.
#[derive(Debug, Clone)]
enum Least {
    Field(FieldColumn),
    Script(Ready),
}

impl fmt::Display for Least {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field(field) => write!(f, "long({})", field.name),
            Self::Script(script) => write!(f, "script({script})"),
        }
    }
}

impl Building<'_> {
    pub(super) fn terms_set(&self, body: &Value) -> Result<Box<dyn Query>> {
        const CLAUSE: &str = "terms_set";
        const VALUE: &str = "minimum_should_match";
        const FIELD: &str = "minimum_should_match_field";
        const SCRIPT: &str = "minimum_should_match_script";
        let unknown = |found: &str| unreadable(format!("[{CLAUSE}] unknown token [{found}]"));
        let refused = |key: &str| unreadable(format!("[{CLAUSE}] query does not support [{key}]"));
        let mut fields = Options::body(CLAUSE, body)?.iter();
        let (name, map) = match (fields.next(), fields.next()) {
            (Some((name, Value::Object(map))), None) => (name, map),
            (Some((_, Value::Object(_))), Some(_)) => return Err(unknown("FIELD_NAME")),
            (Some((_, other)), _) => return Err(unknown(token(other))),
            (None, _) => return Err(unknown("END_OBJECT")),
        };
        let options = Options::of(CLAUSE, map);
        options.only(&["terms", VALUE, FIELD, SCRIPT])?;
        let values = match options.get("terms") {
            None => &[],
            Some(Value::Array(values)) if !values.iter().any(|v| v.is_array() || v.is_object()) => {
                &values[..]
            }
            Some(_) => return Err(refused("terms")),
        };
        if values.iter().any(Value::is_null) {
            return Err(unreadable("No value specified for terms query"));
        }
        if [VALUE, FIELD, SCRIPT].iter().filter(|key| options.has(key)).count() > 1 {
            return Err(illegal(format!(
                "A field, script or value has already been specified. Cannot specify more than one of [{VALUE}], \
                 [{FIELD}] and [{SCRIPT}]"
            )));
        }
        if values.is_empty() {
            return self.finish(&options, Box::new(EmptyQuery));
        }

        self.count(values.len())?;
        let each = || values.iter().map(|value| self.exact(name, value)).collect::<Result<Vec<_>>>();
        let covering = |least: Least| {
            self.lenient_field(name, || {
                let each = each()?.into_iter().map(Arc::from).collect();
                Ok(Box::new(CoveringQuery { each, least }))
            })
        };
        let query = if let Some(field) = options.text(FIELD)? {
            let column = self.field_column(&field)?.ok_or_else(|| {
                let reason = format!("failed to find minimum_should_match field [{field}]");
                on_shard(Problem::bad("query_shard_exception", reason))
            })?;
            if !column.is_number() {
                let given = self.type_name(&field);
                return Err(failed_to_create(format!(
                    "the minimum_should_match field [{field}] is of type [{given}] and holds no numbers"
                )));
            }
            covering(Least::Field(column))?
        } else if let Some(script) = options.get(SCRIPT) {
            if !script.is_object() {
                return Err(refused(SCRIPT));
            }
            let mut asked = crate::request::script(script)?;
            if !asked.params.is_object() {
                asked.params = Value::Object(Default::default());
            }
            asked.params["num_terms"] = values.len().into();
            covering(Least::Script(self.compiled(asked, Context::TermsSet)?))?
        } else {
            let Some(minimum) = Minimum::parse(options.get(VALUE))? else {
                return Err(failed_to_create("No minimum should match has been specified"));
            };
            let required = minimum.required(values.len()).max(1);
            self.lenient_field(name, || {
                let clauses = each()?.into_iter().map(|query| (Occur::Should, query));
                Ok(combined(clauses.collect(), required))
            })?
        };
        self.finish(&options, query)
    }
}

/// Documents that match as many of `each` as they ask for.
#[derive(Debug, Clone)]
pub(crate) struct CoveringQuery {
    each: Vec<Arc<dyn Query>>,
    least: Least,
}

impl CoveringQuery {
    pub fn each(&self) -> impl ExactSizeIterator<Item = &dyn Query> {
        self.each.iter().map(|query| &**query)
    }

    /// How many are needed, in words.
    pub fn least(&self) -> impl fmt::Display {
        &self.least
    }

    pub fn asks_script(&self) -> bool {
        let is_asked = match &self.least {
            Least::Field(field) => field.is_made(),
            Least::Script(_) => true,
        };
        is_asked || self.each().any(asks_script)
    }
}

impl Query for CoveringQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(CoveringWeight {
            each: self.each.iter().map(|query| query.weight(scoring)).collect::<tantivy::Result<_>>()?,
            least: self.least.clone(),
            is_scored: scoring.is_scoring_enabled(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.each.iter().for_each(|query| query.query_terms(visitor));
    }
}

struct CoveringWeight {
    each: Vec<Box<dyn Weight>>,
    least: Least,
    is_scored: bool,
}

impl CoveringWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<CoveringScorer> {
        let each = self.each.iter().map(|weight| weight.scorer(segment, boost));
        let each = each.collect::<tantivy::Result<Vec<_>>>()?;
        let docs = each.iter().enumerate().map(|(n, scorer)| Reverse((scorer.doc(), n)));
        let queue = docs.filter(|Reverse((doc, _))| *doc != TERMINATED).collect();
        let alive = || segment.alive_bitset().cloned();
        let least = match &self.least {
            Least::Field(field) => {
                let alive = if field.is_made() { alive() } else { None };
                LeastHere::Field(Box::new(Numbers::on(field, segment)?), Vec::new(), alive)
            }
            Least::Script(script) => LeastHere::Script(Box::new(script.on(segment)), alive()),
        };
        let (size, cost) = (
            each.iter().map(|scorer| scorer.size_hint()).max().unwrap_or(0),
            each.iter().map(|scorer| scorer.cost()).sum(),
        );
        let is_scored = self.is_scored;
        let at = At { doc: 0, is_match: false, matches: 0, needed: 0, score: 0.0 };
        Ok(CoveringScorer { size, cost, inner: RefCell::new(Matches { each, queue, least, is_scored, at }) })
    }
}

impl Weight for CoveringWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(self.open(segment, boost)?))
    }

    fn scorer_danger(
        &self,
        segment: &SegmentReader,
        target: DocId,
        boost: Score,
    ) -> tantivy::Result<(SeekDangerResult, Box<dyn Scorer>)> {
        let mut scorer = self.open(segment, boost)?;
        Ok((scorer.seek_danger(target), Box::new(scorer)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.open(segment, 1.0)?;
        if scorer.seek_danger(doc) != SeekDangerResult::Found {
            return Err(no_match(doc));
        }
        let At { matches, needed, score, .. } = scorer.inner.into_inner().at;
        let what = format!("{matches} matches for {needed} required matches, sum of:");
        let mut sum = Explanation::new_with_string(what, score as Score);
        for weight in &self.each {
            let mut clause = weight.scorer(segment, 1.0)?;
            if clause.doc() <= doc && clause.seek(doc) == doc {
                sum.add_detail(weight.explain(segment, doc)?);
            }
        }
        Ok(sum)
    }
}

enum LeastHere {
    Field(Box<Numbers>, Vec<f64>, Option<AliveBitSet>),
    Script(Box<Run>, Option<AliveBitSet>),
}

impl LeastHere {
    /// How many matches a document needs. Without a number it is not found,
    /// whatever it has.
    fn of(&mut self, doc: DocId) -> Option<usize> {
        let number = match self {
            // Nobody wants to hear what is wrong with deleted ones.
            Self::Field(.., Some(alive)) | Self::Script(_, Some(alive)) if alive.is_deleted(doc) => {
                return None;
            }
            Self::Field(numbers, values, _) => {
                numbers.read(doc, values);
                values.iter().copied().reduce(f64::min)?
            }
            Self::Script(run, _) => run.on(doc, |env| env.run_number()).flatten()?,
        };
        Some((number as usize).max(1))
    }
}

/// Finds out how many matches a document needs no sooner than somebody has
/// to know. What another clause excludes is never shown to a script.
struct CoveringScorer {
    size: u32,
    cost: u64,
    inner: RefCell<Matches>,
}

/// The document a scorer is at.
struct At {
    /// Those before are of no interest any more.
    doc: DocId,
    /// Whether that one is known to match.
    is_match: bool,
    matches: usize,
    needed: usize,
    score: f64,
}

struct Matches {
    each: Vec<Box<dyn Scorer>>,
    /// The next document of every clause that has one.
    queue: BinaryHeap<Reverse<(DocId, usize)>>,
    least: LeastHere,
    is_scored: bool,
    at: At,
}

impl Matches {
    fn next(&self) -> DocId {
        self.queue.peek().map_or(TERMINATED, |Reverse((doc, _))| *doc)
    }

    /// Moves all clauses that are before `target` to it or behind it.
    fn skip_to(&mut self, target: DocId) {
        while let Some(mut first) = self.queue.peek_mut() {
            let Reverse((doc, n)) = *first;
            if doc >= target {
                break;
            }
            match self.each[n].seek(target) {
                TERMINATED => drop(PeekMut::pop(first)),
                next => first.0.0 = next,
            }
        }
        (self.at.doc, self.at.is_match) = (target, target == TERMINATED);
    }

    /// Whether the next document of any clause has enough of them. All
    /// clauses are behind it then.
    fn try_next(&mut self) -> bool {
        let doc = self.next();
        let (mut matches, mut score) = (0, 0.0);
        while let Some(mut first) = self.queue.peek_mut() {
            let Reverse((at, n)) = *first;
            if at != doc {
                break;
            }
            let clause = &mut self.each[n];
            matches += 1;
            if self.is_scored {
                score += f64::from(clause.score());
            }
            match clause.advance() {
                TERMINATED => drop(PeekMut::pop(first)),
                next => first.0.0 = next,
            }
        }
        let needed = self.least.of(doc);
        let is_match = needed.is_some_and(|needed| matches >= needed);
        let doc = if is_match { doc } else { doc + 1 };
        self.at = At { doc, is_match, matches, needed: needed.unwrap_or(0), score };
        is_match
    }

    /// Finds the next match, unless it is there.
    fn settle(&mut self) -> DocId {
        while !self.at.is_match {
            match self.next() {
                TERMINATED => (self.at.doc, self.at.is_match) = (TERMINATED, true),
                _ => {
                    self.try_next();
                }
            }
        }
        self.at.doc
    }
}

impl DocSet for CoveringScorer {
    fn advance(&mut self) -> DocId {
        let inner = self.inner.get_mut();
        // All clauses are behind a match already.
        if inner.settle() != TERMINATED {
            inner.at.is_match = false;
        }
        inner.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        let inner = self.inner.get_mut();
        if inner.at.doc < target {
            inner.skip_to(target);
        }
        inner.settle()
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        let inner = self.inner.get_mut();
        if inner.at.doc < target {
            inner.skip_to(target);
        }
        if !inner.at.is_match && inner.next() == target {
            inner.try_next();
        } else if !inner.at.is_match {
            inner.at.doc = inner.at.doc.max(inner.next());
        }
        match inner.at.is_match && inner.at.doc == target && target != TERMINATED {
            true => SeekDangerResult::Found,
            false => SeekDangerResult::SeekLowerBound(inner.at.doc),
        }
    }

    fn doc(&self) -> DocId {
        self.inner.borrow_mut().settle()
    }

    fn size_hint(&self) -> u32 {
        self.size
    }

    fn cost(&self) -> u64 {
        let is_made = match &self.inner.borrow().least {
            LeastHere::Field(numbers, ..) => numbers.are_made(),
            LeastHere::Script(..) => true,
        };
        if is_made { self.cost.saturating_mul(COST) } else { self.cost }
    }
}

impl Scorer for CoveringScorer {
    fn score(&mut self) -> Score {
        let inner = self.inner.get_mut();
        inner.settle();
        inner.at.score as Score
    }
}
