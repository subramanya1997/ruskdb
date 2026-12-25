//! The vectors of the documents of a page.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{Error, Kind, Problem, Result};
use ruskdb_split::{DocMapper, LeftOut, VectorField, returns_as_written};
use ruskdb_vector::Numbers;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use tantivy::{DocId, Searcher, SegmentReader, TantivyDocument};

use super::columns::Opened;
use super::features::as_kept;
use crate::request::{FieldAsked, SearchRequest, SourceFilter};
use crate::response::single;
use crate::service::QueryContext;

/// Whether a field holds what is too long to be returned without having been
/// asked for.
pub(crate) fn is_long(kind: Kind) -> bool {
    matches!(kind, Kind::DenseVector | Kind::SparseVector)
}

/// Which vectors to return, and how.
#[derive(Debug, Default)]
pub(crate) struct VectorPlan {
    asked: Vec<Asked>,
    /// Those that a source may have as text and that are shown as numbers.
    spelled_out: Vec<Spelled>,
    /// Those to be shown as part of the source although it lacks them.
    put_back: Vec<LeftOut>,
}

#[derive(Debug)]
enum Spelled {
    Dense(VectorField),
    Sparse(Arc<str>),
}

impl Spelled {
    fn name(&self) -> &str {
        match self {
            Self::Dense(field) => &field.name,
            Self::Sparse(name) => name,
        }
    }

    /// Writes a value the way its field has it. Tells whether it was written
    /// another way.
    fn write(&self, value: &mut Value) -> bool {
        match self {
            Self::Dense(field) => in_numbers(value, field),
            Self::Sparse(_) => {
                let kept = match &*value {
                    Value::Array(items) => as_kept(&items.iter().collect::<Vec<_>>()),
                    one => as_kept(&[one]),
                };
                let Some(kept) = kept.filter(|kept| kept != value) else { return false };
                *value = kept;
                true
            }
        }
    }
}

#[derive(Debug)]
struct Asked {
    /// What it was asked for by.
    name: String,
    field: VectorField,
    /// As the one value of a field, or its numbers as the values.
    whole: bool,
    binary: bool,
    /// The other vectors to be shown that are copied to this one. A mapping
    /// can only say so once the documents are there.
    copied: Vec<Arc<str>>,
}

impl VectorPlan {
    /// The plan, and what is to be returned of the source.
    pub fn resolve(request: &SearchRequest, ctx: &QueryContext) -> Result<(Self, Option<SourceFilter>)> {
        let filter = request.source_filter.clone();
        let mut plan = Self::default();
        let mapper = ctx.builder.mapper();
        for (list, whole) in [(&request.fields, false), (&request.docvalue_fields, true)] {
            for asked in list {
                for (name, field) in mapper.vectors_called(&asked.name) {
                    plan.asked.push(Asked {
                        name: name.to_string(),
                        field: field.clone(),
                        whole,
                        binary: is_binary(asked, field)?,
                        copied: Vec::new(),
                    });
                }
            }
        }
        if ctx.long_fields.is_empty() {
            return Ok((plan, filter.filter(SourceFilter::chooses)));
        }
        let mut filter = filter.unwrap_or_default();
        let as_written = returns_as_written(&ctx.config);
        // Naming a field, by a pattern too, is asking for it.
        let named = !filter.includes.is_empty();
        if !named && filter.exclude_vectors.unwrap_or(!as_written) {
            filter.excludes.extend(ctx.long_fields.iter().cloned());
        } else if !as_written {
            let sparse = mapper.given_features().iter().filter(|field| is_long(field.options.kind));
            let sparse = sparse.map(|field| Spelled::Sparse(field.name.clone()));
            let dense = mapper.given_vectors().iter().cloned().map(Spelled::Dense);
            plan.spelled_out = dense.chain(sparse).collect();
            if request.returns_source() {
                let shown = mapper.left_out().iter().filter(|field| !filter.drops(&field.name));
                plan.put_back = shown.cloned().collect();
            }
        }
        plan.add_copied(ctx, |name| request.returns_source() && !filter.drops(name));
        Ok((plan, Some(filter).filter(SourceFilter::chooses)))
    }

    /// `in_source` says whether the source that is returned has a vector.
    fn add_copied(&mut self, ctx: &QueryContext, in_source: impl Fn(&str) -> bool) {
        let mapper = ctx.builder.mapper();
        let is_shown = |name: &str| {
            in_source(name) || self.asked.iter().any(|asked| !asked.whole && *asked.field.name == *name)
        };
        let copied = |asked: &Asked| -> Vec<Arc<str>> {
            let sources = ctx.copied_to(&asked.field.name).filter(|_| !asked.whole);
            let sources = sources.filter(|name| is_shown(name)).filter_map(|name| mapper.vector(name));
            sources.map(|field| field.name.clone()).collect()
        };
        let all: Vec<_> = self.asked.iter().map(copied).collect();
        for (asked, copied) in self.asked.iter_mut().zip(all) {
            asked.copied = copied;
        }
    }

