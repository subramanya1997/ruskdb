//! Scoring documents by how near one of their values is to an origin: the
//! newest first, but not only them.
//!
//! The best of many documents are found by looking at few. A score that as
//! many reach as are wanted is found out first, from the documents in the
//! cells around the origin or from a sample. Then only those can be among the
//! best that are not farther away than such a score allows, and where these
//! are the index knows, or a look at the bare numbers tells.

use std::fmt::Debug;
use std::ops::RangeInclusive;

use ruskdb_common::{Error, Kind, Problem, Result};
use ruskdb_geo::{Area, NOT_NUMBERS, Point, Toll, metres_of};
use ruskdb_split::{MappedField, Scalar};
use serde_json::Value;
use tantivy::columnar::Column;
use tantivy::query::{
    EmptyQuery, EmptyScorer, EnableScoring, ExistsQuery, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::Field;
use tantivy::{DateTime, DocId, DocSet, Score, SegmentReader, TERMINATED};

use super::constant::no_match;
use super::mishap::Mishap;
use super::options::{Options, illegal, not_created, not_yet};
use super::two_steps::{COST, Clause, Stepping, SteppingWeight, TwoSteps};
use super::{Building, dates};
use crate::aggs::java_double;
use crate::geo::{
    self, Distance, Effort, Measure, Nearest, WithinQuery, asked_point, invalid, no_point, nth, off_the_earth,
};
use crate::knn::refused;
use crate::request::Mode;
use crate::request::parse::{token, x_content};
use crate::scripts::{Computed, Reader};
use crate::turn::Pace;

/// Something documents have a distance to.
pub(crate) trait Origin: Debug + Clone + Send + Sync + 'static {
    type Distances: Distances;

    /// The column that has the values. Those of scripts are made one by one.
    fn column(&self) -> Option<&str>;

    /// `None` if no document of the segment has a value.
    fn distances(&self, segment: &SegmentReader) -> tantivy::Result<Option<Self::Distances>>;

    /// A distance that at least `k` documents are not farther away than, if
    /// the index leads to these.
    fn nearby(&self, _: &SegmentReader, _: &Self::Distances, _k: usize) -> tantivy::Result<Option<f64>> {
        Ok(None)
    }

    /// Those documents in their order that are not farther away than `most`,
    /// and maybe others. `None` if that is no less work than to look at all.
    fn near(&self, segment: &SegmentReader, most: f64) -> tantivy::Result<Option<Box<dyn DocSet>>>;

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

    /// A score that at least `k` living documents reach. `None` if there are
    /// too few documents for that to be of use, or it is not known.
    fn reached(&self, segment: &SegmentReader, k: usize) -> tantivy::Result<Option<Score>> {
        let sample = SAMPLE.max(4 * k);
        if (segment.max_doc() as usize) < 8 * sample || self.origin.column().is_none() {
            return Ok(None);
        }
        let Some(mut distances) = self.origin.distances(segment)? else { return Ok(None) };
        let mut away = self.origin.nearby(segment, &distances, k)?;
        if away.is_none() && !self.mishap.is_set() {
            let alive = segment.alive_bitset();
            let docs = (0..segment.max_doc()).step_by(segment.max_doc() as usize / sample);
            let docs = docs.filter(|doc| alive.is_none_or(|alive| alive.is_alive(*doc)));
            away = nth(docs.filter_map(|doc| distances.of(doc)).collect(), k);
        }
        Ok(away.map(|away| self.score(away, 1.0)))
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

/// A score that at least `k` living documents of a segment reach, if the query
/// is about a distance and that is found out quickly.
pub(crate) fn reached(
    query: &dyn Query,
    segment: &SegmentReader,
    k: usize,
) -> tantivy::Result<Option<Score>> {
    if let Some(query) = query.downcast_ref::<DistanceQuery<Moment>>() {
        return query.reached(segment, k);
    }
    query.downcast_ref::<DistanceQuery<Place>>().map_or(Ok(None), |query| query.reached(segment, k))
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
    fn of<O: Origin>(query: &dyn Query) -> bool {
        query.downcast_ref::<DistanceQuery<O>>().is_some_and(|query| query.origin.column().is_none())
    }
    of::<Moment>(query) || of::<Place>(query)
}

/// The query in words, if it is about a distance.
pub(crate) fn text(query: &dyn Query) -> Option<String> {
    let moment = query.downcast_ref::<DistanceQuery<Moment>>().map(DistanceQuery::text);
    moment.or_else(|| query.downcast_ref::<DistanceQuery<Place>>().map(DistanceQuery::text))
}

impl<O: Origin> Query for DistanceQuery<O> {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        match self.origin.column() {
            // Any distance will do.
            Some(column) if !scoring.is_scoring_enabled() => {
                ExistsQuery::new(column.to_owned(), false).weight(scoring)
            }
            Some(_) => Ok(Box::new(self.clone())),
            None => Ok(Box::new(SteppingWeight(self.clone()))),
        }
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
        let near = if most.is_finite() { self.origin.near(segment, most)? } else { None };
        let mut look = |distances: &mut O::Distances, doc| {
            let score = distances.of_near(doc, most).map(|distance| self.score(distance, 1.0));
            if let Some(score) = score.filter(|score| *score > least) {
                least = callback(doc, score);
                most = self.farthest(least);
            }
            // Nothing is better than to be there.
            least < self.boost
        };
        let Some(mut near) = near else { return self.each(segment, look) };
        let Some(mut distances) = self.origin.distances(segment)? else { return Ok(()) };
        let mut doc = near.doc();
        while doc != TERMINATED && look(&mut distances, doc) {
            doc = near.advance();
        }
        Ok(())
    }
}

/// Documents that are looked at to learn how near the best are.
const SAMPLE: usize = 4096;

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
    mishap: Mishap,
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

    fn distances(&self, segment: &SegmentReader) -> tantivy::Result<Option<Times>> {
        let dates = match &self.computed {
            Some(field) => Some(Dates::Made(Box::new(field.on(segment)))),
            None => segment.fast_fields().column_opt(&self.field)?.map(Dates::Column),
        };
        Ok(dates.map(|dates| Times { dates, at: self.at, unit: self.unit }))
    }

    fn column(&self) -> Option<&str> {
        self.computed.is_none().then_some(&self.field)
    }

    fn near(&self, segment: &SegmentReader, most: f64) -> tantivy::Result<Option<Box<dyn DocSet>>> {
        if self.column().is_none() {
            return Ok(None);
        }
        let Some(column) = segment.fast_fields().column_opt::<DateTime>(&self.field)? else {
            return Ok(Some(Box::new(EmptyScorer)));
        };
        let most = most.ceil() as i64;
        let first = self.at.saturating_sub(most).saturating_mul(self.unit);
        let last = self.at.saturating_add(most).saturating_add(1).saturating_mul(self.unit);
        let [first, last] = [first, last].map(DateTime::from_timestamp_nanos);
        if first <= column.min_value() && column.max_value() <= last {
            return Ok(None);
        }
        Ok(Some(Box::new(Between::new(column, first..=last, segment.max_doc(), &self.mishap))))
    }

    fn text(&self) -> String {
        format!("origin={}", self.at)
    }

    fn pivot_text(pivot: f64) -> String {
        format!("{pivot:.0}")
    }
}

