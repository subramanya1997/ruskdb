//! Fields whose values a script makes out of the others when a document is
//! indexed, and how scripts see fields.

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use ruskdb_common::{Error, FieldType, Kind, Problem, Result};
use ruskdb_dates::DateFormat;
use ruskdb_geo::Point;
use ruskdb_script::{Column, FieldKind, Host, Limits, Refusal, Values};
use serde_json::{Value, json};
use tantivy::TantivyDocument;
use tantivy::schema::Value as _;

use crate::document::Words;
use crate::mapper::{DocMapper, ID_FIELD, MappedField};
use crate::numbers::{IGNORED_FIELD, ROUTING_FIELD};
use crate::values::{Reading, Scalar, base64_text, ip_text, parse_ip, to_half};

/// How long the scripts of a request may take in any case, and how much
/// longer for each of its documents, in microseconds. One that goes round in
/// circles until it is stopped takes far more than its share.
const MAX_TIME: u64 = 30_000_000;
const MORE_TIME: u64 = 100;

/// Fields that may lead to each other, each reading the next.
const MAX_CHAIN: usize = 10;

/// What is known of the documents of a batch so far.
#[derive(Debug, Default)]
pub struct Tally {
    /// Fields that one of them has more than one value for.
    pub multi_valued: BTreeSet<String>,
    /// Where the last one had something that its own new field cannot take, if
    /// it was refused for that. A field that another brings might.
    pub refused_at: Option<String>,
    clock: Arc<ScriptClock>,
}

/// What the scripts of the mapping have taken for a request.
#[derive(Debug, Default)]
pub struct ScriptClock {
    documents: AtomicU64,
    micros: AtomicU64,
}

impl Tally {
    /// For a part of what a request brings.
    pub fn part_of(clock: &Arc<ScriptClock>) -> Self {
        Self { clock: clock.clone(), ..Self::default() }
    }

    /// For one of its documents by itself.
    pub fn part(&self) -> Self {
        Self::part_of(&self.clock)
    }
}

impl ScriptClock {
    /// How long the scripts of another document may take.
    fn left(&self) -> Duration {
        let documents = self.documents.fetch_add(1, Relaxed) + 1;
        let most = MAX_TIME + documents * MORE_TIME;
        Duration::from_micros(most.saturating_sub(self.micros.load(Relaxed)))
    }

    fn spend(&self, time: Duration) {
        self.micros.fetch_add(time.as_micros() as u64, Relaxed);
    }
}

/// The fields of an index that scripts make.
pub(crate) struct Calculated {
    index: Arc<str>,
    /// By their numbers.
    fields: Vec<usize>,
}

impl Calculated {
    pub fn new(index: &str, fields: &[MappedField]) -> Option<Self> {
        let is_calculated = |number: &usize| fields[*number].script.is_some();
        let fields: Vec<usize> = (0..fields.len()).filter(is_calculated).collect();
        (!fields.is_empty()).then(|| Self { index: index.into(), fields })
    }

    /// The values that scripts make for the document `id`. `doc` has the
    /// others, a word that `words` counts only once, and `raw` is the JSON
    /// it was given as.
    pub fn values(
        &self,
        mapper: &DocMapper,
        id: &str,
        raw: &str,
        (doc, words): (&mut TantivyDocument, &mut Words),
        tally: &Tally,
    ) -> Result<Vec<(usize, Rc<Made>)>> {
        let page = Rc::new(Page {
            mapper: mapper.clone(),
            index: self.index.clone(),
            id: id.into(),
            raw: raw.into(),
            doc: RefCell::new(std::mem::take(doc)),
            words: RefCell::new(std::mem::take(words)),
            made: RefCell::default(),
            path: RefCell::default(),
            culprit: RefCell::default(),
        });
        let (started, left) = (Instant::now(), tally.clock.left());
        let values = self.fields.iter().map(|number| {
            if started.elapsed() > left {
                return Err(Error::invalid(format!(
                    "not indexed: the scripts of the mapping have taken more than {} seconds for this request; \
                     send fewer documents at once",
                    MAX_TIME / 1_000_000
                )));
            }
            match page.made(*number) {
                Ok(made) => Ok((*number, made)),
                Err(problem) => Err(Error::from(*problem)),
            }
        });
        let values = values.collect();
        tally.clock.spend(started.elapsed());
        (*doc, *words) = (page.doc.take(), page.words.take());
        values
    }
}

