//! Fields of texts that are suggested to those who type how they begin.
//!
//! Each such field is one of bytes whose terms are the suggestions: how they
//! are put together, [`Key`] tells. What begins the same way is a stretch of
//! terms, and [`Weights`] has the weight of each, so that the heaviest are
//! found without looking at the rest. Neither holds anything in memory.

mod key;
mod weights;

use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Arc;

use ruskdb_analysis::{Analyzer, MAX_WORD, Row};
use ruskdb_common::{
    CompletionOptions, Context, ContextKind, Error, FieldMapping, Kind, Leaf, Problem, Result, java_text,
    token,
};
use ruskdb_geo::{NOT_NUMBERS, Rules, geohash, point_of_geohash, points_in, read_point};
use serde_json::{Map, Value, json};
use tantivy::schema::{BytesOptions, Field, SchemaBuilder};

use crate::document::{refused, too_long};
use crate::mapper::DocMapper;
use crate::values::Scalar;

pub use key::{Key, context_prefix};
pub use weights::{CHUNK, Chunk, Weights, weight_bytes};
pub(crate) use weights::{count_bytes, weights_path, write_weights};

/// What is between two words in a row.
pub const BETWEEN: char = '\u{1f}';
/// Characters that a text cannot have.
const RESERVED: [char; 3] = ['\0', '\u{1e}', BETWEEN];

/// Ways to read one text.
const MOST_READINGS: usize = 1000;
/// Bytes that the terms of a document may have in one field.
const MOST_BYTES: usize = 16 << 20;

/// What the terms of a field are kept under. No field can be called so, as
/// none has an empty part in its name.
const PLAIN: &str = "..suggested";
const WITH_CONTEXTS: &str = "..suggested_within";

/// A field that holds suggestions.
#[derive(Debug, Clone)]
pub struct CompletionField {
    pub name: Arc<str>,
    pub options: CompletionOptions,
    pub field: Field,
    /// Whose values it holds: a sub-field has its parent's.
    pub source: String,
    index_analyzer: Analyzer,
    search_analyzer: Analyzer,
}

impl CompletionField {
    /// Adds the field to a schema, if it holds suggestions.
    pub(crate) fn new(
        leaf: &Leaf<'_>,
        builder: &mut SchemaBuilder,
        analyzer: impl Fn(&str) -> Result<Analyzer>,
    ) -> Result<Option<Self>> {
        let Some(options) = CompletionOptions::of(leaf.field) else { return Ok(None) };
        let index_analyzer = analyzer(leaf.field.text("analyzer").unwrap_or("simple"))?;
        let search_analyzer = match leaf.field.text("search_analyzer") {
            Some(name) => analyzer(name)?,
            None => index_analyzer.clone(),
        };
        let called = if options.contexts.is_empty() { PLAIN } else { WITH_CONTEXTS };
        let field =
            builder.add_bytes_field(&format!("{}{called}", leaf.path), BytesOptions::default().set_indexed());
        Ok(Some(Self {
            name: leaf.path.as_str().into(),
            options,
            field,
            source: leaf.source.clone(),
            index_analyzer,
            search_analyzer,
        }))
    }

    /// Whether a field of a schema has suggestions for its terms, and if so,
    /// whether they have contexts.
    pub fn is_called(name: &str) -> Option<bool> {
        match (name.ends_with(PLAIN), name.ends_with(WITH_CONTEXTS)) {
            (true, _) => Some(false),
            (_, true) => Some(true),
            _ => None,
        }
    }

    /// Which field of the mapping a field of a schema is, if it has
    /// suggestions.
    pub(crate) fn path(name: &str) -> Option<&str> {
        name.strip_suffix(PLAIN).or_else(|| name.strip_suffix(WITH_CONTEXTS))
    }

    fn rows(&self, analyzer: &Analyzer, text: &str) -> Result<Vec<String>> {
        let between = self.options.separators.then_some(BETWEEN);
        analyzer.readings(text, Row { between, gaps: self.options.increments, most: MOST_READINGS })
    }

    /// The rows of words that a text which somebody types stands for.
    /// `analyzer` is used instead of the one of the field.
    pub fn typed(&self, text: &str, analyzer: Option<&Analyzer>) -> Result<Vec<String>> {
        self.rows(analyzer.unwrap_or(&self.search_analyzer), text)
    }

    /// Refuses a value that a field with this mapping could not have.
    pub(crate) fn check(name: &str, mapping: &FieldMapping, value: &Value) -> Result<()> {
        match CompletionOptions::of(mapping) {
            Some(options) => Found::default().take(name, &options, value),
            None => Ok(()),
        }
    }
}

