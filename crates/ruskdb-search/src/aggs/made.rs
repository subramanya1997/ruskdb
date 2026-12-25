//! Columns of runtime fields and of what scripts say, made for the documents
//! of a segment that aggregations look at. What reads columns does not know
//! the difference.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::{Problem, Result};
use ruskdb_script::Refusal;
use ruskdb_split::{Scalar, read_error};
use tantivy::columnar::{ColumnType, ColumnarReader, ColumnarWriter};
use tantivy::{DateTime, DocId};

use super::block::Lease;
use super::column::Column;
use super::tree::Segment;
use super::value::Held;
use super::valued::{self, Valued};
use crate::nested::levels::Way;
use crate::query::mishap::Mishap;
use crate::scripts::{Computed, Reader};
use crate::texts::Texts;

/// The documents of a segment that one walk over it leads to.
#[derive(Default)]
pub(crate) struct Sight<'a> {
    /// In ascending order. Only known if it matters; it is always right to
    /// assume all of them.
    docs: Option<&'a [DocId]>,
    /// The scores of these documents, if they have any.
    scores: Option<&'a [f32]>,
    /// Whether values are wanted of the other documents as well.
    of_all: bool,
    /// The columns of runtime fields.
    made: RefCell<HashMap<String, Column>>,
}

/// Nested objects that a walk leads to.
#[derive(Default)]
pub(crate) struct Seen {
    docs: Vec<DocId>,
    scores: Option<Vec<f32>>,
}

impl Seen {
    pub fn sight(&self) -> Sight<'_> {
        Sight::of(&self.docs, self.scores.as_deref())
    }
}

/// What makes values that are not in the index.
#[derive(Debug, Clone)]
pub(crate) enum Maker {
    Field(Computed),
    Script(Arc<Valued>),
}

/// The same on the documents of a segment.
enum Making<'a> {
    Field(&'a Computed, Box<Reader>),
    Script(Box<valued::Reader>),
}

/// What goes with a column that was made.
pub(crate) struct Origin {
    /// The documents whose values could not be found out, in ascending
    /// order. This is no problem before somebody asks for them.
    failing: Vec<DocId>,
    /// What went wrong with the first of them.
    why: Option<Problem>,
    mishap: Mishap,
    _lease: Lease,
}

/// The only column there is.
const NAME: &str = "made";

/// After how many documents to see how much memory is in use.
const STRETCH: usize = 1024;

impl<'a> Sight<'a> {
    pub fn of(docs: &'a [DocId], scores: Option<&'a [f32]>) -> Self {
        Self { docs: Some(docs), scores, ..Self::default() }
    }

    /// The same documents, for who looks at the values of all there are.
    pub fn of_all(&self) -> Self {
        Self { docs: self.docs, scores: self.scores, of_all: true, ..Self::default() }
    }

    /// The nested objects in these documents, if they are known, with the
    /// scores of the documents.
    pub fn inside(&self, way: &Way, lease: &mut Lease) -> Result<Option<Seen>> {
        let Some(docs) = self.docs else { return Ok(None) };
        let count: usize = docs.iter().map(|doc| way.objects(*doc).len()).sum();
        lease.hold(count * (size_of::<DocId>() + size_of::<f32>()))?;
        let scores = self.scores.map(|scores| {
            let each = docs.iter().zip(scores);
            each.flat_map(|(doc, score)| way.objects(*doc).map(|_| *score)).collect()
        });
        Ok(Some(Seen { docs: docs.iter().flat_map(|doc| way.objects(*doc)).collect(), scores }))
    }

    /// The values that `maker` finds, which are `held` like this.
    pub fn column(&self, maker: &Maker, held: Held, segment: &Segment<'_>) -> Result<Column> {
        let field = match maker {
            Maker::Field(field) => field,
            Maker::Script(script) => {
                return self.made(Making::Script(Box::new(script.on(segment)?)), held, segment);
            }
        };
        if let Some(column) = self.made.borrow().get(field.name()) {
            return Ok(column.clone());
        }
        let column = self.made(Making::Field(field, Box::new(field.on(segment.reader))), held, segment)?;
        self.made.borrow_mut().insert(field.name().to_string(), column.clone());
        Ok(column)
    }

