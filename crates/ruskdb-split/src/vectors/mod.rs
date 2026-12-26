//! Fields of vectors.
//!
//! Tantivy knows nothing of them. The vectors of a segment are in a file of
//! their own beside its others ([`file`]), numbered like its documents. While
//! a split is written it is not known yet which document gets which number,
//! so vectors wait in a [`spool`] until it is.

mod count;
mod file;
mod spool;

use std::sync::Arc;

use ruskdb_common::{DenseVector, Error, FieldMapping, Problem, Result, java_text, token};
use ruskdb_vector::{Encoded, Numbers, Space};
use serde_json::Value;

use crate::document::refused;

pub use count::count_vectors;
pub(crate) use file::vectors_path;
pub use file::{DocIds, FieldVectors, Magnitudes, Part, SegmentVectors, join_vectors};
pub(crate) use spool::Owner;
pub use spool::{SpooledVectors, VectorSpool};

/// A field that holds vectors.
#[derive(Debug, Clone)]
pub struct VectorField {
    pub name: Arc<str>,
    pub vector: DenseVector,
    /// As its mapping has it.
    pub(crate) mapping: FieldMapping,
}

impl VectorField {
    pub(crate) fn new(name: &str, mapping: &FieldMapping) -> Option<Self> {
        let vector = DenseVector::of(mapping)?;
        Some(Self { name: name.into(), vector, mapping: mapping.clone() })
    }

    /// Whether other fields get what it is given.
    pub(crate) fn is_copied(&self) -> bool {
        self.mapping.options.contains_key("copy_to") || !self.mapping.fields.is_empty()
    }

    /// The vector that a value in a source stands for, if it is one.
    pub fn numbers(&self, value: &Value) -> Option<Numbers> {
        read(value, &self.vector).ok()
    }
}

/// The vector one document has in one field.
#[derive(Debug, Clone, PartialEq)]
pub struct DocVector {
    pub field: Arc<str>,
    pub space: Space,
    pub vector: Encoded,
    /// Which of the nested objects at the path of the field has it, counted
    /// within the document. Zero for a field of the document itself.
    pub object: u32,
    /// Whether its length is kept though comparing does not take it.
    pub keeps_length: bool,
}

impl DocVector {
    /// Its numbers as they will be read from the index.
    pub(crate) fn numbers(&self) -> Numbers {
        self.space.decode(&self.vector.bytes, self.vector.magnitude)
    }
}

/// Why a value is no vector.
enum Unreadable {
    /// It is something else.
    Malformed(String),
    /// It is one the field cannot have.
    Unfit(String),
}

/// What a value in a document comes to.
pub(crate) enum Taken {
    Vector(DocVector),
    /// The field, as it is now that the dimensions of its vectors are known.
    Completed(FieldMapping),
}

/// Takes `value` for a vector that the document `id` has in `field`.
pub(crate) fn take(field: &VectorField, id: &str, value: &Value) -> Result<Taken> {
    let VectorField { name, vector, mapping } = field;
    let unfit = |why: String| refused(format!("failed to parse: {why}"), why);
    let numbers = read(value, vector).map_err(|why| match why {
        Unreadable::Unfit(why) => unfit(why),
        Unreadable::Malformed(why) => {
            let cause = Problem::bad("parsing_exception", why.clone());
            let reason = format!("failed to parse: {why}");
            Problem::bad("document_parsing_exception", reason).because(cause).into()
        }
    })?;
    let dims = numbers.dims(vector.element);
    let Some(space) = vector.space() else {
        let completed = mapping.with_dims(dims, name).map_err(|error| match error {
            // Not wrapped, as it is no trouble with a mapping somebody gave.
            Error::Problem(problem) => {
                problem.cause.map_or(Problem { cause: None, ..*problem }, |c| *c).into()
            }
            other => other,
        })?;
        // The dimensions are there to stay, so the vector has to be as well.
        if let Some(field) = VectorField::new(name, &completed) {
            take(&field, id, value)?;
        }
        return Ok(Taken::Completed(completed));
    };
    if dims != space.dims {
        let start = format!("The [dense_vector] field [{name}] in doc [document with id '{id}'] has");
        return Err(unfit(match dims > space.dims {
            true => format!("{start} more dimensions than defined in the mapping [{}]", space.dims),
            false => format!(
                "{start} a different number of dimensions [{dims}] than defined in the mapping [{}]",
                space.dims
            ),
        }));
    }
    let (keeps_length, vector) = (vector.keeps_lengths(), space.encode(&numbers).map_err(unfit)?);
    Ok(Taken::Vector(DocVector { field: name.clone(), space, vector, object: 0, keeps_length }))
}

/// Reads the numbers of a vector in a document. How many there are to be is
/// for the caller to check.
fn read(value: &Value, vector: &DenseVector) -> std::result::Result<Numbers, Unreadable> {
    use Unreadable::{Malformed, Unfit};
    let element = vector.element;
    let items = match value {
        Value::String(text) => {
            return ruskdb_vector::decode(text, element, vector.dims).map_err(Malformed);
        }
        Value::Array(items) => items,
        other => {
            let (token, value) = (token(other), java_text(other));
            return Err(Malformed(format!("Unsupported type [{token}] for provided value [{value}]")));
        }
    };
    let number = |item: &Value| {
        item.as_f64().ok_or_else(|| {
            Malformed(format!(
                "Failed to parse object: expecting token of type [VALUE_NUMBER] but found [{}]",
                token(item)
            ))
        })
    };
    // Whatever comes after the most there can be is not looked at.
    let most = element.dims().1.min(vector.dims.unwrap_or(usize::MAX)) + 1;
    if element.is_float() {
        let floats = items.iter().take(most).map(|item| number(item).map(|n| n as f32));
        return floats.collect::<Result<_, _>>().map(Numbers::Floats);
    }
    let byte = |(at, item): (usize, &Value)| {
        let found = number(item)?;
        if found.fract() != 0.0 {
            return Err(Unfit(format!(
                "element_type [{}] vectors only support non-decimal values but found decimal value [{found:?}] \
                 at dim [{at}];",
                element.name()
            )));
        }
        if !(-128.0..=127.0).contains(&found) {
            return Err(Unfit(format!(
                "element_type [{}] vectors only support integers between [-128, 127] but found [{found}] at dim \
                 [{at}];",
                element.name()
            )));
        }
        Ok(found as i8)
    };
    items.iter().take(most).enumerate().map(byte).collect::<Result<_, _>>().map(Numbers::Bytes)
}
