//! The vectors of the documents of a page.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{Error, Kind, Problem, Result};
use ruskdb_split::{DocMapper, LeftOut, VectorField, returns_as_written};
use ruskdb_vector::Numbers;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use tantivy::{DocId, Searcher, SegmentReader};

use super::columns::Opened;
use super::document::Part;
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
        let mut plan = Self::default();
        let mapper = ctx.builder.mapper();
        // Of nested objects these are shown among the other fields.
        let is_nested = ctx.builder.level().is_some();
        let filter = request.source_filter.clone();
        let filter = filter.map(|filter| SourceFilter { across: is_nested, ..filter });
        let lists = [(&request.fields, false), (&request.docvalue_fields, true)];
        for (list, whole) in lists.into_iter().filter(|(_, whole)| *whole || !is_nested) {
            plan.asked.extend(named_in(list, mapper)?.into_iter().map(|(name, field, binary)| Asked {
                name: name.into(),
                field: field.clone(),
                whole,
                binary,
                copied: Vec::new(),
            }));
        }
        if ctx.long_fields.is_empty() {
            return Ok((plan, filter.filter(SourceFilter::chooses)));
        }
        let mut filter = filter.unwrap_or_default();
        let as_written = returns_as_written(&ctx.config);
        // Naming a field, by a pattern too, is asking for it.
        let named = !filter.includes.is_empty();
        if !as_written && !filter.across {
            let wide = SourceFilter { across: true, ..filter.clone() };
            let is_shown = named && ctx.long_fields.iter().any(|name| wide.shows(name));
            filter.across = is_shown || filter.exclude_vectors == Some(false);
        }
        if !named && filter.exclude_vectors.unwrap_or(!as_written) {
            filter.without.extend(ctx.long_fields.iter().cloned());
        } else if !as_written {
            for mapper in ctx.builder.each().map(|builder| builder.mapper()) {
                let sparse = mapper.given_features().iter().filter(|field| is_long(field.options.kind));
                let sparse = sparse.map(|field| Spelled::Sparse(field.name.clone()));
                let dense = mapper.given_vectors().iter().cloned().map(Spelled::Dense);
                plan.spelled_out.extend(dense.chain(sparse));
            }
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
        source: Cow<'a, str>,
        apart: Option<&str>,
        vector: impl FnMut(&str) -> Result<Option<Numbers>>,
    ) -> Result<Cow<'a, str>> {
        if self.put_back.is_empty() {
            return Ok(source);
        }
        let whole = mapper.put_back(&source, apart, &self.put_back, vector)?.into_owned();
        Ok(whole.into())
    }

    /// Whether `fields` asks for any.
    pub fn is_asked(&self) -> bool {
        self.asked.iter().any(|asked| !asked.whole)
    }

    pub fn spells_out(&self) -> bool {
        !self.spelled_out.is_empty()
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
            let mut is_changed = false;
            for field in here {
                let path = field.name()[key.len()..].trim_start_matches('.');
                each_at(&mut value, path, &mut |vector| is_changed |= field.write(vector));
            }
            if is_changed {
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

/// What a list calls the fields of vectors in it, which these are, and whether
/// they are to be shown as text.
fn named_in<'m>(
    list: &'m [FieldAsked],
    mapper: &'m DocMapper,
) -> Result<Vec<(&'m str, &'m VectorField, bool)>> {
    let named = list.iter().flat_map(|asked| {
        let called = mapper.vectors_called(&asked.name);
        called.map(move |(name, field)| Ok((name, field, is_binary(asked, field)?)))
    });
    named.collect()
}

/// The vectors that `fields` shows for each of the nested objects in a hit,
/// which are taken from these.
#[derive(Debug, Default)]
pub(super) struct InObjects(Vec<(Box<str>, VectorField, bool)>);

impl InObjects {
    pub fn resolve(asked: &[FieldAsked], mapper: &DocMapper) -> Result<Self> {
        let named = named_in(asked, mapper)?.into_iter();
        Ok(Self(named.map(|(name, field, binary)| (name.into(), field.clone(), binary)).collect()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(_, field, _)| *field.name == *name)
    }

    pub fn read(&self, part: Part<'_>, found: &mut Map<String, Value>) {
        for (name, field, binary) in &self.0 {
            let given: Vec<Value> = part.values(&field.name).into_iter().cloned().collect();
            let vector = match &given[..] {
                [] => continue,
                [text @ Value::String(_)] => text.clone(),
                _ => given.into(),
            };
            let Some(numbers) = field.numbers(&vector) else { continue };
            let values = if *binary { vec![ruskdb_vector::encode(&numbers).into()] } else { shown(&numbers) };
            found.insert(name.to_string(), values.into());
        }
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

/// Calls `with` for what is at a path within a value, in each of the objects
/// of a list.
fn each_at(value: &mut Value, path: &str, with: &mut dyn FnMut(&mut Value)) {
    match value {
        value if path.is_empty() => with(value),
        Value::Array(items) => items.iter_mut().for_each(|item| each_at(item, path, with)),
        Value::Object(object) => {
            for end in path.match_indices('.').map(|(dot, _)| dot).chain([path.len()]) {
                if let Some(value) = object.get_mut(&path[..end]) {
                    each_at(value, path[end..].trim_start_matches('.'), with);
                }
            }
        }
        _ => {}
    }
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
