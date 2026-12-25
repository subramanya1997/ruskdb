//! Scoring documents by how near one of their values is to an origin: the
//! newest first, but not only them.

use std::fmt::Debug;

use ruskdb_common::{Error, Kind, Problem, Result};
use ruskdb_split::MappedField;
use serde_json::Value;
use tantivy::columnar::Column;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DateTime, DocId, DocSet, Score, SegmentReader, TERMINATED};

use super::constant::no_match;
use super::mishap::Mishap;
use super::options::{Options, illegal, not_created, not_yet};
use super::{Building, dates};
use crate::knn::refused;
use crate::request::parse::{token, x_content};
use crate::turn::Pace;

/// Something documents have a distance to.
pub(crate) trait Origin: Debug + Clone + Send + Sync + 'static {
    type Distances: Distances;

    /// `None` if no document of the segment has a value.
    fn distances(&self, segment: &SegmentReader) -> tantivy::Result<Option<Self::Distances>>;

    /// What Lucene calls the query.
    const NAME: &'static str;

    /// Where the origin is, for [`NAME`](Self::NAME).
    fn text(&self) -> String;

    /// The distance as it is written there.
    fn pivot_text(pivot: f64) -> String;
}

/// The distances of the documents of a segment.
pub(crate) trait Distances: Send {
    /// That of the nearest value, if the document has any. Documents are
    /// asked for in their order.
    fn of(&mut self, doc: DocId) -> Option<f64>;
}

/// Finds documents that have a value, and scores those half the weight that
/// are the distance `pivot` away.
#[derive(Debug, Clone)]
pub(crate) struct DistanceQuery<O> {
    origin: O,
    pivot: f64,
    boost: Score,
    mishap: Mishap,
}

impl<O: Origin> DistanceQuery<O> {
    fn score(&self, distance: f64, boost: Score) -> Score {
        (f64::from(boost * self.boost) * (self.pivot / (self.pivot + distance))) as f32
    }

    fn text(&self) -> String {
        let text =
            format!("{}(field=,{},pivotDistance={})", O::NAME, self.origin.text(), O::pivot_text(self.pivot));
        if self.boost == 1.0 { text } else { format!("({text})^{:?}", self.boost) }
    }

