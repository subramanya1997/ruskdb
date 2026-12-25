//! Columns of runtime fields and of what scripts say, made for the documents
//! of a segment that aggregations look at. What reads columns does not know
//! the difference.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::{Problem, Result};
use ruskdb_script::Refusal;
use ruskdb_split::{Scalar, read_error};
use tantivy::columnar::{ColumnType, ColumnarReader, ColumnarWriter, DynamicColumnHandle};
use tantivy::{DateTime, DocId};

use super::block::Lease;
use super::column::Column;
use super::tree::Segment;
use super::value::Held;
use super::valued::{self, Valued};
use crate::nested::levels::Way;
use crate::query::mishap::Mishap;
use crate::scripts::{Computed, Reader};

/// The documents of a segment that one walk over it leads to.
#[derive(Default)]
pub(crate) struct Sight<'a> {
    /// In ascending order. Only known if it matters; it is always right to
    /// assume all of them.
    docs: Option<&'a [DocId]>,
    /// The scores of these documents, if they have any.
    scores: Option<&'a [f32]>,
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
    Field(&'a Computed, Reader),
    Script(valued::Reader),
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
        Self { docs: Some(docs), scores, made: RefCell::default() }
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
            Maker::Script(script) => return self.made(Making::Script(script.on(segment)?), held, segment),
        };
        if let Some(column) = self.made.borrow().get(field.name()) {
            return Ok(column.clone());
        }
        let column = self.made(Making::Field(field, field.on(segment.reader)), held, segment)?;
        self.made.borrow_mut().insert(field.name().to_string(), column.clone());
        Ok(column)
    }

    fn made(&self, making: Making<'_>, held: Held, segment: &Segment<'_>) -> Result<Column> {
        match self.docs {
            Some(docs) => {
                // Without a query all are equally good.
                let score = |at: usize| self.scores.map_or(1.0, |scores| scores[at]);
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

/// The column of these documents, which come with their scores.
fn made(
    docs: impl Iterator<Item = (DocId, f32)>,
    mut making: Making<'_>,
    held: Held,
    segment: &Segment<'_>,
) -> Result<Column> {
    let (segment, budget) = (segment.reader, segment.budget);
    let mut lease = Lease::new(budget);
    let mut writer = ColumnarWriter::default();
    writer.record_column_type(NAME, column_type(held), false);
    let (mut failing, mut why, mut count) = (Vec::new(), None, 0);
    for (at, (doc, score)) in docs.enumerate() {
        // The time is up, or something else has failed.
        let Some(values) = making.attempt(doc, score) else { break };
        match values {
            Ok(values) => {
                count += values.len();
                values.iter().for_each(|value| record(&mut writer, doc, value, &making));
            }
            Err(refusal) => {
                why.get_or_insert_with(|| refusal.into());
                failing.push(doc);
            }
        }
        if at % STRETCH == 0 {
            lease.hold(writer.mem_usage() + size_of_val(&failing[..]))?;
        }
    }
    making.rest();
    let mut bytes = Vec::new();
    if count > 0 {
        writer.serialize(segment.max_doc(), None, &mut bytes).map_err(ruskdb_common::Error::internal)?;
    }
    drop((writer, lease));
    let mut lease = Lease::new(budget);
    lease.hold(bytes.len() + size_of_val(&failing[..]))?;
    let origin = Origin { failing, why, mishap: making.mishap().clone(), _lease: lease };
    let mut column = Column::empty(segment.max_doc(), held);
    if count > 0 {
        let columns = ColumnarReader::open(bytes).map_err(read_error)?;
        for handle in columns.read_columns(NAME).map_err(read_error)? {
            column = opened(&handle, held)?.unwrap_or(column);
        }
    }
    Ok(column.made_by(origin))
}

fn opened(handle: &DynamicColumnHandle, held: Held) -> Result<Option<Column>> {
    use tantivy::columnar::DynamicColumn::Str;
    if held == Held::Word {
        let words = if let Str(words) = handle.open().map_err(read_error)? { Some(words) } else { None };
        return Ok(words.map(|words| Column::of_words(words.into())));
    }
    let numbers = handle.open_u64_lenient().map_err(read_error)?;
    numbers.map(|numbers| Column::of_numbers(numbers, held, NAME)).transpose()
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
        Scalar::Text(text) => writer.record_str(doc, NAME, text),
        Scalar::Long(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::UnsignedLong(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::Double(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::Boolean(flag) => writer.record_bool(doc, NAME, *flag),
        Scalar::Date(nanos) => {
            let count = making.date_count(*nanos);
            writer.record_datetime(doc, NAME, DateTime::from_timestamp_nanos(count));
        }
        Scalar::Ip(address) => writer.record_ip_addr(doc, NAME, *address),
        Scalar::Point(point) => writer.record_numerical(doc, NAME, point.held()),
        // Nothing that is made is any of these.
        Scalar::Binary(_) | Scalar::Range(_) => {}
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
        if let Some(why) = self.why.as_ref().filter(|_| docs.iter().any(is_failing)) {
            self.mishap.set(why.clone());
        }
    }
}
