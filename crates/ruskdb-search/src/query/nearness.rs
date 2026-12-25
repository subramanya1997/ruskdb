//! `distance_feature`: a document counts for more the nearer a moment in it is
//! to another one.

use std::fmt;
use std::sync::Arc;

use ruskdb_common::{Kind, Problem, Result};
use serde_json::Value;
use tantivy::query::{EmptyQuery, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DateTime, DocId, DocSet, Score, SegmentReader};

use super::constant::{no_match, unscored};
use super::functions::FieldColumn;
use super::options::{Options, failed_to_create, illegal, not_yet, scalar_text, token, unreadable};
use super::{Building, dates};
use crate::fetch::Values;
use crate::request::time_value;

const CLAUSE: &str = "distance_feature";

fn cannot_read(reason: String) -> ruskdb_common::Error {
    Problem::bad("x_content_parse_exception", format!("[{CLAUSE}] {reason}")).into()
}

/// Documents with a value in `field`.
#[derive(Debug, Clone)]
pub(crate) struct NearnessQuery {
    with_value: Arc<dyn Query>,
    field: FieldColumn,
    /// This and the pivot are counted in steps of so many nanoseconds.
    step: i128,
    origin: i128,
    /// How far away a value counts for half as much as at the origin.
    pivot: i128,
}

impl Building<'_> {
    pub(super) fn distance_feature(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body(CLAUSE, body)?;
        const NEEDED: [&str; 3] = ["field", "origin", "pivot"];
        let known = |key: &str| NEEDED.contains(&key) || matches!(key, "boost" | "_name");
        if let Some((unknown, _)) = options.iter().find(|(key, _)| !known(key)) {
            return Err(cannot_read(format!("unknown field [{unknown}]")));
        }
        let missing: Vec<&str> = NEEDED.into_iter().filter(|key| !options.has(key)).collect();
        if !missing.is_empty() {
            return Err(illegal(format!("Required [{}]", missing.join(", "))));
        }
        let text = |key: &str| match options.get(key) {
            Some(Value::String(text)) => Ok(text.clone()),
            other => {
                let given = token(other.unwrap_or(&Value::Null));
                Err(cannot_read(format!("{key} doesn't support values of type: {given}")))
            }
        };
        let (name, pivot) = (text("field")?, text("pivot")?);
        let Some(mapped) = self.index.mapper.mapped(&name) else {
            return self.finish(&options, Box::new(EmptyQuery));
        };
        match mapped.reading().kind {
            Kind::Date | Kind::DateNanos => {}
            Kind::GeoPoint => return Err(not_yet(format!("[{CLAUSE}] on the geo_point field [{name}]"))),
            _ => {
                return Err(failed_to_create(format!(
                    "Illegal data type of [{}]![{CLAUSE}] query can only be run on a date, date_nanos or \
                     geo_point field type!",
                    self.type_name(&name)
                )));
            }
        }
        let field = self.field_column(&name)?;
        let field = field.ok_or_else(|| failed_to_create(format!("the field [{name}] has no column")))?;
        let step = dates::step(mapped);
        let origin = options.get("origin").unwrap_or(&Value::Null);
        scalar_text(origin).map_err(|_| unreadable(format!("[{CLAUSE}] [origin] is no date")))?;
        let origin = dates::ending(mapped, origin, self.now)?.div_euclid(step);
        let time = time_value("distance_feature.pivot", &pivot).map_err(failed_to_create)?;
        let pivot = time.map_or(-1, |time| time.as_nanos() as i128 / step);
        if pivot <= 0 {
            return Err(failed_to_create(format!("pivotDistance must be > 0, got {pivot}")));
        }
        let with_value = self.index.exists(&name)?.into();
        self.finish(&options, Box::new(NearnessQuery { with_value, field, step, origin, pivot }))
    }
}

impl fmt::Display for NearnessQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { field, origin, pivot, .. } = self;
        write!(f, "LongDistanceFeatureQuery(field={},origin={origin},pivotDistance={pivot})", field.name)
    }
}

impl Query for NearnessQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let with_value = self.with_value.weight(unscored(scoring))?;
        if !scoring.is_scoring_enabled() {
            return Ok(with_value);
        }
        Ok(Box::new(NearnessWeight { with_value, query: self.clone() }))
    }
}

struct NearnessWeight {
    with_value: Box<dyn Weight>,
    query: NearnessQuery,
}

impl NearnessWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<NearnessScorer> {
        let docs = self.with_value.scorer(segment, 1.0)?;
        let values = self.query.field.on(segment)?;
        let NearnessQuery { step, origin, pivot, .. } = self.query;
        Ok(NearnessScorer { docs, values, step, origin, pivot: pivot as f64, boost: boost.into() })
    }
}

impl Weight for NearnessWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(self.open(segment, boost)?))
    }

    fn count(&self, segment: &SegmentReader) -> tantivy::Result<u32> {
        self.with_value.count(segment)
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.open(segment, 1.0)?;
        if scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(no_match(doc));
        }
        let what = "weight * pivot / (pivot + distance between the value and the origin)";
        let mut nearness = Explanation::new(what, scorer.score());
        nearness.add_const("weight", 1.0);
        nearness.add_const("pivot", scorer.pivot as Score);
        nearness.add_const("distance", scorer.distance().unwrap_or(0) as Score);
        Ok(nearness)
    }
}

struct NearnessScorer {
    docs: Box<dyn Scorer>,
    values: Values,
    step: i128,
    origin: i128,
    pivot: f64,
    boost: f64,
}

impl NearnessScorer {
    /// Of the value that is nearest.
    fn distance(&self) -> Option<i128> {
        let Values::Date(column, unit) = &self.values else { return None };
        let steps = |count: i64| (i128::from(count) * i128::from(*unit)).div_euclid(self.step);
        let away = |date: DateTime| (steps(date.into_timestamp_nanos()) - self.origin).abs();
        column.values_for_doc(self.docs.doc()).map(away).min()
    }
}

impl DocSet for NearnessScorer {
    fn advance(&mut self) -> DocId {
        self.docs.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.docs.seek(target)
    }

    fn doc(&self) -> DocId {
        self.docs.doc()
    }

    fn size_hint(&self) -> u32 {
        self.docs.size_hint()
    }

    fn cost(&self) -> u64 {
        self.docs.cost()
    }
}

impl Scorer for NearnessScorer {
    fn score(&mut self) -> Score {
        let near = |distance| self.pivot / (self.pivot + distance as f64);
        (self.boost * self.distance().map_or(0.0, near)) as Score
    }
}