/// The suggestions a document has in one field.
#[derive(Default)]
pub(crate) struct Found {
    given: Vec<Given>,
    is_there: bool,
}

#[derive(Default)]
struct Given {
    text: String,
    weight: u32,
    /// Values of contexts by the place of the context in the mapping.
    contexts: Vec<(u8, String)>,
}

fn illegal(why: impl Into<String>) -> Error {
    let why = why.into();
    refused(format!("failed to parse: {why}"), why)
}

fn unparsable(kind: &'static str, why: String) -> Error {
    let reason = format!("failed to parse: {why}");
    Problem::bad("document_parsing_exception", reason).because(Problem::bad(kind, why)).into()
}

/// What a token is called where errors tell what they have found.
fn found(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "VALUE_BOOLEAN",
        other => token(other),
    }
}

impl Found {
    /// Takes a value of the field `name`, or a list of them. Without the
    /// analyzer this finds all that can be wrong with it.
    pub fn take(&mut self, name: &str, options: &CompletionOptions, value: &Value) -> Result<()> {
        self.is_there |= !value.is_null();
        match value {
            Value::Null => Ok(()),
            Value::Array(items) => items.iter().try_for_each(|item| self.take_one(None, name, options, item)),
            one => self.take_one(Some(name), name, options, one),
        }
    }

    fn take_one(
        &mut self,
        called: Option<&str>,
        name: &str,
        options: &CompletionOptions,
        value: &Value,
    ) -> Result<()> {
        match value {
            Value::String(text) => {
                self.add(name, options, Given { text: text.clone(), weight: 1, contexts: Vec::new() })
            }
            Value::Object(object) => self.take_object(name, options, object),
            other => {
                let called = called.unwrap_or("null");
                let found = found(other);
                let why = format!("failed to parse [{called}]: expected text or object, but got {found}");
                Err(unparsable("parsing_exception", why))
            }
        }
    }

    fn take_object(
        &mut self,
        name: &str,
        options: &CompletionOptions,
        object: &Map<String, Value>,
    ) -> Result<()> {
        let (mut texts, mut weight, mut contexts) = (Vec::new(), 1, Vec::new());
        for (key, value) in object {
            match key.as_str() {
                "input" => {
                    let items = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
                    for item in items {
                        let Value::String(text) = item else {
                            let found = found(item);
                            return Err(illegal(match value.is_array() {
                                true => format!("input array must have string values, but was [{found}]"),
                                false => format!("input must be a string or array, but was [{found}]"),
                            }));
                        };
                        texts.push(text.clone());
                    }
                }
                "weight" => weight = weight_of(value)?,
                "contexts" if options.contexts.is_empty() => {
                    return Err(illegal(format!("contexts field is not supported for field: [{name}]")));
                }
                "contexts" => {
                    let Value::Object(given) = value else {
                        let found = found(value);
                        return Err(illegal(format!(
                            "contexts must be an object or an array , but was [{found}]"
                        )));
                    };
                    for (called, values) in given {
                        let known = options.contexts.iter().position(|context| context.name == *called);
                        let place = known.ok_or_else(|| illegal(no_context(called, options)))?;
                        let values = values_of(&options.contexts[place], values)?;
                        contexts.extend(values.into_iter().map(|value| (place as u8, value)));
                    }
                }
                other => {
                    return Err(illegal(format!(
                        "unknown field name [{other}], must be one of [input, weight, contexts]"
                    )));
                }
            }
        }
        texts
            .into_iter()
            .try_for_each(|text| self.add(name, options, Given { text, weight, contexts: contexts.clone() }))
    }

    fn add(&mut self, name: &str, options: &CompletionOptions, given: Given) -> Result<()> {
        let text = shortened(&given.text, options.longest);
        if let Some((at, letter)) = text.char_indices().find(|(_, letter)| RESERVED.contains(letter)) {
            return Err(illegal(format!(
                "Illegal input [{text}] UTF-16 codepoint [{:#x}] at position {} is a reserved character",
                letter as u32,
                text[..at].encode_utf16().count()
            )));
        }
        given.contexts.iter().try_for_each(|(_, value)| check_context(name, value))?;
        self.given.push(given);
        Ok(())
    }

    /// Adds what was found in another place of the same document.
    pub fn join(&mut self, other: Self) {
        self.is_there |= other.is_there;
        self.given.extend(other.given);
    }