    fn made(&self, making: Making<'_>, held: Held, segment: &Segment<'_>) -> Result<Column> {
        // Without a query all are equally good.
        let score = |at: usize| self.scores.map_or(1.0, |scores| scores[at]);
        match self.docs {
            Some(docs) if self.of_all => {
                let of = |doc: DocId| docs.binary_search(&doc).map_or(0.0, score);
                made(segment.reader.doc_ids_alive().map(|doc| (doc, of(doc))), making, held, segment)
            }
            Some(docs) => {
                made(docs.iter().enumerate().map(|(at, doc)| (*doc, score(at))), making, held, segment)
            }
            None => made(segment.reader.doc_ids_alive().map(|doc| (doc, 1.0)), making, held, segment),
        }
    }
}

impl Making<'_> {
    /// The values of a document. None once the work on the request is over.
    fn attempt(&mut self, doc: DocId, score: f32) -> Option<Result<Vec<Scalar>, Refusal>> {
        match self {
            Making::Field(_, reader) => reader.attempt(doc),
            Making::Script(reader) => reader.attempt(doc, score),
        }
    }

    /// A date as the number that a column has for it.
    fn date_count(&self, nanos: i128) -> i64 {
        match self {
            Making::Field(field, _) => field.field().reading().date_count(nanos),
            Making::Script(_) => valued::date_count(nanos),
        }
    }

    fn mishap(&self) -> &Mishap {
        match self {
            Making::Field(_, reader) => reader.mishap(),
            Making::Script(reader) => reader.mishap(),
        }
    }

    /// Gives back what this thread holds for it.
    fn rest(&self) {
        match self {
            Making::Field(_, reader) => reader.rest(),
            Making::Script(reader) => reader.rest(),
        }
    }
}

/// The words of a column in the making.
#[derive(Default)]
struct Words {
    /// Each with its number, which is how many there were before it.
    numbers: HashMap<Box<str>, u32>,
    of_docs: Vec<(DocId, u32)>,
    /// How many bytes the words have.
    size: usize,
}

impl Words {
    fn add(&mut self, doc: DocId, word: &str) {
        let number = match self.numbers.get(word) {
            Some(number) => *number,
            None => {
                let number = self.numbers.len() as u32;
                self.numbers.insert(word.into(), number);
                self.size += word.len();
                number
            }
        };
        self.of_docs.push((doc, number));
    }

    /// About how much memory it takes.
    fn weight(&self) -> usize {
        self.size + 32 * self.numbers.capacity() + size_of::<(DocId, u32)>() * self.of_docs.capacity()
    }

    /// Records where the words of documents are among all words, and returns
    /// these in ascending order.
    fn record(self, writer: &mut ColumnarWriter) -> Vec<Box<str>> {
        let mut words: Vec<(Box<str>, u32)> = self.numbers.into_iter().collect();
        words.sort_unstable();
        let mut places = vec![0u64; words.len()];
        words.iter().zip(0..).for_each(|((_, number), place)| places[*number as usize] = place);
        for (doc, number) in self.of_docs {
            writer.record_numerical(doc, NAME, places[number as usize]);
        }
        words.into_iter().map(|(word, _)| word).collect()
    }
}

