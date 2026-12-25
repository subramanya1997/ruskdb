//! What scripts have of fields that are in no column. `field('name')` gives
//! what is in the source, as a column would have it, and `doc['name']` the
//! words of a text with `fielddata`. These are made one document at a time,
//! where Elasticsearch turns the index of all documents around in memory.

use std::collections::BTreeSet;
use std::rc::Rc;

use ruskdb_common::KeptSource;
use ruskdb_split::{MappedField, Scalar};
use tantivy::DocId;

use super::Fields;
use crate::fetch::Held;

/// The values of one document. Its source is read once for all fields that a
/// script has asked for so far.
#[derive(Default)]
pub(super) struct Given {
    asked: Vec<(Box<str>, As)>,
    doc: Option<DocId>,
    values: Vec<Rc<[Scalar]>>,
}

/// How a script wants to see a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum As {
    Values,
    Words,
}

impl Given {
    /// One more field to read, and its number.
    pub fn add(&mut self, name: &str, seen: As) -> usize {
        self.asked.push((name.into(), seen));
        self.asked.len() - 1
    }

    /// The values of a field, if they have been read.
    pub fn of(&self, doc: DocId, field: usize) -> Option<Rc<[Scalar]>> {
        self.values.get(field).filter(|_| self.doc == Some(doc)).cloned()
    }

    pub fn read(&mut self, doc: DocId, held: &Held<'_>, fields: &Fields) {
        let of = |(name, seen): &(Box<str>, As)| match seen {
            As::Values => fields.mapped(name).map(|field| values(field, held, fields)),
            // As with columns, there are none of a field that only others
            // have.
            As::Words => {
                let texts = values(fields.mapper.mapped(name)?, held, fields);
                Some(words(name, &texts, fields))
            }
        };
        self.values = self.asked.iter().map(|asked| of(asked).unwrap_or_default().into()).collect();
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

/// The words of texts, each once and in order.
fn words(name: &str, texts: &[Scalar], fields: &Fields) -> Vec<Scalar> {
    let mapper = &fields.mapper;
    let standard = || mapper.analyzer("default").ok();
    let Some(analyzer) = mapper.index_analyzer(name).cloned().or_else(standard) else { return Vec::new() };
    let texts = texts.iter().filter_map(|text| if let Scalar::Text(text) = text { Some(text) } else { None });
    let words = texts.flat_map(|text| analyzer.every_word(text)).map(|token| token.text);
    let words: BTreeSet<String> = words.collect();
    words.into_iter().map(Scalar::Text).collect()
}

/// Why the words of a text with `fielddata` cannot be told, if so: what is
/// not in the source would seem to have none.
pub(super) fn wordless(name: &str, fields: &Fields) -> Option<String> {
    let is_whole = matches!(fields.mapper.kept_source(), KeptSource::Whole | KeptSource::Synthetic);
    (!is_whole).then(|| {
        format!(
            "[fielddata] on the text field [{name}] is made from the source, which this index does not keep, or \
             not all of it; use a keyword field instead"
        )
    })
}