    /// Whether the document has the field at all, with or without anything
    /// to suggest.
    pub fn is_there(&self) -> bool {
        self.is_there
    }

    /// The texts, for sub-fields of other types.
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.given.iter().map(|given| given.text.as_str())
    }

    /// Every suggestion as a document would have it, for sub-fields that have
    /// suggestions themselves. `options` are those it was read with.
    pub fn each<'a>(&'a self, options: &'a CompletionOptions) -> impl Iterator<Item = Value> + 'a {
        self.given.iter().map(|Given { text, weight, contexts }| {
            let mut one = json!({ "input": text, "weight": weight });
            for (place, value) in contexts {
                let named = &mut one["contexts"][&options.contexts[usize::from(*place)].name];
                match named.as_array_mut() {
                    Some(values) => values.push(value.as_str().into()),
                    None => *named = json!([value]),
                }
            }
            one
        })
    }

    /// The terms of a document. `shared` are the values of contexts that all
    /// of its suggestions have. Texts without a letter are none, and are
    /// `ignored`. What is there twice for a context counts with the greater
    /// weight.
    pub fn terms(
        &self,
        field: &CompletionField,
        shared: &[(u8, String)],
        ignored: &mut bool,
    ) -> Result<Vec<Vec<u8>>> {
        let CompletionField { name, options, .. } = field;
        let mut terms = Vec::new();
        let mut bytes = 0;
        let mut given: Vec<&Given> = self.given.iter().collect();
        given.sort_by_key(|given| Reverse(given.weight));
        let mut known = HashSet::new();
        for Given { text, weight, contexts } in given {
            if text.trim().is_empty() {
                *ignored = true;
                continue;
            }
            let text = shortened(text, options.longest);
            let mut values: Vec<Option<(u8, &str)>> = Vec::new();
            for (place, value) in contexts.iter().chain(shared) {
                check_context(name, value)?;
                values.push(Some((*place, value)));
            }
            if options.contexts.is_empty() {
                values.push(None);
            } else if values.is_empty() {
                let reason = format!("Contexts are mandatory in context enabled completion field [{name}]");
                return Err(Problem::bad("illegal_argument_exception", reason).into());
            }
            values.retain(|value| known.insert((text, *value)));
            if values.is_empty() {
                continue;
            }
            let rows = field.rows(&field.index_analyzer, text)?;
            for row in &rows {
                for value in &values {
                    let context = value.map(|(place, value)| (place, value.as_bytes()));
                    let term = Key { context, row: row.as_bytes(), weight: *weight, text }.to_bytes();
                    if term.len() > MAX_WORD {
                        return Err(illegal(too_long(name, text)));
                    }
                    bytes += term.len();
                    if bytes > MOST_BYTES {
                        let most = MOST_BYTES >> 20;
                        return Err(illegal(format!(
                            "the suggestions of a document in field [{name}], each once for every context, \
                             must not exceed {most} MiB"
                        )));
                    }
                    terms.push(term);
                }
            }
        }
        Ok(terms)
    }
}

/// Refuses a value of a context that could not be told from what follows it.
fn check_context(name: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(illegal(format!("Illegal context [{value}] of field [{name}]")));
    }
    Ok(())
}

/// The beginning of a text with so many UTF-16 units. A character that needs
/// two is not torn apart.
fn shortened(text: &str, most: usize) -> &str {
    if text.len() <= most {
        return text;
    }
    let mut units = 0;
    let end = text.char_indices().find(|(_, letter)| {
        let is_past = units >= most;
        units += letter.len_utf16();
        is_past
    });
    end.map_or(text, |(end, _)| &text[..end])
}

fn weight_of(value: &Value) -> Result<u32> {
    let text = match value {
        Value::Number(_) | Value::String(_) => java_text(value),
        other => {
            let found = found(other);
            return Err(illegal(format!("weight must be a number or string, but was [{found}]")));
        }
    };
    let number: i64 =
        text.parse().map_err(|_| illegal(format!("weight must be an integer, but was [{text}]")))?;
    u32::try_from(number).ok().filter(|weight| *weight <= i32::MAX as u32).ok_or_else(|| {
        illegal(format!("weight must be in the interval [0..{}], but was [{number}]", i32::MAX))
    })
}