/// What a script has made of a document.
#[derive(Debug, Default)]
pub(crate) struct Made {
    /// In the order in which they came.
    pub values: Vec<Scalar>,
    /// Whether any were left out.
    pub is_ignored: bool,
}

type Outcome<T> = Result<T, Box<Problem>>;

/// A document that is being indexed, as its scripts see it.
struct Page {
    mapper: DocMapper,
    index: Arc<str>,
    id: String,
    raw: String,
    doc: RefCell<TantivyDocument>,
    words: RefCell<Words>,
    /// The fields that scripts have made, by their numbers.
    made: RefCell<HashMap<usize, Outcome<Rc<Made>>>>,
    /// Those being made, one because of the other.
    path: RefCell<Vec<usize>>,
    /// Why the last script failed that another one asked for.
    culprit: RefCell<Option<Box<Problem>>>,
}

impl Page {
    fn field(&self, number: usize) -> &MappedField {
        &self.mapper.fields[number]
    }

    /// The values of a field, which are made unless they are there.
    fn made(self: &Rc<Self>, number: usize) -> Outcome<Rc<Made>> {
        if let Some(known) = self.made.borrow().get(&number) {
            return known.clone();
        }
        self.path.borrow_mut().push(number);
        let made = self.make(number).map(Rc::new);
        self.path.borrow_mut().pop();
        self.made.borrow_mut().insert(number, made.clone());
        made
    }

    fn make(self: &Rc<Self>, number: usize) -> Outcome<Made> {
        let field = self.field(number);
        let Some(calculation) = &field.script else { return Ok(Made::default()) };
        let limits = Limits::default();
        // What waits for this one holds on to what it has.
        let limits = Limits { memory: limits.memory >> (self.path.borrow().len() - 1), ..limits };
        let mut env = calculation.script.env(&calculation.asked.params).with_limits(limits);
        env.name_field(&field.name);
        env.bind(Rc::new(Reader(self.clone())));
        env.set_doc(0);
        let mut emitted = Values::default();
        let refusal = match env.run_field(&mut emitted) {
            Ok(()) => match field.keep(field.reading.emitted(&emitted)) {
                Ok(made) => return Ok(made),
                Err(why) => Refusal::Because(why),
            },
            Err(error) => Refusal::from(error),
        };
        let culprit = self.culprit.take();
        if calculation.continues {
            return Ok(Made { is_ignored: true, ..Made::default() });
        }
        let mut cause = Problem::from(refusal);
        if culprit.is_some() {
            (cause.cause, cause.thrown) = (culprit, None);
        }
        let reason = format!("Error executing script on field [{}]", field.name);
        Err(Box::new(Problem::bad("document_parsing_exception", reason).because(cause)))
    }

    /// The same for another script.
    fn made_for_other(self: &Rc<Self>, number: usize) -> Result<Rc<Made>, Refusal> {
        let path = self.path.borrow().clone();
        let is_loop = path.contains(&number);
        if is_loop || path.len() >= MAX_CHAIN {
            let names: Vec<&str> =
                path.iter().chain([&number]).map(|number| self.field(*number).name.as_str()).collect();
            let what = if is_loop { "Loop" } else { "Too many fields" };
            let why = format!("{what} in field resolution detected: {}", names.join("->"));
            return Err(Refusal::Because(why));
        }
        self.made(number).map_err(|problem| {
            let why = problem.reason.clone();
            self.culprit.replace(Some(problem));
            Refusal::Because(why)
        })
    }

    /// The values that the document has been given for a field.
    fn given(&self, field: &MappedField) -> Vec<Scalar> {
        let doc = self.doc.borrow();
        let value = |value: tantivy::schema::document::CompactDocValue<'_>| {
            Some(match field.field_type {
                FieldType::Text | FieldType::Keyword => Scalar::Text(value.as_str()?.into()),
                FieldType::Long => Scalar::Long(value.as_i64()?),
                FieldType::UnsignedLong => Scalar::UnsignedLong(value.as_u64()?),
                FieldType::Double => Scalar::Double(value.as_f64()?),
                FieldType::Boolean => Scalar::Boolean(value.as_bool()?),
                FieldType::Date => {
                    let count = value.as_datetime()?.into_timestamp_nanos();
                    Scalar::Date(field.reading.date_of_count(count))
                }
                FieldType::Ip => Scalar::Ip(value.as_ip_addr()?),
                FieldType::Binary => Scalar::Binary(value.as_bytes()?.to_vec()),
                FieldType::Point => Scalar::Point(Point::of_held(value.as_i64()?)),
                FieldType::Range | FieldType::Place | FieldType::Shape => return None,
            })
        };
        doc.get_all(field.field).filter_map(value).collect()
    }

    /// The same, with a word as often as it was given.
    fn given_each_time(&self, field: &MappedField) -> Vec<Scalar> {
        let words = self.words.borrow();
        let times = |value: &Scalar| match value {
            Scalar::Text(word) => words.get(&(field.field, word.as_str().into())).map_or(1, |n| *n as usize),
            _ => 1,
        };
        let each = |value: Scalar| std::iter::repeat_n(value.clone(), times(&value));
        self.given(field).into_iter().flat_map(each).collect()
    }
}