/// The column of these documents, which come with their scores.
fn made(
    docs: impl Iterator<Item = (DocId, f32)>,
    mut making: Making<'_>,
    held: Held,
    segment: &Segment<'_>,
) -> Result<Column> {
    let (reader, budget) = (segment.reader, segment.budget);
    let mut lease = Lease::new(budget);
    let (mut writer, mut words) = (ColumnarWriter::default(), Words::default());
    // Of words it holds the places.
    let kind = if held == Held::Word { ColumnType::U64 } else { column_type(held) };
    writer.record_column_type(NAME, kind, false);
    let (mut failing, mut why, mut count) = (Vec::new(), None, 0);
    for (at, (doc, score)) in docs.enumerate() {
        // The time is up, or something else has failed.
        let Some(values) = making.attempt(doc, score) else {
            segment.miss(doc);
            break;
        };
        match values {
            Ok(values) => {
                count += values.len();
                values.iter().for_each(|value| match value {
                    Scalar::Text(text) => words.add(doc, text),
                    value => record(&mut writer, doc, value, &making),
                });
            }
            Err(refusal) => {
                why.get_or_insert_with(|| refusal.into());
                failing.push(doc);
            }
        }
        if at % STRETCH == 0 {
            lease.hold(writer.mem_usage() + words.weight() + size_of_val(&failing[..]))?;
        }
    }
    making.rest();
    let size = words.size + size_of::<Box<str>>() * words.numbers.len();
    let words = words.record(&mut writer);
    let mut bytes = Vec::new();
    if count > 0 {
        writer.serialize(reader.max_doc(), None, &mut bytes).map_err(ruskdb_common::Error::internal)?;
    }
    drop((writer, lease));
    let mut lease = Lease::new(budget);
    lease.hold(bytes.len() + size + size_of_val(&failing[..]))?;
    let origin = Origin { failing, why, mishap: making.mishap().clone(), _lease: lease };
    let mut column = Column::empty(reader.max_doc(), held);
    if count > 0 {
        let columns = ColumnarReader::open(bytes).map_err(read_error)?;
        let handle = columns.read_columns(NAME).map_err(read_error)?.into_iter().next();
        let numbers = handle.map(|handle| handle.open_u64_lenient().map_err(read_error)).transpose()?;
        if let Some(numbers) = numbers.flatten() {
            column = match held {
                Held::Word => Column::of_words(Texts::made(numbers, words)),
                held => Column::of_numbers(numbers, held, NAME)?,
            };
        }
    }
    Ok(column.made_by(origin))
}

pub(super) fn column_type(held: Held) -> ColumnType {
    match held {
        Held::Long => ColumnType::I64,
        Held::Unsigned => ColumnType::U64,
        Held::Double => ColumnType::F64,
        Held::Boolean => ColumnType::Bool,
        Held::Date | Held::OldDate | Held::DateNanos => ColumnType::DateTime,
        Held::Address => ColumnType::IpAddr,
        Held::Word => ColumnType::Str,
    }
}

fn record(writer: &mut ColumnarWriter, doc: DocId, value: &Scalar, making: &Making<'_>) {
    match value {
        Scalar::Long(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::UnsignedLong(number) => writer.record_numerical(doc, NAME, *number),
        // After all others in the order of raw values.
        Scalar::Double(number) if number.is_nan() => writer.record_numerical(doc, NAME, f64::NAN.abs()),
        Scalar::Double(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::Boolean(flag) => writer.record_bool(doc, NAME, *flag),
        Scalar::Date(nanos) => {
            let count = making.date_count(*nanos);
            writer.record_datetime(doc, NAME, DateTime::from_timestamp_nanos(count));
        }
        Scalar::Ip(address) => writer.record_ip_addr(doc, NAME, *address),
        Scalar::Point(point) => writer.record_numerical(doc, NAME, point.held()),
        // Words have a dictionary of their own, and nothing that is made is any
        // of the others.
        Scalar::Text(_) | Scalar::Binary(_) | Scalar::Range(_) | Scalar::Place(_) | Scalar::Shape(_) => {}
    }
}

impl Origin {
    /// Whether there are documents whose values could not be found out.
    pub fn fails(&self) -> bool {
        !self.failing.is_empty()
    }

    /// Has the request fail if the values of one of these documents could
    /// not be found out.
    pub fn check(&self, docs: &[DocId]) {
        let is_failing = |doc: &DocId| self.failing.binary_search(doc).is_ok();
        if self.fails() && docs.iter().any(is_failing) {
            self.check_all();
        }
    }

    /// The same for all documents.
    pub fn check_all(&self) {
        if let Some(why) = &self.why {
            self.mishap.set(why.clone());
        }
    }
}