/// The documents that have one of their dates between two moments, in their
/// order. The numbers are looked at a stretch at a time.
struct Between {
    column: Column<DateTime>,
    range: RangeInclusive<DateTime>,
    docs: Vec<DocId>,
    at: usize,
    /// The first document after the stretch at hand.
    next: DocId,
    end: DocId,
    effort: Effort,
}

impl Between {
    const STRETCH: u32 = 1 << 14;

    fn new(column: Column<DateTime>, range: RangeInclusive<DateTime>, end: DocId, mishap: &Mishap) -> Self {
        let mut between =
            Self { column, range, docs: Vec::new(), at: 0, next: 0, end, effort: Effort::new(mishap) };
        between.fill();
        between
    }

    /// Goes on to the next stretch that has any.
    fn fill(&mut self) {
        self.docs.clear();
        self.at = 0;
        while self.docs.is_empty() && self.next < self.end && self.effort.pay(Self::STRETCH / 16).is_ok() {
            let stretch = self.next..(self.next + Self::STRETCH).min(self.end);
            self.next = stretch.end;
            self.column.get_docids_for_value_range(self.range.clone(), stretch, &mut self.docs);
            self.docs.dedup();
        }
    }
}

impl DocSet for Between {
    fn advance(&mut self) -> DocId {
        self.at += 1;
        if self.at >= self.docs.len() {
            self.fill();
        }
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.docs.get(self.at).copied().unwrap_or(TERMINATED)
    }