    /// Adds the vectors a document has to the fields of a hit. A field has
    /// one, its own if there is one, and `left_out` gets the others.
    pub fn read(
        &self,
        searcher: &Searcher,
        segment: &SegmentReader,
        doc: DocId,
        opened: &mut Opened,
        fields: &mut Map<String, Value>,
        left_out: &mut Map<String, Value>,
    ) -> Result<()> {
        for Asked { name, field, whole, binary, copied } in &self.asked {
            let mut found = opened.vector(searcher, segment, &field.name, doc)?;
            let mut others = Vec::new();
            for copied in copied {
                let Some(numbers) = opened.vector(searcher, segment, copied, doc)? else { continue };
                match as_numbers_of(field, &numbers) {
                    Some(numbers) if found.is_none() => found = Some(numbers),
                    _ => others.push(Value::from(shown(&numbers))),
                }
            }
            if !others.is_empty() {
                left_out.insert(name.clone(), others.into());
            }
            let Some(numbers) = found else { continue };
            let values = match (binary, whole) {
                (true, _) => vec![ruskdb_vector::encode(&numbers).into()],
                (false, true) => vec![shown(&numbers).into()],
                (false, false) => shown(&numbers),
            };
            fields.insert(name.clone(), values.into());
        }
        Ok(())
    }

    /// The source of a document with those of its vectors that it lacks and
    /// that are to be shown.
    pub fn put_back<'a>(
        &self,
        mapper: &DocMapper,
        stored: &'a TantivyDocument,
        vector: impl FnMut(&str) -> Result<Option<Numbers>>,
    ) -> Result<Option<Cow<'a, str>>> {
        let source = mapper.source_of(stored);
        let whole = |source| mapper.put_back(source, mapper.held_apart(stored), &self.put_back, vector);
        source.map(whole).transpose()
    }

    /// The source with its vectors shown as the numbers they are: those that
    /// are written as text, and those that only happen to be whole. Whoever
    /// writes them somewhere else would get another kind of field.
    pub fn spell_out(&self, source: Box<RawValue>) -> Result<Box<RawValue>> {
        if self.spelled_out.is_empty() {
            return Ok(source);
        }
        let mut fields: BTreeMap<String, &RawValue> =
            serde_json::from_str(source.get()).map_err(Error::internal)?;
        let mut changed: Vec<(String, Box<RawValue>)> = Vec::new();
        for (key, raw) in &fields {
            let inside = |field: &&Spelled| {
                let rest = field.name().strip_prefix(key.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            };
            let here: Vec<&Spelled> = self.spelled_out.iter().filter(inside).collect();
            if here.is_empty() {
                continue;
            }
            let mut value: Value = serde_json::from_str(raw.get()).map_err(Error::internal)?;
            let spelled = here.iter().filter(|field| {
                let path = field.name()[key.len()..].trim_start_matches('.');
                at(&mut value, path).is_some_and(|vector| field.write(vector))
            });
            if spelled.count() > 0 {
                let value = serde_json::value::to_raw_value(&value).map_err(Error::internal)?;
                changed.push((key.clone(), value));
            }
        }
        if changed.is_empty() {
            return Ok(source);
        }
        for (key, value) in &changed {
            fields.insert(key.clone(), value);
        }
        serde_json::value::to_raw_value(&fields).map_err(Error::internal)
    }
}

/// Writes a vector as numbers of the kind its field has. Tells whether it was
/// written another way.
fn in_numbers(vector: &mut Value, field: &VectorField) -> bool {
    let element = field.vector.element;
    match vector {
        Value::String(text) => match ruskdb_vector::decode(text, element, field.vector.dims) {
            Ok(numbers) => {
                *vector = shown(&numbers).into();
                true
            }
            Err(_) => false,
        },
        Value::Array(items) if element.is_float() => {
            let whole = items.iter_mut().filter(|item| item.is_i64() || item.is_u64());
            let changed = whole.map(|item| *item = item.as_f64().into()).count();
            changed > 0
        }
        _ => false,
    }
}

/// The value at a path within another.
fn at<'a>(value: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    if path.is_empty() {
        return Some(value);
    }
    let object = value.as_object_mut()?;
    let dots = path.match_indices('.').map(|(dot, _)| dot).chain([path.len()]);
    let end = dots.into_iter().find(|end| object.contains_key(&path[..*end]))?;
    at(object.get_mut(&path[..end])?, path[end..].trim_start_matches('.'))
}

/// The numbers of another vector as this field has them, if it can.
fn as_numbers_of(field: &VectorField, numbers: &Numbers) -> Option<Numbers> {
    match (numbers, field.vector.element.is_float()) {
        (Numbers::Bytes(bytes), true) => Some(Numbers::Floats(bytes.iter().map(|n| f32::from(*n)).collect())),
        (Numbers::Floats(_), false) => None,
        _ => Some(numbers.clone()),
    }
}

fn shown(numbers: &Numbers) -> Vec<Value> {
    match numbers {
        Numbers::Floats(floats) => floats.iter().map(|n| single(*n)).collect(),
        Numbers::Bytes(bytes) => bytes.iter().map(|n| Value::from(*n)).collect(),
    }
}

fn is_binary(asked: &FieldAsked, field: &VectorField) -> Result<bool> {
    match asked.format.as_deref() {
        None | Some("array") => Ok(false),
        Some("binary") => Ok(true),
        Some(other) => {
            let reason = format!(
                "Field [{}] of type [dense_vector] doesn't support format [{other}]. Supported formats are [array, \
                 binary].",
                field.name
            );
            Err(Problem::bad("illegal_argument_exception", reason).into())
        }
    }
}
