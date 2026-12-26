//! What there is to know about the levels of an index.

use std::sync::Arc;

use ruskdb_analysis::Registry;
use ruskdb_common::{DOC_COUNT, Error, FieldType, IndexConfig, KeptSource, Kind, Result};
use serde_json::{Value as Json, json};
use tantivy::TantivyDocument;
use tantivy::schema::{Field, Value};

use crate::document::Frame;
use crate::mapper::{DocMapper, hold_apart};

/// The objects at one nested path.
pub struct Level {
    pub path: Arc<str>,
    /// The number of the level around it. `None` if that is the documents.
    pub above: Option<usize>,
    /// Turns an object into what is indexed. Its fields have their full names.
    pub mapper: Arc<DocMapper>,
    /// How the values get to the level around it and to the documents, if
    /// these have them too.
    pub(crate) to_above: Option<Arc<Copies>>,
    pub(crate) to_documents: Option<Arc<Copies>>,
    in_documents: bool,
    /// Whether the mapping says so in as many words.
    pub in_root: bool,
}

/// Fields that are in two schemas.
#[derive(Default)]
pub(crate) struct Copies {
    /// For each field of the one what it is in the other, and the number of
    /// the mapped field there if each of its words comes once.
    fields: Vec<Option<(Field, Option<usize>)>>,
    /// The same for mapped fields, by their numbers in the mappers.
    numbers: Vec<(usize, usize)>,
}

impl Copies {
    fn between(from: &DocMapper, to: &DocMapper) -> Self {
        let mut copies = Self { fields: vec![None; from.schema().num_fields()], numbers: Vec::new() };
        for (number, field) in from.fields.iter().enumerate() {
            let Some(other) = to.number(&field.name) else { continue };
            copies.numbers.push((number, other));
            let once = field.inspected.as_ref().is_some_and(|inspected| inspected.once);
            let words = (once || field.field_type == FieldType::Keyword).then_some(other);
            for (field, other) in from.columns_of(field).zip(to.columns_of(&to.fields[other])) {
                copies.fields[field.field_id() as usize] = Some((other, words));
            }
        }
        copies
    }

    pub fn carry(&self, from: &Frame<'_>, to: &mut Frame<'_>) {
        for (number, other) in &self.numbers {
            to.carry_counts(*other, from, *number);
        }
        for (field, value) in from.doc.field_values() {
            let Some((other, once)) = self.fields[field.field_id() as usize] else { continue };
            match (once, value.as_str(), value.as_pre_tokenized_text()) {
                (Some(number), Some(word), _) => to.carry_word(number, other, word),
                (Some(_), _, Some(text)) => to.add_tokens(other, text.tokens, true),
                _ => to.doc.add_field_value(other, value),
            }
        }
        let worded = from.worded.iter().filter_map(|field| self.fields[field.field_id() as usize]);
        to.worded.extend(worded.map(|(other, _)| other));
        for (number, other) in &self.numbers {
            to.counts[*other] = to.counts[*other].saturating_add(from.counts[*number]);
        }
        for (name, held) in from.apart.iter().filter(|(name, _)| to.mapper.number(name).is_some()) {
            if let (Json::Array(all), Json::Array(values)) = (to.apart.entry(name).or_insert(json!([])), held)
            {
                all.extend_from_slice(values);
            }
        }
        to.apart_bytes += from.apart_bytes;
        for (number, shapes) in &from.shapes {
            let Some((_, other)) = self.numbers.iter().find(|(own, _)| own == number) else { continue };
            shapes.iter().for_each(|shape| to.add_shape(*other, shape.clone()));
        }
    }
}

impl Level {
    pub(crate) fn all(config: &IndexConfig, registry: &Arc<Registry>) -> Result<Vec<Self>> {
        let mut levels: Vec<Self> = Vec::new();
        let kept_source = KeptSource::of(config);
        for nested in config.mapping.nested() {
            if !config.can_grow() {
                let why = "type [nested] needs an index created by a later version of RuskDB";
                return Err(Error::invalid(format!("field [{}]: {why}", nested.path)));
            }
            let config = IndexConfig {
                mapping: config.mapping.of_objects(&nested.path),
                timestamp_field: None,
                // Only documents stand for several.
                field_order: config.field_order.iter().filter(|name| *name != DOC_COUNT).cloned().collect(),
                ..config.clone()
            };
            let mut mapper = DocMapper::of_level(&config, registry.clone())?;
            if let Some(field) = mapper.fields.iter().find(|field| field.script.is_some()) {
                let why = "[script] in nested objects is not supported yet";
                return Err(Error::invalid(format!("field [{}]: {why}", field.name)));
            }
            if let Some(field) = mapper.completions.first() {
                let why = "type [completion] in nested objects is not supported yet";
                return Err(Error::invalid(format!("field [{}]: {why}", field.name)));
            }
            let vector = mapper.vectors.first().map(|field| (&field.name, Kind::DenseVector));
            let special = vector.or_else(|| mapper.features.first().map(|f| (&f.name, f.options.kind)));
            if let Some((name, kind)) = special.filter(|_| nested.in_above || nested.in_documents) {
                let kind = kind.name();
                let why = "in nested objects that are included in what they are in is not supported yet";
                return Err(Error::invalid(format!("field [{name}]: type [{kind}] {why}")));
            }
            let fields = Arc::make_mut(&mut mapper.fields);
            hold_apart(fields, &kept_source);
            let above = nested.above.filter(|_| nested.in_above).map(|above| &levels[above].mapper);
            levels.push(Self {
                path: nested.path.into(),
                above: nested.above,
                to_above: above.map(|above| Copies::between(&mapper, above).into()),
                to_documents: None,
                in_documents: nested.in_documents || (nested.in_above && nested.above.is_none()),
                in_root: nested.in_root,
                mapper: Arc::new(mapper),
            });
        }
        Ok(levels)
    }

    /// The same with what the mapper of the documents knows.
    pub(crate) fn known_to(&self, documents: &DocMapper) -> Self {
        let copies = || Arc::new(Copies::between(&self.mapper, documents));
        Self {
            path: self.path.clone(),
            mapper: Arc::new(self.mapper.known_to(documents)),
            to_above: self.to_above.clone(),
            to_documents: self.to_documents.clone().or_else(|| self.in_documents.then(copies)),
            ..*self
        }
    }

    /// Whether what is at `path` is in these objects, or is them.
    pub fn has(&self, path: &str) -> bool {
        path.strip_prefix(&*self.path).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    }
}

/// The objects of a document at one nested path, in their order.
pub struct Objects {
    pub path: Arc<str>,
    /// Each with the number of the one it is in, among the objects of the
    /// document at the level above. 0 if that is the documents.
    pub docs: Vec<(u32, TantivyDocument)>,
}