    fn size_hint(&self) -> u32 {
        self.end
    }
}

/// A place on the earth, from which points are metres away.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    field: String,
    /// Where the documents of each cell are looked up, if they are.
    cells: Option<Field>,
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

    fn column(&self) -> Option<&str> {
        self.at.computed.is_none().then_some(&self.field)
    }

    fn nearby(&self, segment: &SegmentReader, metres: &Metres, k: usize) -> tantivy::Result<Option<f64>> {
        let Some(cells) = self.cells else { return Ok(None) };
        geo::nearby(segment, cells, &metres.all, k, &self.at.mishap)
    }

    fn near(&self, segment: &SegmentReader, most: f64) -> tantivy::Result<Option<Box<dyn DocSet>>> {
        let [place] = self.at.distance.origins[..] else { return Ok(None) };
        if self.column().is_none() {
            return Ok(None);
        }
        let area = Area::around(place, most);
        let query = WithinQuery::new(&self.field, self.cells, area, String::new(), self.at.mishap.clone());
        Ok(Some(Box::new(query.scorer(segment, 1.0)?)))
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
        let unfit = |kind: &str| {
            refused(format!(
                "Illegal data type of [{kind}]![{CLAUSE}] query can only be run on a date, date_nanos or \
                 geo_point field type!"
            ))
        };
        let make = |field: &MappedField| -> Result<Box<dyn Query>> {
            // Nanoseconds in the unit that distances are counted in.
            let unit: i128 = match field.reading().kind {
                Kind::Date => 1_000_000,
                Kind::DateNanos => 1,
                Kind::GeoPoint => 0,
                other => return Err(unfit(other.name())),
            };
            if !field.indexed && !field.fast {
                return Err(refused(format!(
                    "Cannot search on field [{name}] since it is not indexed nor has doc values."
                )));
            }
            let computed = self.computed(&name);
            if computed.is_none() && !field.fast {
                return Err(not_yet(format!("[{CLAUSE}] on the field [{name}], which has no [doc_values],")));
            }
            let mishap = self.occasion.mishap.clone();
            if field.reading().kind == Kind::GeoPoint {
                let (point, pivot) = place(origin, &pivot)?;
                let at = Measure { distance: Distance::from(point), computed, mishap: mishap.clone() };
                let origin = Place { field: field.stored_as.clone(), cells: field.cells, at };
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
                origin: Moment { field: field.stored_as.clone(), computed, at, unit, mishap: mishap.clone() },
                pivot: pivot as f64,
                boost: 1.0,
                mishap,
            }))
        };
        let query = match (self.index.mapped(&name), self.index.fields().mapped(&name)) {
            // Documents here have no such field, but others do.
            (None, Some(field)) => make(field).map(|_| Box::new(EmptyQuery) as Box<dyn Query>),
            (field, _) => self.lenient_field(&name, || match field {
                Some(field) => make(field),
                None => Err(unfit(self.type_name(&name))),
            }),
        }?;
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

#[cfg(test)]
mod tests {
    use tantivy::schema::{DateOptions, FAST, INDEXED, NumericOptions, Schema};
    use tantivy::{Index, IndexWriter, Searcher, TantivyDocument, Term};

    use super::*;
    use crate::best::best_of;

    const DAY: i64 = 86_400_000_000_000;
    const DOCS: i64 = 40_000;