/// Reads the values of a document for one of its scripts.
struct Reader(Rc<Page>);

/// Stands for the name of the index, which is no field.
const INDEX: usize = usize::MAX;

/// Stands for the fields of nested objects, which a document has no values
/// of itself.
const ELSEWHERE: usize = usize::MAX - 1;

impl Host for Reader {
    fn column(&self, name: &str) -> Result<Option<Column>, String> {
        let page = &*self.0;
        if name == "_index" {
            return Ok(Some(Column { id: INDEX, kind: FieldKind::Keyword }));
        }
        // Runtime fields are for searches only.
        let Some(id) = page.mapper.number(name) else {
            let elsewhere = page.mapper.levels().iter().find_map(|level| level.mapper.mapped(name));
            return match elsewhere {
                Some(field) => Ok(Some(Column { id: ELSEWHERE, kind: field.seen_by_scripts(&page.index)? })),
                None => metadata(name).map(|_| None),
            };
        };
        Ok(Some(Column { id, kind: page.field(id).seen_by_scripts(&page.index)? }))
    }

    fn given(&self, name: &str) -> Result<Option<Column>, String> {
        let page = &*self.0;
        let given = page.mapper.number(name).and_then(|id| Some((id, page.field(id).given_to_scripts()?)));
        given.map_or_else(|| self.column(name), |(id, kind)| Ok(Some(Column { id, kind })))
    }

    fn read(&self, column: usize, _doc: u32, out: &mut Values) -> Result<(), Refusal> {
        let page = &self.0;
        if column == ELSEWHERE {
            return Ok(());
        }
        if column == INDEX {
            out.push_str(&page.index);
            return Ok(());
        }
        let field = page.field(column);
        // The columns of words and addresses will keep a value once, but have
        // not been written yet. Everything else that does so has done it.
        let is_kept_twice = field.fast && matches!(field.kind, Kind::Keyword | Kind::Ip);
        let mut values = match field.script {
            Some(_) => page.made_for_other(column)?.values.clone(),
            None if is_kept_twice => page.given_each_time(field),
            None => page.given(field),
        };
        values.sort_unstable_by(Scalar::order);
        let is_word = matches!(field.field_type, FieldType::Text | FieldType::Keyword);
        if !is_kept_twice && (is_word || matches!(field.field_type, FieldType::Ip | FieldType::Binary)) {
            values.dedup();
        }
        let kind = field.kind_for_scripts();
        values.iter().for_each(|value| value.give(kind, out));
        Ok(())
    }

    fn source(&self, _doc: u32) -> Result<Option<Cow<'_, str>>, String> {
        Ok(Some(Cow::Borrowed(&self.0.raw)))
    }

    fn stored(&self, name: &str, _doc: u32) -> Option<Vec<Value>> {
        let page = &self.0;
        if name == ID_FIELD {
            return Some(vec![page.id.as_str().into()]);
        }
        let field = page.field(page.mapper.number(name)?);
        if !field.stored {
            return None;
        }
        let owner = page.field(page.mapper.number(&field.stored_as)?);
        let dates = DateFormat::parse_pattern("strict_date_optional_time").ok()?;
        Some(page.given(owner).iter().map(|value| value.show(&dates)).collect())
    }

    fn parse_date(&self, text: &str) -> Result<i64, String> {
        let page = &self.0;
        let running = page.path.borrow().last().copied();
        match running {
            Some(number) => page.field(number).reading.millis(text),
            None => Err(format!("failed to parse date field [{text}]")),
        }
    }
}

/// What scripts take metadata for, or why they cannot read it. None if there
/// is none of that name.
pub fn metadata(name: &str) -> Result<Option<FieldKind>, String> {
    match name {
        "_index" | IGNORED_FIELD => Ok(Some(FieldKind::Keyword)),
        ID_FIELD => {
            Err("Fielddata access on the _id field is disallowed, you can re-enable it by updating the \
                         dynamic cluster setting: indices.id_field_data.enabled"
                .into())
        }
        ROUTING_FIELD | "_source" | "_field_names" => {
            Err(format!("Fielddata is not supported on field [{name}] of type [{name}]"))
        }
        _ => Ok(None),
    }
}

