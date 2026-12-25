//! Columns of runtime fields, made for the documents of a segment that
//! aggregations look at. What reads columns does not know the difference.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::Result;
use ruskdb_split::{Reading, Scalar, read_error};
use tantivy::columnar::{ColumnType, ColumnarReader, ColumnarWriter, DynamicColumnHandle};
use tantivy::{DateTime, DocId, SegmentReader};

use super::block::{Budget, Lease};
use super::column::Column;
use super::value::Held;
use crate::nested::levels::Way;
use crate::scripts::Computed;

/// The documents of a segment that one walk over it leads to.
#[derive(Default)]
pub(crate) struct Sight<'a> {
    /// In ascending order. Only known if it matters; it is always right to
    /// assume all of them.
    docs: Option<&'a [DocId]>,
    made: RefCell<HashMap<String, Column>>,
}

/// What goes with a column that was made.
pub(crate) struct Origin {
    field: Computed,
    segment: SegmentReader,
    /// The documents whose values could not be found out, in ascending
    /// order. This is no problem before somebody asks for them.
    failing: Vec<DocId>,
    _lease: Lease,
}

/// The only column there is.
const NAME: &str = "made";

/// After how many documents to see how much memory is in use.
const STRETCH: usize = 1024;

impl<'a> Sight<'a> {
    pub fn of(docs: &'a [DocId]) -> Self {
        Self { docs: Some(docs), made: RefCell::default() }
    }

    /// The nested objects in these documents, if they are known.
    pub fn inside(&self, way: &Way, lease: &mut Lease) -> Result<Option<Vec<DocId>>> {
        let Some(docs) = self.docs else { return Ok(None) };
        lease.hold(docs.iter().map(|doc| way.objects(*doc).len()).sum::<usize>() * size_of::<DocId>())?;
        Ok(Some(docs.iter().flat_map(|doc| way.objects(*doc)).collect()))
    }

    /// The values of `field`, which are `held` like this.
    pub fn column(
        &self,
        field: &Computed,
        held: Held,
        segment: &SegmentReader,
        budget: &Arc<Budget>,
    ) -> Result<Column> {
        if let Some(column) = self.made.borrow().get(field.name()) {
            return Ok(column.clone());
        }
        let column = match self.docs {
            Some(docs) => made(docs.iter().copied(), field, held, segment, budget)?,
            None => made(segment.doc_ids_alive(), field, held, segment, budget)?,
        };
        self.made.borrow_mut().insert(field.name().to_string(), column.clone());
        Ok(column)
    }
}

fn made(
    docs: impl Iterator<Item = DocId>,
    field: &Computed,
    held: Held,
    segment: &SegmentReader,
    budget: &Arc<Budget>,
) -> Result<Column> {
    let mut lease = Lease::new(budget);
    let mut writer = ColumnarWriter::default();
    writer.record_column_type(NAME, column_type(held), false);
    let mut reader = field.on(segment);
    let (mut failing, mut count) = (Vec::new(), 0);
    for (at, doc) in docs.enumerate() {
        // The time is up, or something else has failed.
        let Some(values) = reader.attempt(doc) else { break };
        match values {
            Ok(values) => {
                count += values.len();
                values.iter().for_each(|value| record(&mut writer, doc, value, field.field().reading()));
            }
            Err(_) => failing.push(doc),
        }
        if at % STRETCH == 0 {
            lease.hold(writer.mem_usage() + size_of_val(&failing[..]))?;
        }
    }
    reader.rest();
    let mut bytes = Vec::new();
    if count > 0 {
        writer.serialize(segment.max_doc(), None, &mut bytes).map_err(ruskdb_common::Error::internal)?;
    }
    drop((writer, lease));
    let mut lease = Lease::new(budget);
    lease.hold(bytes.len() + size_of_val(&failing[..]))?;
    let origin = Origin { field: field.clone(), segment: segment.clone(), failing, _lease: lease };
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

fn record(writer: &mut ColumnarWriter, doc: DocId, value: &Scalar, reading: &Reading) {
    match value {
        Scalar::Text(text) => writer.record_str(doc, NAME, text),
        Scalar::Long(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::UnsignedLong(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::Double(number) => writer.record_numerical(doc, NAME, *number),
        Scalar::Boolean(flag) => writer.record_bool(doc, NAME, *flag),
        Scalar::Date(nanos) => {
            let count = reading.date_count(*nanos);
            writer.record_datetime(doc, NAME, DateTime::from_timestamp_nanos(count));
        }
        Scalar::Ip(address) => writer.record_ip_addr(doc, NAME, *address),
        // No runtime field has any of these.
        Scalar::Binary(_) | Scalar::Point(_) | Scalar::Range(_) => {}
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
        let is_failing = |doc: &&DocId| self.failing.binary_search(doc).is_ok();
        if let Some(doc) = docs.iter().filter(|_| self.fails()).find(is_failing) {
            // Asked once more, it says what is wrong.
            let mut reader = self.field.on(&self.segment);
            reader.values(*doc);
            reader.rest();
        }
    }
}
