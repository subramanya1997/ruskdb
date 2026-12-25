//! The vectors of the documents of a page.

use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{Error, Kind, Problem, Result, glob};
use ruskdb_split::VectorField;
use ruskdb_vector::Numbers;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use tantivy::{DocId, Searcher, SegmentReader};

use super::columns::Opened;
use crate::request::{FieldAsked, SearchRequest, SourceFilter};
use crate::response::single;
use crate::service::QueryContext;

/// Indexes leave vectors out of what they return as the source, unless they
/// are set up not to or a request says otherwise.
const LEAVES_OUT: &str = "mapping.exclude_source_vectors";

/// Whether a field holds what is too long to be returned without having been
/// asked for.
pub(crate) fn is_long(kind: Kind) -> bool {
    matches!(kind, Kind::DenseVector) || matches!(kind.name(), "sparse_vector" | "rank_features")
}

/// Which vectors to return, and how.
#[derive(Debug, Default)]
pub(crate) struct VectorPlan {
    asked: Vec<Asked>,
    /// Those that a source may have as text and that are shown as numbers.
    spelled_out: Vec<VectorField>,
}

#[derive(Debug)]
struct Asked {
    name: Arc<str>,
    /// As the one value of a field, or its numbers as the values.
    whole: bool,
    binary: bool,
}

impl VectorPlan {
    /// The plan, and what is to be returned of the source.
    pub fn resolve(request: &SearchRequest, ctx: &QueryContext) -> Result<(Self, Option<SourceFilter>)> {
        let filter = request.source_filter.clone();
        let mut plan = Self::default();
        let mapper = ctx.builder.mapper();
        for (list, whole) in [(&request.fields, false), (&request.docvalue_fields, true)] {
            for asked in list {
                let named = mapper.vectors().iter().filter(|field| glob(&asked.name, &field.name));
                for field in named {
                    plan.asked.push(Asked {
                        name: field.name.clone(),
                        whole,
                        binary: is_binary(asked, field)?,
                    });
                }
            }
        }
        if ctx.long_fields.is_empty() {
            return Ok((plan, filter.filter(SourceFilter::chooses)));
        }
        let mut filter = filter.unwrap_or_default();
        let as_written = ctx.config.settings.contains_key(LEAVES_OUT) && !ctx.config.is_set(LEAVES_OUT);
        // Naming a field, by a pattern too, is asking for it.
        let named = !filter.includes.is_empty();
        if !named && filter.exclude_vectors.unwrap_or(!as_written) {
            filter.excludes.extend(ctx.long_fields.iter().cloned());
        } else if !as_written {
            plan.spelled_out = mapper.vectors().to_vec();
        }
        Ok((plan, Some(filter).filter(SourceFilter::chooses)))
    }

    /// Adds the vectors a document has to the fields of a hit.
    pub fn read(
        &self,
        searcher: &Searcher,
        segment: &SegmentReader,
        doc: DocId,
        opened: &mut Opened,
        fields: &mut Map<String, Value>,
    ) -> Result<()> {
        for Asked { name, whole, binary } in &self.asked {
            let Some(numbers) = opened.vector(searcher, segment, name, doc)? else { continue };
            let values = match (binary, whole) {
                (true, _) => vec![ruskdb_vector::encode(&numbers).into()],
                (false, true) => vec![shown(&numbers).into()],
                (false, false) => shown(&numbers),
            };
            fields.insert(name.to_string(), values.into());
        }
        Ok(())
    }

    /// The source with vectors in it that are written as text shown as the
    /// numbers they are.
    pub fn spell_out(&self, source: Box<RawValue>) -> Result<Box<RawValue>> {
        if self.spelled_out.is_empty() {
            return Ok(source);
        }
        let mut fields: BTreeMap<String, &RawValue> =
            serde_json::from_str(source.get()).map_err(Error::internal)?;
        let mut changed: Vec<(String, Box<RawValue>)> = Vec::new();
        for (key, raw) in &fields {
            let inside = |field: &&VectorField| {
                field
                    .name
                    .strip_prefix(key.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            };
            let here: Vec<&VectorField> = self.spelled_out.iter().filter(inside).collect();
            if here.is_empty() || !raw.get().contains('"') {
                continue;
            }
            let mut value: Value = serde_json::from_str(raw.get()).map_err(Error::internal)?;
            let spelled = here.iter().filter(|field| {
                let path = field.name[key.len()..].trim_start_matches('.');
                let Some(Value::String(text)) = at(&mut value, path) else { return false };
                let numbers = ruskdb_vector::decode(text, field.vector.element, field.vector.dims);
                let Ok(numbers) = numbers else { return false };
                let Some(place) = at(&mut value, path) else { return false };
                *place = shown(&numbers).into();
                true
            });
            if spelled.count() > 0 {
                changed
                    .push((key.clone(), serde_json::value::to_raw_value(&value).map_err(Error::internal)?));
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