impl MappedField {
    /// What scripts take the field for, or why its values cannot be read
    /// document by document.
    pub fn seen_by_scripts(&self, index: &str) -> Result<FieldKind, String> {
        let (name, kind) = (&self.name, self.kind.name());
        let unread = match self.field_type {
            FieldType::Range => Some("range"),
            FieldType::Place | FieldType::Shape => Some(kind),
            _ => None,
        };
        if let Some(what) = unread.filter(|_| self.fast) {
            return Err(format!("the {what} field [{name}] cannot be read document by document yet"));
        }
        if self.has_column() {
            return Ok(self.kind_for_scripts());
        }
        if let Some(why) = self.without_fielddata() {
            return Err(why);
        }
        if self.kind == Kind::MatchOnlyText {
            return Err("match_only_text fields do not support sorting and aggregations".into());
        }
        if self.field_type == FieldType::Text {
            return Err(format!(
                "Fielddata is disabled on [{name}] in [{index}]. Text fields are not optimised for operations that \
                 require per-document field data like aggregations and sorting, so these operations are disabled \
                 by default. Please use a keyword field instead. Alternatively, set fielddata=true on [{name}] in \
                 order to load field data by uninverting the inverted index. Note that this can use significant \
                 memory."
            ));
        }
        Err(format!(
            "Can't load fielddata on [{name}] because fielddata is unsupported on fields of type [{kind}]. Use doc \
             values instead."
        ))
    }

    /// What `field('name')` takes the field for if it has the values from
    /// the source. It does where there is no column of them, and for texts,
    /// whose column would have the words one by one.
    pub fn given_to_scripts(&self) -> Option<FieldKind> {
        let is_given = match self.kind {
            Kind::Text | Kind::MatchOnlyText => true,
            Kind::Keyword | Kind::Boolean | Kind::Date | Kind::DateNanos | Kind::GeoPoint => !self.fast,
            _ => !self.fast && self.is_number(),
        };
        (is_given && self.runtime.is_none()).then(|| self.kind_for_scripts())
    }

    fn is_number(&self) -> bool {
        matches!(self.field_type, FieldType::Long | FieldType::UnsignedLong | FieldType::Double)
    }

    fn kind_for_scripts(&self) -> FieldKind {
        match (self.kind, self.field_type) {
            (Kind::Integer | Kind::TokenCount, _) => FieldKind::Integer,
            (Kind::Short, _) => FieldKind::Short,
            (Kind::Byte, _) => FieldKind::Byte,
            (Kind::Float, _) => FieldKind::Float,
            (Kind::HalfFloat, _) => FieldKind::HalfFloat,
            (Kind::ScaledFloat, _) => FieldKind::ScaledFloat,
            (Kind::DateNanos, _) => FieldKind::DateNanos,
            (_, FieldType::Long) => FieldKind::Long,
            (_, FieldType::UnsignedLong) => FieldKind::UnsignedLong,
            (_, FieldType::Double) => FieldKind::Double,
            (_, FieldType::Boolean) => FieldKind::Boolean,
            (_, FieldType::Date) => FieldKind::Date,
            (_, FieldType::Ip) => FieldKind::Ip,
            (_, FieldType::Binary) => FieldKind::Binary,
            (_, FieldType::Point) => FieldKind::GeoPoint,
            // Of the last ones scripts read nothing.
            (
                _,
                FieldType::Text | FieldType::Keyword | FieldType::Range | FieldType::Place | FieldType::Shape,
            ) => FieldKind::Keyword,
        }
    }

    /// What is indexed of the values that a script has made, or why there
    /// can be nothing.
    fn keep(&self, values: Vec<Scalar>) -> Result<Made, String> {
        let mut made = Made::default();
        for value in values {
            made.values.push(match value {
                Scalar::Text(text) if self.is_too_long(&text) => {
                    made.is_ignored = true;
                    continue;
                }
                Scalar::Text(text) => Scalar::Text(match &self.normalizer {
                    Some(normalizer) => normalizer.normalize(&text),
                    None => text,
                }),
                Scalar::Point(point) => Scalar::Point(point.rounded()?),
                value => value,
            });
        }
        Ok(made)
    }
}