    /// The same numbers each time.
    fn dice() -> impl FnMut(f64, f64) -> f64 {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        move |low, high| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            low + (high - low) * (state >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// The best are those that come first when all are scored, also where
    /// many are equally good, some are deleted, and most lie together.
    #[test]
    fn looking_at_few_finds_the_same() {
        let mut between = dice();
        let mut schema = Schema::builder();
        let points = schema.add_i64_field("p", NumericOptions::default().set_fast());
        let cells = schema.add_u64_field("p..cells", INDEXED);
        let dates = schema.add_date_field("d", DateOptions::default().set_fast());
        let gone = schema.add_u64_field("gone", INDEXED | FAST);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000).unwrap();
        for n in 0..DOCS {
            let mut doc = TantivyDocument::new();
            // Two in twenty have none, and one has three.
            for _ in 0..[0, 0, 3].get(n as usize % 20).copied().unwrap_or(1) {
                let (lat, lon, size) = match between(0.0, 4.0) as usize {
                    0 => (0.0, 0.0, 0.0),
                    1 => (52.5, 13.4, 0.1),
                    2 => (-17.0, 179.95, 0.05),
                    _ => (0.0, 0.0, 90.0),
                };
                let mut near = |middle: f64| middle + between(-size, size);
                let held = Point::new(near(lat), near(lon)).held();
                doc.add_i64(points, held);
                doc.add_u64(cells, Point::cell(held));
                // They get later, if not each time.
                let day = n / 100 + between(-3.0, 3.0) as i64;
                doc.add_date(dates, DateTime::from_timestamp_nanos(day * DAY));
            }
            doc.add_u64(gone, u64::from(n % 7 == 0));
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
        writer.delete_term(Term::from_field_u64(gone, 1));
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);

        /// Tells how often the index led to the nearest.
        fn check<O: Origin>(query: &DistanceQuery<O>, searcher: &Searcher) -> usize {
            let segment = searcher.segment_reader(0);
            let mut all = Vec::new();
            query.for_each(segment, &mut |doc, score| all.push((score, doc))).unwrap();
            all.retain(|(_, doc)| !segment.is_deleted(*doc));
            let counting = query.weight(EnableScoring::disabled_from_searcher(searcher)).unwrap();
            assert_eq!(counting.count(segment).unwrap() as usize, all.len());
            all.sort_by(|one, two| two.0.total_cmp(&one.0).then(one.1.cmp(&two.1)));
            let mut led = 0;
            for k in [1, 10, 700] {
                let known = query.reached(segment, k).unwrap();
                assert!(known.is_some_and(|known| known <= all[k - 1].0), "{query:?} {k} {known:?}");
                let distances = query.origin.distances(segment).unwrap().unwrap();
                led += usize::from(query.origin.nearby(segment, &distances, k).unwrap().is_some());
                // No score can be known that leaves less to look at.
                for known in [known, Some(all[k - 1].0), None] {
                    let mut found = best_of(query, segment, k, 1.0, known, None).unwrap();
                    found.sort_by(|one, two| two.score.total_cmp(&one.score).then(one.doc.cmp(&two.doc)));
                    let found: Vec<_> = found.iter().map(|hit| (hit.score, hit.doc)).collect();
                    assert_eq!(found, all[..k], "{query:?} {k} {known:?}");
                }
            }
            led
        }
        let mut led = 0;
        let mishap = Mishap::default();
        for (lat, lon) in [(0.0, 0.0), (52.5, 13.4), (-17.0, -179.99), (90.0, 0.0), (-40.0, 100.0)] {
            for (pivot, cells) in [(1.0, Some(cells)), (5e6, Some(cells)), (1e3, None)] {
                let distance = Distance::from(Point::new(lat, lon));
                let at = Measure { distance, computed: None, mishap: mishap.clone() };
                let origin = Place { field: "p".into(), cells, at };
                led += check(&DistanceQuery { origin, pivot, boost: 2.5, mishap: mishap.clone() }, &searcher);
            }
        }
        for at in [0, 200, 398, 5000, -100_000] {
            for (pivot, unit) in [(1.0, DAY), (1e6, DAY / 1000)] {
                let at = at * (DAY / unit);
                let origin = Moment { field: "d".into(), computed: None, at, unit, mishap: mishap.clone() };
                check(&DistanceQuery { origin, pivot, boost: 1.0, mishap: mishap.clone() }, &searcher);
            }
        }
        assert!(led >= 12, "{led}");
    }
}
