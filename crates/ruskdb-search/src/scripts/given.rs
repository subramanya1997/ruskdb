//! What scripts have of fields that are in no column. `field('name')` gives
//! what is in the source, as a column would have it.

use std::rc::Rc;

use ruskdb_split::{MappedField, Scalar};
use tantivy::DocId;

use super::Fields;
use crate::fetch::Held;

/// The values of one document. Its source is read once for all fields that a
/// script has asked for so far.
#[derive(Default)]
pub(super) struct Given {
    asked: Vec<Box<str>>,
    doc: Option<DocId>,
    values: Vec<Rc<[Scalar]>>,
}

impl Given {
    /// One more field to read, and its number.
    pub fn add(&mut self, name: &str) -> usize {
        self.asked.push(name.into());
        self.asked.len() - 1
    }

    /// The values of a field, if they have been read.
    pub fn of(&self, doc: DocId, field: usize) -> Option<Rc<[Scalar]>> {
        self.values.get(field).filter(|_| self.doc == Some(doc)).cloned()
    }

    pub fn read(&mut self, doc: DocId, held: &Held<'_>, fields: &Fields) {
        let of = |name: &str| fields.mapped(name).map(|field| values(field, held, fields));
        self.values = self.asked.iter().map(|name| of(name).unwrap_or_default().into()).collect();
        self.doc = Some(doc);
    }
}

/// Values that are not in the index are left out here, too.
fn values(field: &MappedField, held: &Held<'_>, fields: &Fields) -> Vec<Scalar> {
    let sources = std::iter::once(field.source.as_str()).chain(fields.copied_to(&field.source));
    let given = sources.flat_map(|source| held.source.given(field, source));
    let taken = given.filter_map(|value| match field.taken(value).ok()?? {
        Scalar::Point(point) => point.rounded().ok().map(Scalar::Point),
        value => Some(value),
    });
    let mut values: Vec<Scalar> = taken.collect();
    values.sort_by(Scalar::order);
    // A column has a word only once for each document.
    values.dedup_by(|a, b| matches!((a, b), (Scalar::Text(a), Scalar::Text(b)) if a == b));
    values
}
