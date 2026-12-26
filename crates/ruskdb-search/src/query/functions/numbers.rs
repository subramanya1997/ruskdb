//! The values of a field that functions calculate with.

use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_script::FieldKind;
use ruskdb_split::{Scalar, SegmentNumbers, as_precise};
use tantivy::{DateTime, DocId, SegmentReader, TantivyError};

use crate::fetch::Values;
use crate::geo::Points;
use crate::query::Building;
use crate::query::options::{failed_to_create, uncreated};
use crate::ranking::Held;
use crate::scripts::{Computed, Fields, Reader, SEQ_NO, VERSION};

/// A field and where its values are.
#[derive(Debug, Clone)]
pub(in crate::query) struct FieldColumn {
    pub name: String,
    place: Place,
    held: Held,
    kind: FieldKind,
}

#[derive(Debug, Clone)]
enum Place {
    Column(String),
    Runtime(Computed),
    /// Versions and sequence numbers are kept apart.
    Apart(Arc<Fields>),
}

/// The values of the documents of a segment.
pub(in crate::query) enum From {
    Column(Values),
    Made(Box<Reader>),
    Kept(SegmentNumbers, bool),
}

impl FieldColumn {
    pub fn on(&self, segment: &SegmentReader) -> tantivy::Result<From> {
        let unread = |error: Error| TantivyError::InternalError(error.to_string());
        Ok(match &self.place {
            Place::Column(name) => From::Column(Values::open(segment, name, self.held).map_err(unread)?),
            Place::Runtime(field) => From::Made(field.on(segment).into()),
            Place::Apart(fields) => {
                let numbers = fields.numbers.of(segment);
                let numbers = numbers.ok_or_else(|| unread(Error::internal("numbers that nobody read")))?;
                From::Kept(numbers.of(segment).map_err(unread)?, self.name == VERSION)
            }
        })
    }

    /// The same for points. `None` if no document of the segment has any.
    pub fn points(&self, segment: &SegmentReader) -> tantivy::Result<Option<Points>> {
        match &self.place {
            Place::Column(name) => Points::open(segment, name, None),
            Place::Runtime(field) => Points::open(segment, &self.name, Some(field)),
            Place::Apart(_) => Ok(None),
        }
    }

    pub fn is_date(&self) -> bool {
        self.held.is_date()
    }

    pub fn is_point(&self) -> bool {
        self.held == Held::Point
    }

    /// Whether a script makes its values.
    pub fn is_made(&self) -> bool {
        matches!(self.place, Place::Runtime(_))
    }

    pub fn is_number(&self) -> bool {
        self.held.is_number()
    }
}

impl Building<'_> {
    /// None if the field is not mapped.
    pub(in crate::query) fn field_column(&self, name: &str) -> Result<Option<FieldColumn>> {
        let fields = &self.index.fields;
        let Some((found, kind)) = fields.find(name).map_err(failed_to_create)? else { return Ok(None) };
        let no_column = || failed_to_create(format!("the field [{name}] holds vectors and not numbers"));
        let (column, held) = found.ok_or_else(no_column)?;
        let place = match self.computed(name) {
            Some(field) => Place::Runtime(field),
            None if [VERSION, SEQ_NO].contains(&name) => {
                if name == SEQ_NO {
                    self.index.mapper.check_seq_no().map_err(uncreated)?;
                }
                self.occasion.mishap.expect_numbers();
                Place::Apart(fields.clone())
            }
            None => Place::Column(column.into_owned()),
        };
        Ok(Some(FieldColumn { name: name.into(), place, held, kind }))
    }
}

/// The numbers of a segment's documents. Those of dates are milliseconds,
/// and those of what is true are one.
pub(in crate::query) struct Numbers {
    values: From,
    kind: FieldKind,
}

impl Numbers {
    pub fn on(field: &FieldColumn, segment: &SegmentReader) -> tantivy::Result<Self> {
        Ok(Self { values: field.on(segment)?, kind: field.kind })
    }

    /// Whether a script makes them.
    pub fn are_made(&self) -> bool {
        matches!(self.values, From::Made(_))
    }

    /// Those of a document, in no order.
    pub fn read(&mut self, doc: DocId, out: &mut Vec<f64>) {
        out.clear();
        let values = match &mut self.values {
            From::Column(values) => values,
            From::Made(reader) => {
                return out.extend(reader.values(doc).unwrap_or_default().iter().filter_map(number));
            }
            From::Kept(numbers, is_version) => {
                let numbers = numbers.get(doc);
                return out.push(if *is_version { numbers.version } else { numbers.seq_no } as f64);
            }
        };
        match values {
            Values::Long(column) => out.extend(column.values_for_doc(doc).map(|n| n as f64)),
            Values::Unsigned(column) => out.extend(column.values_for_doc(doc).map(|n| n as f64)),
            Values::Boolean(column) => out.extend(column.values_for_doc(doc).map(f64::from)),
            Values::Date(column, unit) => {
                let nanos = |date: DateTime| i128::from(date.into_timestamp_nanos()) * i128::from(*unit);
                out.extend(column.values_for_doc(doc).map(|date| millis(nanos(date))));
            }
            // As precise as the field is, whatever the column holds.
            Values::Double(column) => {
                out.extend(column.values_for_doc(doc).map(|n| as_precise(n, self.kind)));
            }
            _ => {}
        }
    }
}

fn millis(nanos: i128) -> f64 {
    nanos.div_euclid(1_000_000) as f64
}

fn number(value: &Scalar) -> Option<f64> {
    Some(match value {
        Scalar::Long(n) => *n as f64,
        Scalar::UnsignedLong(n) => *n as f64,
        Scalar::Double(n) => *n,
        Scalar::Boolean(is_true) => f64::from(*is_true),
        Scalar::Date(nanos) => millis(*nanos),
        _ => return None,
    })
}
