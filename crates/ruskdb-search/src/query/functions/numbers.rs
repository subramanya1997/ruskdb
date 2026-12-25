//! The values of a field that functions calculate with.

use ruskdb_common::Result;
use ruskdb_script::FieldKind;
use ruskdb_split::to_half;
use tantivy::{DateTime, DocId, SegmentReader, TantivyError};

use crate::fetch::Values;
use crate::query::Building;
use crate::query::options::failed_to_create;
use crate::ranking::Held;

/// A field and the column its values are in.
#[derive(Debug, Clone)]
pub(in crate::query) struct FieldColumn {
    pub name: String,
    column: String,
    held: Held,
    kind: FieldKind,
}

impl FieldColumn {
    pub fn on(&self, segment: &SegmentReader) -> tantivy::Result<Values> {
        Values::open(segment, &self.column, self.held)
            .map_err(|error| TantivyError::InternalError(error.to_string()))
    }

    pub fn is_date(&self) -> bool {
        self.held.is_date()
    }

    pub fn is_point(&self) -> bool {
        self.held == Held::Point
    }

    pub fn is_number(&self) -> bool {
        self.held.is_number()
    }
}

impl Building<'_> {
    /// None if the field is not mapped.
    pub(in crate::query) fn field_column(&self, name: &str) -> Result<Option<FieldColumn>> {
        let Some((found, kind)) = self.index.fields.find(name).map_err(failed_to_create)? else {
            return Ok(None);
        };
        let no_column = || failed_to_create(format!("the field [{name}] holds vectors and not numbers"));
        let (column, held) = found.ok_or_else(no_column)?;
        Ok(Some(FieldColumn { name: name.into(), column: column.into_owned(), held, kind }))
    }
}

/// The numbers of a segment's documents. Those of dates are milliseconds,
/// and those of what is true are one.
pub(in crate::query) struct Numbers {
    values: Values,
    kind: FieldKind,
}

impl Numbers {
    pub fn on(field: &FieldColumn, segment: &SegmentReader) -> tantivy::Result<Self> {
        Ok(Self { values: field.on(segment)?, kind: field.kind })
    }

    /// Those of a document, in no order.
    pub fn read(&self, doc: DocId, out: &mut Vec<f64>) {
        out.clear();
        match &self.values {
            Values::Long(column) => out.extend(column.values_for_doc(doc).map(|n| n as f64)),
            Values::Unsigned(column) => out.extend(column.values_for_doc(doc).map(|n| n as f64)),
            Values::Boolean(column) => out.extend(column.values_for_doc(doc).map(f64::from)),
            Values::Date(column, unit) => {
                let nanos = |date: DateTime| i128::from(date.into_timestamp_nanos()) * i128::from(*unit);
                let millis = |date| nanos(date).div_euclid(1_000_000) as f64;
                out.extend(column.values_for_doc(doc).map(millis));
            }
            // As precise as the field is, whatever the column holds.
            Values::Double(column) => out.extend(column.values_for_doc(doc).map(|n| match self.kind {
                FieldKind::Float => f64::from(n as f32),
                FieldKind::HalfFloat => to_half(n as f32),
                _ => n,
            })),
            _ => {}
        }
    }
}
