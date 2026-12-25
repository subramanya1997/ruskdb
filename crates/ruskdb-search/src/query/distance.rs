//! Scoring documents by how near one of their values is to an origin: the
//! newest first, but not only them.

use std::fmt::Debug;

use ruskdb_common::{Error, Kind, Problem, Result};
use ruskdb_geo::{NOT_NUMBERS, Point, metres_of};
use ruskdb_split::{MappedField, Scalar};
use serde_json::Value;
use tantivy::columnar::Column;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DateTime, DocId, DocSet, Score, SegmentReader, TERMINATED};

use super::constant::no_match;
use super::mishap::Mishap;
use super::options::{Options, illegal, not_created, not_yet};
use super::two_steps::{COST, Clause, Stepping, SteppingWeight, TwoSteps};
use super::{Building, dates};
use crate::aggs::java_double;
use crate::geo::{self, Distance, Measure, Nearest, asked_point, invalid, no_point, off_the_earth};
use crate::knn::refused;
use crate::request::Mode;
use crate::request::parse::{token, x_content};
use crate::scripts::{Computed, Reader};
use crate::turn::Pace;

/// Something documents have a distance to.
pub(crate) trait Origin: Debug + Clone + Send + Sync + 'static {
    type Distances: Distances;

    /// Whether a script makes the values.
    fn asks_script(&self) -> bool {
        false
    }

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

    /// The same for those who have no use for documents that are farther away
    /// than `most`. The distance of these may be any that is.
    fn of_near(&mut self, doc: DocId, _most: f64) -> Option<f64> {
        self.of(doc)
    }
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

    /// Documents that are farther away have no better score than `least`.
    fn farthest(&self, least: Score) -> f64 {
        if least < Score::MIN_POSITIVE {
            return f64::INFINITY;
        }
        // A little more than it is, as scores are rounded.
        self.pivot * f64::from(self.boost) / f64::from(least) * (1.0 + 1e-6) - self.pivot
    }

    /// Calls `each` for all documents until it returns `false`.
    fn each(
        &self,
        segment: &SegmentReader,
        mut each: impl FnMut(&mut O::Distances, DocId) -> bool,
    ) -> tantivy::Result<()> {
        let Some(mut distances) = self.origin.distances(segment)? else { return Ok(()) };
        let mut pace = Pace::new();
        for start in (0..segment.max_doc()).step_by(1024) {
            pace.step(&self.mishap);
            if self.mishap.is_set() {
                break;
            }
            for doc in start..(start + 1024).min(segment.max_doc()) {
                if !each(&mut distances, doc) {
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
    of::<Moment>(query, boost).or_else(|| of::<Place>(query, boost))
}

/// Whether a script makes the values that the distances are to.
pub(super) fn asks_script(query: &dyn Query) -> bool {
    query.downcast_ref::<DistanceQuery<Moment>>().is_some_and(|query| query.origin.asks_script())
}

/// The query in words, if it is about a distance.
pub(crate) fn text(query: &dyn Query) -> Option<String> {
    let moment = query.downcast_ref::<DistanceQuery<Moment>>().map(DistanceQuery::text);
    moment.or_else(|| query.downcast_ref::<DistanceQuery<Place>>().map(DistanceQuery::text))
}

impl<O: Origin> Query for DistanceQuery<O> {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(match self.origin.asks_script() {
            true => Box::new(SteppingWeight(self.clone())),
            false => Box::new(self.clone()),
        })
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
        self.each(segment, |distances, doc| {
            if let Some(distance) = distances.of(doc) {
                callback(doc, self.score(distance, 1.0));
            }
            true
        })
    }

    fn for_each_pruning(
        &self,
        mut least: Score,
        segment: &SegmentReader,
        callback: &mut dyn FnMut(DocId, Score) -> Score,
    ) -> tantivy::Result<()> {
        let mut most = self.farthest(least);
        self.each(segment, |distances, doc| {
            let score = distances.of_near(doc, most).map(|distance| self.score(distance, 1.0));
            if let Some(score) = score.filter(|score| *score > least) {
                least = callback(doc, score);
                most = self.farthest(least);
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

/// The same where a script makes the values.
pub(crate) struct DistanceSteps<O: Origin> {
    query: DistanceQuery<O>,
    boost: Score,
    distances: Option<O::Distances>,
    distance: f64,
    at: DocId,
    end: DocId,
}

impl<O: Origin> Stepping for DistanceQuery<O> {
    type Steps<C: Clause> = DistanceSteps<O>;

    fn asks_script(&self) -> bool {
        true
    }

    fn on<C: Clause>(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<DistanceSteps<O>> {
        let (query, distances) = (self.clone(), self.origin.distances(segment)?);
        Ok(DistanceSteps { query, boost, distances, distance: 0.0, at: 0, end: segment.max_doc() })
    }

    fn explain<C: Clause>(
        &self,
        segment: &SegmentReader,
        doc: DocId,
        _: DistanceSteps<O>,
    ) -> tantivy::Result<Explanation> {
        Weight::explain(self, segment, doc)
    }
}

impl<O: Origin> TwoSteps for DistanceSteps<O> {
    fn propose(&mut self, target: DocId) -> DocId {
        self.at = if target < self.end && !self.query.mishap.is_set() { target } else { TERMINATED };
        self.at
    }

    fn confirm(&mut self) -> bool {
        let distance = self.distances.as_mut().and_then(|distances| distances.of(self.at));
        self.distance = distance.unwrap_or_default();
        distance.is_some()
    }

    fn score(&mut self) -> Score {
        self.query.score(self.distance, self.boost)
    }

    fn size_hint(&self) -> u32 {
        self.end
    }

    fn cost(&self) -> u64 {
        u64::from(self.end) * COST
    }
}

/// A moment, in the unit that the values of its field are held in.
#[derive(Debug, Clone)]
pub(crate) struct Moment {
    field: String,
    /// The runtime field that has the dates, instead of a column.
    computed: Option<Computed>,
    at: i64,
    /// How far apart two numbers of the column are that differ by one unit.
    unit: i64,
}

pub(crate) struct Times {
    dates: Dates,
    at: i64,
    unit: i64,
}

enum Dates {
    Column(Column<DateTime>),
    Made(Box<Reader>),
}

impl Distances for Times {
    fn of(&mut self, doc: DocId) -> Option<f64> {
        let (at, unit) = (self.at, self.unit);
        let nearest = match &mut self.dates {
            Dates::Column(column) => {
                let away = |time: DateTime| time.into_timestamp_nanos().div_euclid(unit).abs_diff(at);
                column.values_for_doc(doc).map(away).min()
            }
            Dates::Made(reader) => {
                let away = |value| match value {
                    Scalar::Date(nanos) => i64::try_from(nanos.div_euclid(unit.into())).ok(),
                    _ => None,
                };
                let counts = reader.values(doc)?.into_iter().filter_map(away);
                counts.map(|count| count.abs_diff(at)).min()
            }
        };
        // To add up floating point numbers is all that is done with them.
        nearest.map(|distance| distance as f64)
    }
}

impl Origin for Moment {
    type Distances = Times;

    const NAME: &'static str = "LongDistanceFeatureQuery";

    fn asks_script(&self) -> bool {
        self.computed.is_some()
    }

    fn distances(&self, segment: &SegmentReader) -> tantivy::Result<Option<Times>> {
        let dates = match &self.computed {
            Some(field) => Some(Dates::Made(Box::new(field.on(segment)))),
            None => segment.fast_fields().column_opt(&self.field)?.map(Dates::Column),
        };
        Ok(dates.map(|dates| Times { dates, at: self.at, unit: self.unit }))
    }

    fn text(&self) -> String {
        format!("origin={}", self.at)
    }

    fn pivot_text(pivot: f64) -> String {
        format!("{pivot:.0}")
    }
}

/// A place on the earth, from which points are metres away.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    field: String,
    at: Measure,
}

pub(crate) struct Metres {
    all: geo::Distances,
    nearest: Nearest,
}

impl Distances for Metres {
    fn of(&mut self, doc: DocId) -> Option<f64> {
        self.all.of(doc)
    }

    fn of_near(&mut self, doc: DocId, most: f64) -> Option<f64> {
        self.nearest.of(&self.all, doc, most.is_finite().then_some(most))
    }
}

impl Origin for Place {
    type Distances = Metres;

    const NAME: &'static str = "LatLonPointDistanceFeatureQuery";

    fn distances(&self, segment: &SegmentReader) -> tantivy::Result<Option<Metres>> {
        let all = geo::Distances::open(segment, &self.field, &self.at, Mode::Min)?;
        Ok(all.map(|all| Metres { all, nearest: Nearest::default() }))
    }

    fn text(&self) -> String {
        let of = |point: &Point| {
            format!("originLat={},originLon={}", java_double(point.lat), java_double(point.lon))
        };
        self.at.distance.origins.iter().map(of).collect()
    }

    fn pivot_text(pivot: f64) -> String {
        java_double(pivot)
    }
}

/// The place that `origin` stands for, and the metres in `pivot`.
fn place(origin: &Value, pivot: &str) -> Result<(Point, f64)> {
    let point = match origin {
        Value::Number(_) => {
            let why =
                "Illegal type for [origin]! Must be of type [geo_point] or [string] for geo_point fields!";
            return Err(refused(why));
        }
        // Texts are only looked at once it is known what the field is.
        Value::String(_) => asked_point(origin).map_err(not_created)?,
        _ => {
            let has_others = origin.as_array().is_some_and(|items| !items.iter().all(Value::is_number));
            let point = if has_others { Err(no_point(NOT_NUMBERS.into())) } else { asked_point(origin) };
            point.map_err(|why| {
                let what = "[distance_feature] failed to parse field [origin]";
                Problem::bad("x_content_parse_exception", what).because(why)
            })?
        }
    };
    if let Some(wrong) = off_the_earth(point) {
        return Err(refused(invalid(wrong)));
    }
    let metres = metres_of(pivot, 1.0).map_err(|text| {
        let why = format!("For input string: \"{text}\"");
        not_created(Problem::bad("number_format_exception", why))
    })?;
    if !(metres > 0.0 && metres.is_finite()) {
        return Err(refused(format!("pivotDistance must be > 0, got {}", java_double(metres))));
    }
    Ok((point, metres))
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
                Kind::GeoPoint => 0,
                other => return Err(unfit(other.name())),
            };
            let computed = self.computed(&name);
            if computed.is_none() && !field.fast {
                return Err(not_yet(format!("[{CLAUSE}] on the field [{name}], which has no [doc_values],")));
            }
            let mishap = self.occasion.mishap.clone();
            if field.reading().kind == Kind::GeoPoint {
                let (point, pivot) = place(origin, &pivot)?;
                let at = Measure { distance: Distance::from(point), computed, mishap: mishap.clone() };
                let origin = Place { field: field.stored_as.clone(), at };
                return Ok(Box::new(DistanceQuery { origin, pivot, boost: 1.0, mishap }));
            }
            let pivot = ruskdb_dates::duration(&pivot, PIVOT).map_err(|why| refused(why.to_string()))?;
            let pivot = pivot / unit;
            if pivot <= 0 {
                return Err(refused(format!("pivotDistance must be > 0, got {pivot}")));
            }
            let at = self.origin_of(field, origin)?.div_euclid(unit);
            let at = at.clamp(i64::MIN.into(), i64::MAX.into()) as i64;
            // A column of an older index counts nanoseconds in any case, as do
            // dates that are made.
            let counted = if computed.is_some() { 1 } else { field.reading().date_of_count(1) };
            let unit = (unit / counted).max(1) as i64;
            Ok(Box::new(DistanceQuery {
                origin: Moment { field: field.stored_as.clone(), computed, at, unit },
                pivot: pivot as f64,
                boost: 1.0,
                mishap,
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