impl Reading {
    /// The values that the script of a field has given out.
    pub fn emitted(&self, emitted: &Values) -> Vec<Scalar> {
        let unit = if self.kind == Kind::DateNanos { 1 } else { 1_000_000 };
        let date = |time: &i64| Scalar::Date(i128::from(*time) * unit);
        match self.field_type {
            FieldType::Boolean => emitted.longs().iter().map(|flag| Scalar::Boolean(*flag != 0)).collect(),
            FieldType::Double => emitted.doubles().iter().copied().map(Scalar::Double).collect(),
            FieldType::Long => emitted.longs().iter().copied().map(Scalar::Long).collect(),
            FieldType::Date => emitted.longs().iter().map(date).collect(),
            FieldType::Ip => emitted.strings().filter_map(|ip| parse_ip(&ip)).map(Scalar::Ip).collect(),
            FieldType::Point => {
                let point = |(lat, lon): &(f64, f64)| Scalar::Point(Point::new(*lat, *lon));
                emitted.points().iter().map(point).collect()
            }
            _ => emitted.strings().map(|text| Scalar::Text(text.into_owned())).collect(),
        }
    }

    /// The moment a text stands for, in milliseconds since 1970.
    pub fn millis(&self, text: &str) -> Result<i64, String> {
        let nanos = self.format.parse(text, None).map_err(|why| why.to_string())?;
        i64::try_from(nanos.div_euclid(1_000_000)).map_err(|_| format!("date [{text}] is out of range"))
    }
}

impl Scalar {
    /// How values of one type are ordered.
    pub fn order(&self, other: &Self) -> Ordering {
        use Scalar::*;
        match (self, other) {
            (Text(a), Text(b)) => a.cmp(b),
            (Long(a), Long(b)) => a.cmp(b),
            (Date(a), Date(b)) => a.cmp(b),
            (UnsignedLong(a), UnsignedLong(b)) => a.cmp(b),
            (Double(a), Double(b)) => a.total_cmp(b),
            (Boolean(a), Boolean(b)) => a.cmp(b),
            (Ip(a), Ip(b)) => a.cmp(b),
            (Binary(a), Binary(b)) => a.cmp(b),
            // As columns have them.
            (Point(a), Point(b)) => a.held().cmp(&b.held()),
            _ => Ordering::Equal,
        }
    }

    /// Hands the value of a field of this kind to a script.
    pub fn give(&self, kind: FieldKind, out: &mut Values) {
        match self {
            Scalar::Text(text) => out.push_str(text),
            Scalar::Long(n) => out.push_long(*n),
            Scalar::UnsignedLong(n) => out.push_long(*n as i64),
            Scalar::Double(n) => out.push_double(as_precise(*n, kind)),
            Scalar::Boolean(flag) => out.push_bool(*flag),
            Scalar::Date(nanos) => {
                let unit = if kind == FieldKind::DateNanos { 1 } else { 1_000_000 };
                out.push_long(nanos.div_euclid(unit) as i64);
            }
            Scalar::Point(point) => out.push_point(point.lat, point.lon),
            Scalar::Ip(ip) => out.push_str(&ip_text(*ip)),
            Scalar::Binary(bytes) => out.push_bytes(bytes),
            Scalar::Range(_) | Scalar::Place(_) | Scalar::Shape(_) => {}
        }
    }

    /// The value as JSON, with dates in this format.
    pub(crate) fn show(&self, dates: &DateFormat) -> Value {
        match self {
            Scalar::Text(text) => text.as_str().into(),
            Scalar::Long(n) => (*n).into(),
            Scalar::UnsignedLong(n) => (*n).into(),
            Scalar::Double(n) => (*n).into(),
            Scalar::Boolean(flag) => (*flag).into(),
            Scalar::Date(nanos) => dates.format(*nanos, None).map_or(Value::Null, Value::from),
            Scalar::Ip(ip) => ip_text(*ip).into(),
            Scalar::Binary(bytes) => base64_text(bytes).into(),
            Scalar::Point(point) => json!({ "lat": point.lat, "lon": point.lon }),
            Scalar::Place(place) => json!({ "x": place.x, "y": place.y }),
            Scalar::Shape(shape) => shape.to_json(),
            Scalar::Range(_) => Value::Null,
        }
    }
}

/// A number as precise as the field is, whatever holds it.
pub fn as_precise(number: f64, kind: FieldKind) -> f64 {
    match kind {
        FieldKind::Float => f64::from(number as f32),
        FieldKind::HalfFloat => to_half(number as f32),
        _ => number,
    }
}