/// The values at a path of a document, not `null` ones.
fn at_path<'a>(value: &'a Value, path: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| at_path(item, path, out)),
        Value::Object(object) => {
            for (key, value) in object {
                match path.strip_prefix(key.as_str()) {
                    Some("") => out.push(value),
                    Some(rest) if rest.starts_with('.') => at_path(value, &rest[1..], out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

impl DocMapper {
    /// The contexts that a document gives to all its suggestions in a field.
    pub(crate) fn contexts_of(&self, field: &CompletionField, document: &Value) -> Result<Vec<(u8, String)>> {
        let mut contexts = Vec::new();
        for (place, context) in field.options.contexts.iter().enumerate() {
            let Some(from) = context.path.as_deref().and_then(|path| self.indexed(path)) else { continue };
            let mut found = Vec::new();
            at_path(document, &from.source, &mut found);
            for value in found {
                let place = place as u8;
                if let ContextKind::Geo(letters) = context.kind {
                    let cells = points_in(value).filter_map(|point| cell_of(point, letters).ok());
                    contexts.extend(cells.map(|cell| (place, cell)));
                    continue;
                }
                let items = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
                for item in items {
                    // What the field leaves out is no context either.
                    let Ok(Some(taken)) = from.taken(item) else { continue };
                    let text = match taken {
                        Scalar::Text(text) => text,
                        Scalar::Long(number) => number.to_string(),
                        Scalar::UnsignedLong(number) => number.to_string(),
                        Scalar::Double(number) => java_text(&number.into()),
                        Scalar::Date(nanos) => (nanos.div_euclid(1_000_000)).to_string(),
                        _ => {
                            let from = &from.name;
                            let reason = format!(
                                "Failed to parse context field [{from}], only keyword and text fields are accepted"
                            );
                            return Err(Problem::bad("illegal_argument_exception", reason).into());
                        }
                    };
                    contexts.push((place, text));
                }
            }
        }
        Ok(contexts)
    }

    /// Refuses contexts whose values come from where there cannot be any.
    pub(crate) fn check_contexts(&self) -> Result<()> {
        for (context, path) in self.completions.iter().flat_map(|field| field.options.paths()) {
            let name = &context.name;
            let field = self.indexed(path);
            let why = match context.kind {
                ContextKind::Category if path.starts_with('_') => {
                    let reason = format!("[{path}] as the [path] of context [{name}] is not supported yet");
                    return Err(Problem::bad("illegal_argument_exception", reason).into());
                }
                ContextKind::Category => continue,
                ContextKind::Geo(_) => match field.map(|field| field.kind) {
                    Some(Kind::GeoPoint) => continue,
                    Some(kind) => format!(
                        "field [{path}] referenced in context [{name}] must be mapped to geo_point, found [{}]",
                        kind.name()
                    ),
                    None => {
                        format!("field [{path}] referenced in context [{name}] is not defined in the mapping")
                    }
                },
            };
            return Err(Problem::bad("parse_exception", why).into());
        }
        Ok(())
    }
}

/// Why a field has no context of this name.
pub fn no_context(called: &str, options: &CompletionOptions) -> String {
    let known: Vec<&str> = options.contexts.iter().map(|context| context.name.as_str()).collect();
    format!("Unknown context name [{called}], must be one of [{}]", known.join(", "))
}

/// The values of a context as documents have them.
fn values_of(context: &Context, values: &Value) -> Result<Vec<String>> {
    if let ContextKind::Geo(letters) = context.kind {
        let cells = points_in(values).map(|point| cell_of(point, letters));
        return cells.map(|cell| cell.map_err(|why| unparsable("parse_exception", why))).collect();
    }
    let items = values.as_array().map_or(std::slice::from_ref(values), Vec::as_slice);
    let text = |item: &Value| match item {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Ok(java_text(item)),
        other => {
            let found = found(other);
            let why = match values.is_array() {
                true => {
                    format!("context array must have string, number or boolean values, but was [{found}]")
                }
                false => format!(
                    "contexts must be a string, number or boolean or a list of string, number or boolean, but \
                     was [{found}]"
                ),
            };
            Err(unparsable("parse_exception", why))
        }
    };
    items.iter().map(text).collect()
}

/// The cell with so many letters that one of the [`points_in`] a value lies
/// in. One that is given by its name may be larger.
fn cell_of(point: Result<&Value, &Value>, letters: usize) -> Result<String, String> {
    let point = point.map_err(|_| NOT_NUMBERS)?;
    if let Value::String(name) = point
        && point_of_geohash(name).is_ok()
    {
        return Ok(name.chars().take(letters).collect());
    }
    read_point(point, Rules::default()).map(|point| geohash(point, letters))
}

#[cfg(test)]
mod tests;