    /// Calls `each` for every document that has a value.
    fn each(&self, segment: &SegmentReader, mut each: impl FnMut(DocId, f64) -> bool) -> tantivy::Result<()> {
        let Some(mut distances) = self.origin.distances(segment)? else { return Ok(()) };
        let mut pace = Pace::new();
        for start in (0..segment.max_doc()).step_by(1024) {
            pace.step(&self.mishap);
            if self.mishap.is_set() {
                break;
            }
            for doc in start..(start + 1024).min(segment.max_doc()) {
                if let Some(distance) = distances.of(doc)
                    && !each(doc, distance)
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// `query` with its scores multiplied, if it is about a distance.
pub(crate) fn boosted(query: &dyn Query, boost: Score) -> Option<Box<dyn Query>> {
    fn of<O: Origin>(query: &dyn Query, boost: Score) -> Option<Box<dyn Query>> {
        let query = query.downcast_ref::<DistanceQuery<O>>()?;
        Some(Box::new(DistanceQuery { boost: query.boost * boost, ..query.clone() }))
    }
    of::<Moment>(query, boost)
}

/// The query in words, if it is about a distance.
pub(crate) fn text(query: &dyn Query) -> Option<String> {
    query.downcast_ref::<DistanceQuery<Moment>>().map(DistanceQuery::text)
}

impl<O: Origin> Query for DistanceQuery<O> {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl<O: Origin> Weight for DistanceQuery<O> {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let Some(distances) = self.origin.distances(segment)? else { return Ok(Box::new(EmptyScorer)) };
        let mut scorer = DistanceScorer {
            query: self.clone(),
            boost,
            distances,
            pace: Pace::new(),
            distance: 0.0,
            doc: 0,
            max_doc: segment.max_doc(),
        };
        scorer.go_to(0);
        Ok(Box::new(scorer))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let distance = self.origin.distances(segment)?.and_then(|mut distances| distances.of(doc));
        let distance = distance.ok_or_else(|| no_match(doc))?;
        let what = "Distance score, computed as weight * pivotDistance / (pivotDistance + distance) from:";
        let mut told = Explanation::new(what, self.score(distance, 1.0));
        told.add_const("weight", self.boost);
        told.add_const("pivotDistance", self.pivot as f32);
        told.add_const("distance, that of the nearest value to the origin", distance as f32);
        Ok(told)
    }

    fn for_each(
        &self,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score),
    ) -> tantivy::Result<()> {
        self.each(segment, |doc, distance| {
            callback(doc, self.score(distance, 1.0));
            true
        })
    }

    fn for_each_pruning(
        &self,
        mut least: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        self.each(segment, |doc, distance| {
            let score = self.score(distance, 1.0);
            if score > least {
                least = callback(doc, score);
            }
            // Nothing is better than to be there.
            least < self.boost
        })
    }
}

struct DistanceScorer<O: Origin> {
    query: DistanceQuery<O>,
    boost: Score,
    distances: O::Distances,
    pace: Pace,
    distance: f64,
    doc: DocId,
    max_doc: DocId,
}

impl<O: Origin> DistanceScorer<O> {
    fn go_to(&mut self, target: DocId) -> DocId {
        for doc in target..self.max_doc {
            if doc.is_multiple_of(1024) {
                self.pace.step(&self.query.mishap);
                if self.query.mishap.is_set() {
                    break;
                }
            }
            if let Some(distance) = self.distances.of(doc) {
                (self.distance, self.doc) = (distance, doc);
                return doc;
            }
        }
        self.doc = TERMINATED;
        TERMINATED
    }
}

impl<O: Origin> DocSet for DistanceScorer<O> {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED { TERMINATED } else { self.go_to(self.doc + 1) }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target <= self.doc { self.doc } else { self.go_to(target) }
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.max_doc
    }
}

impl<O: Origin> Scorer for DistanceScorer<O> {
    fn score(&mut self) -> Score {
        self.query.score(self.distance, self.boost)
    }
}

/// A moment, in the unit that the values of its field are held in.
#[derive(Debug, Clone)]
pub(crate) struct Moment {
    field: String,
    at: i64,
    /// How far apart two numbers of the column are that differ by one unit.
    unit: i64,
}

pub(crate) struct Times {
    column: Column<DateTime>,
    at: i64,
    unit: i64,
}

impl Distances for Times {
    fn of(&mut self, doc: DocId) -> Option<f64> {
        let away = |time: DateTime| time.into_timestamp_nanos().div_euclid(self.unit).abs_diff(self.at);
        // To add up floating point numbers is all that is done with them.
        self.column.values_for_doc(doc).map(away).min().map(|distance| distance as f64)
    }
}

impl Origin for Moment {
    type Distances = Times;

    const NAME: &'static str = "LongDistanceFeatureQuery";

    fn distances(&self, segment: &SegmentReader) -> tantivy::Result<Option<Times>> {
        let column = segment.fast_fields().column_opt::<DateTime>(&self.field)?;
        Ok(column.map(|column| Times { column, at: self.at, unit: self.unit }))
    }

    fn text(&self) -> String {
        format!("origin={}", self.at)
    }

    fn pivot_text(pivot: f64) -> String {
        format!("{pivot:.0}")
    }
}

impl Building<'_> {
    pub(super) fn distance_feature(&self, body: &Value) -> Result<Box<dyn Query>> {
        const CLAUSE: &str = "distance_feature";
        const PIVOT: &str = "distance_feature.pivot";
        let options = Options::body(CLAUSE, body)?;
        for (option, value) in options.iter() {
            let fits = match option.as_str() {
                "field" | "pivot" => value.is_string(),
                "origin" => !matches!(value, Value::Null | Value::Bool(_)),
                "boost" | "_name" => !value.is_null(),
                _ => return Err(x_content(format!("[{CLAUSE}] unknown field [{option}]"))),
            };
            if !fits {
                let found = token(value);
                return Err(x_content(format!(
                    "[{CLAUSE}] {option} doesn't support values of type: {found}"
                )));
            }
        }
        let missing: Vec<&str> =
            ["field", "origin", "pivot"].into_iter().filter(|option| !options.has(option)).collect();
        let (Some(name), Some(origin), Some(pivot)) =
            (options.text("field")?, options.get("origin"), options.text("pivot")?)
        else {
            return Err(illegal(format!("Required [{}]", missing.join(", "))));
        };
        let query = self.lenient_field(&name, || {
            let unfit = |kind: &str| {
                refused(format!(
                    "Illegal data type of [{kind}]![{CLAUSE}] query can only be run on a date, date_nanos or \
                     geo_point field type!"
                ))
            };
            let Some(field) = self.index.mapped(&name) else { return Err(unfit(self.type_name(&name))) };
            // Nanoseconds in the unit that distances are counted in.
            let unit: i128 = match field.reading().kind {
                Kind::Date => 1_000_000,
                Kind::DateNanos => 1,
                Kind::GeoPoint => return Err(not_yet(format!("[{CLAUSE}] on [geo_point] fields"))),
                other => return Err(unfit(other.name())),
            };
            if !field.fast {
                return Err(not_yet(format!("[{CLAUSE}] on the field [{name}], which has no [doc_values],")));
            }
            let pivot = ruskdb_dates::duration(&pivot, PIVOT).map_err(|why| refused(why.to_string()))?;
            let pivot = pivot / unit;
            if pivot <= 0 {
                return Err(refused(format!("pivotDistance must be > 0, got {pivot}")));
            }
            let at = self.origin_of(field, origin)?.div_euclid(unit);
            let at = at.clamp(i64::MIN.into(), i64::MAX.into()) as i64;
            // A column of an older index counts nanoseconds in any case.
            let unit = (unit / field.reading().date_of_count(1)).max(1) as i64;
            Ok(Box::new(DistanceQuery {
                origin: Moment { field: field.stored_as.clone(), at, unit },
                pivot: pivot as f64,
                boost: 1.0,
                mishap: self.occasion.mishap.clone(),
            }))
        })?;
        self.finish(&options, query)
    }

    fn origin_of(&self, field: &MappedField, origin: &Value) -> Result<i128> {
        dates::end_of(field, origin, self.now).map_err(|error| match error {
            Error::Problem(mut problem) => match problem.cause.take() {
                // A range says once more what was to be read.
                Some(mut cause) => {
                    let why = cause.cause.take().map(|why| why.reason);
                    not_created(Problem::bad("parse_exception", why.unwrap_or(cause.reason)))
                }
                None => Error::Problem(problem),
            },
            other => other,
        })
    }
}
