//! `fields`: values as the source has them, in the form the mapping gives
//! them.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;

use ruskdb_common::{DOC_COUNT, Kind, MODE_FIELD, Result, glob, java_text};
use ruskdb_split::{MappedField, Scalar, base64_text, ip_text};
use serde_json::{Map, Value};

use super::columns::{ColumnAsked, Format, date_format, not_fetched, parse_date_format, show_date};
use super::document::{Held, Part};
use super::features::FeaturePlan;
use super::vectors::InObjects;
use crate::nested::inner::{each_object, rest_of};
use crate::query::Occasion;
use crate::request::{FieldAsked, StoredFields};
use crate::response::single;
use crate::service::QueryContext;

/// Which fields to take from the source, and how to write them.
#[derive(Debug, Default)]
pub(crate) struct FieldPlan {
    mapped: BTreeMap<String, Format>,
    /// Those that the source says nothing about.
    pub computed: Vec<ColumnAsked>,
    /// The same for those that are shown in nested objects, each of which
    /// gets what they are for the hit.
    pub placed: Vec<ColumnAsked>,
    /// The names of those that are shown right in here.
    here: Vec<String>,
    /// Metadata by its name, after the name it was asked for by.
    pub system: Vec<(String, String)>,
    /// What says which series a document belongs to.
    pub series: Vec<ColumnAsked>,
    /// What the mapping has the values of, with these.
    constants: BTreeMap<String, String>,
    /// Patterns for what is not mapped.
    unmapped: Vec<String>,
    features: FeaturePlan,
    /// Of vectors in nested objects. Those of documents are read from the
    /// index.
    vectors: InObjects,
    /// For the nested objects right in here.
    inside: Vec<Inside>,
}

#[derive(Debug)]
struct Inside {
    /// Where they are, in full and from here.
    path: String,
    name: String,
    level: usize,
    plan: FieldPlan,
}

/// Metadata that can be asked for like a field.
const READABLE: &[&str] = &[DOC_COUNT, "_id", "_ignored", "_index", MODE_FIELD, "_routing", "_version"];
const INTERNAL: &[&str] = &["_feature", "_field_names", "_nested_path", "_seq_no", "_source"];

impl FieldPlan {
    /// `root` is the context of the documents, and `hit` that of the hits.
    pub fn resolve(
        asked: &[FieldAsked],
        root: &QueryContext,
        hit: &QueryContext,
        occasion: &Occasion,
    ) -> Result<Self> {
        Self::at(asked, root, root, hit, occasion)
    }

    /// For what `ctx` is about.
    fn at(
        asked: &[FieldAsked],
        root: &QueryContext,
        ctx: &QueryContext,
        hit: &QueryContext,
        occasion: &Occasion,
    ) -> Result<Self> {
        let mut plan = Self { features: FeaturePlan::resolve(asked, ctx)?, ..Self::default() };
        let (builder, mapper) = (&ctx.builder, ctx.builder.mapper());
        if builder.level().is_some() {
            plan.vectors = InObjects::resolve(asked, mapper)?;
        }
        for asked in asked {
            let name = asked.name.as_str();
            if INTERNAL.contains(&name) {
                let why = format!("Cannot fetch values for internal field [{name}].");
                return Err(not_fetched(name, name, why).into());
            }
            if READABLE.contains(&name) {
                plan.system.push((name.to_string(), name.to_string()));
                continue;
            }
            let aliases = mapper.other_names();
            for (alias, whole) in
                aliases.filter(|(alias, whole)| READABLE.contains(whole) && glob(name, alias))
            {
                plan.system.push((alias.to_string(), whole.to_string()));
            }
            // Not in the source, but in a column.
            if mapper.series_column(name).is_some() {
                plan.series.push(ColumnAsked::of_series(name));
                continue;
            }
            // Values of nested objects are shown with these, wherever else they
            // are indexed.
            let own = |name: &str| root.builder.holding(name).level() == builder.level();
            // Constants are not of any object, so they are where their name is.
            let around = |name: &str| root.builder.mapper().level_around(name).map(|level| &level.path);
            let here = builder.level().map(|level| &root.builder.mapper().levels()[level].path);
            for (name, constant) in mapper.constants_called(name).filter(|(name, _)| around(name) == here) {
                if asked.format.is_some() {
                    let kind = Kind::ConstantKeyword.name();
                    let why = format!("Field [{name}] of type [{kind}] doesn't support formats.");
                    return Err(not_fetched(name, &asked.name, why).into());
                }
                if let Some(value) = constant.value() {
                    plan.constants.insert(name.to_owned(), value.to_owned());
                }
            }
            for (field, name, _) in mapper.holders(name).filter(|(_, name, _)| own(name)) {
                if field.runtime.is_some() || field.script.is_some() {
                    plan.computed.retain(|known| known.name != name);
                    plan.computed.push(ColumnAsked::made(field, Some(asked), hit, occasion)?);
                    continue;
                }
                let is_date = matches!(field.kind, Kind::Date | Kind::DateNanos | Kind::DateRange);
                let format = match &asked.format {
                    form if field.field_type.is_geometry() => {
                        let format = Format::of_shapes(form.as_deref(), name);
                        format.map_err(|why| not_fetched(name, &asked.name, why))?
                    }
                    None if is_date => Format::Date(date_format(ctx, name, field.kind)?),
                    None => Format::Plain,
                    Some(pattern) if is_date => Format::Date(parse_date_format(pattern)?),
                    Some(_) => {
                        let kind = field.kind.name();
                        let why = format!("Field [{name}] of type [{kind}] doesn't support formats.");
                        return Err(not_fetched(name, &asked.name, why).into());
                    }
                };
                // Of several requests for a field, the last one counts.
                plan.mapped.insert(name.to_string(), format);
            }
            if asked.include_unmapped {
                plan.unmapped.push(asked.name.clone());
            }
        }
        for (number, level) in root.builder.mapper().levels().iter().enumerate() {
            if level.above != builder.level() {
                continue;
            }
            let mut inner = Self::at(asked, root, &root.levels[number], hit, occasion)?;
            inner.here = inner.computed.iter().map(|column| column.name.clone()).collect();
            plan.placed.extend(inner.computed.drain(..).chain(inner.placed.drain(..)));
            if inner.reads_source() || !inner.here.is_empty() || !inner.constants.is_empty() {
                let above = level.above.map(|above| &root.builder.mapper().levels()[above].path);
                let name = above.and_then(|above| rest_of(&level.path, above)).unwrap_or(&level.path);
                let (path, name) = (level.path.to_string(), name.to_string());
                plan.inside.push(Inside { path, name, level: number, plan: inner });
            }
        }
        Ok(plan)
    }

    pub fn shows(&self, name: &str) -> bool {
        self.mapped.contains_key(name)
    }

    /// Whether the source has to be read.
    pub fn reads_source(&self) -> bool {
        let has_fields = !self.mapped.is_empty() || !self.unmapped.is_empty();
        let has_long = !self.features.is_empty() || !self.vectors.is_empty();
        has_fields || has_long || !self.inside.is_empty()
    }

    /// Whether a vector that nested objects have is taken from the source.
    pub fn takes_vector(&self, name: &str) -> bool {
        self.vectors.has(name) || self.inside.iter().any(|inside| inside.plan.takes_vector(name))
    }

    /// The fields that have the same value whatever the source says.
    pub fn constants(&self) -> impl Iterator<Item = (String, Value)> {
        self.constants.iter().map(|(name, value)| (name.clone(), vec![value.as_str()].into()))
    }

    /// The values of the fields, and those that were left out of the index.
    /// `placed` has those of [`placed`](Self::placed) by their names.
    pub fn read(
        &self,
        held: &Held<'_>,
        placed: &HashMap<String, Vec<Value>>,
        root: &QueryContext,
    ) -> (Map<String, Value>, Map<String, Value>) {
        self.read_part(Part::Whole(held), placed, root, root)
    }

    fn read_part(
        &self,
        part: Part<'_>,
        placed: &HashMap<String, Vec<Value>>,
        root: &QueryContext,
        ctx: &QueryContext,
    ) -> (Map<String, Value>, Map<String, Value>) {
        let mapper = ctx.builder.mapper();
        let (mut found, mut ignored) = (Map::new(), Map::new());
        for (name, format) in &self.mapped {
            let Some((field, _)) = mapper.holder(name) else { continue };
            let (mut values, mut left_out) = (Vec::new(), Vec::new());
            let key = mapper.keyed(name).map(|keyed| keyed.whole_name());
            let is_key = key.is_some();
            // Copies to a key are found there, but not shown.
            let own = key.as_deref().unwrap_or(&field.source);
            let copied = ctx.copied_to(&field.source).filter(|_| !is_key);
            // Of all that is stored only shapes are shown if the source has
            // been left without them.
            let stored = match part {
                Part::Whole(held) if field.kind == Kind::GeoShape => held.stored(field),
                _ => None,
            };
            let sources = std::iter::once(own).chain(copied).filter(|_| stored.is_none());
            let sourced = sources.flat_map(|source| part.given(field, source));
            for value in sourced.chain(stored.iter().flatten().copied()) {
                if field.kind == Kind::Flattened {
                    match value {
                        Value::Null => {}
                        Value::Object(object) if !is_key => match indexed(field, object) {
                            Some(object) => values.push(object),
                            None => left_out.push(value.clone()),
                        },
                        value => values.push(value.clone()),
                    }
                    continue;
                }
                // Which of its ends a range leaves out is shown, too.
                if let Some(ends) = field.reading().ends.as_deref().filter(|_| !value.is_null()) {
                    match ends.show_given(value, format.date().unwrap_or(&ends.format)) {
                        Ok(range) => values.push(range),
                        Err(_) => left_out.push(value.clone()),
                    }
                    continue;
                }
                let is_shape = field.field_type.is_geometry();
                // Sub-fields of a point have its geohash, but show what was
                // given, as do those of other shapes, which have nothing.
                let of_shape =
                    || mapper.mapped(&field.source).is_some_and(|from| from.field_type.is_geometry());
                let text = (field.sub_field && !is_shape && value.is_object() && of_shape())
                    .then(|| Value::String(java_text(value)));
                match field.taken(text.as_ref().unwrap_or(value)) {
                    // Of shapes nothing is told but what was given and read.
                    _ if is_shape && value.is_null() => {}
                    Err(_) if is_shape => {}
                    // Its values are those of fields with longer names.
                    Err(_) if value.is_object() && mapper.has_within(&field.name) => {}
                    Ok(Some(scalar)) => values.push(shown(field, scalar, format)),
                    Ok(None) => {}
                    Err(_) => left_out.push(value.clone()),
                }
            }
            if !values.is_empty() {
                found.insert(name.clone(), Value::Array(values));
            }
            if !left_out.is_empty() {
                ignored.insert(name.clone(), Value::Array(left_out));
            }
        }
        for name in &self.here {
            if let Some(values) = placed.get(name).filter(|values| !values.is_empty()) {
                found.insert(name.clone(), values.clone().into());
            }
        }
        if let Part::Object(..) = part {
            found.extend(self.constants());
        }
        self.features.read(part, ctx, &mut found);
        self.vectors.read(part, &mut found);
        if !self.unmapped.is_empty() {
            match part {
                Part::Whole(held) => {
                    for (key, value) in held.source.top() {
                        self.unmapped(key, value, ctx, &mut found);
                    }
                }
                Part::Object(at, object) => {
                    for (key, value) in object {
                        self.unmapped(&format!("{at}.{key}"), value, ctx, &mut found);
                    }
                }
            }
        }
        for inside in &self.inside {
            let mut objects = Vec::new();
            let mut read = |object: Cow<'_, Map<String, Value>>| {
                let (fields, _) = inside.plan.read_part(
                    Part::Object(&inside.path, &object),
                    placed,
                    root,
                    &root.levels[inside.level],
                );
                // By their names from there on.
                let mut named = Map::new();
                for (name, value) in fields {
                    if let Some(rest) = rest_of(&name, &inside.path) {
                        named.insert(rest.to_owned(), value);
                        continue;
                    }
                    // A shorter name that does not say in what objects it is.
                    match (found.get_mut(&name), value) {
                        (Some(Value::Array(known)), Value::Array(values)) => known.extend(values),
                        (_, value) => _ = found.insert(name, value),
                    }
                }
                if !named.is_empty() {
                    objects.push(Value::Object(named));
                }
                ControlFlow::Continue(())
            };
            let _ = match part {
                Part::Whole(held) => {
                    each_object(held.source.holding(&inside.path), &inside.path, &mut |object| read(object))
                }
                Part::Object(_, object) => each_object(object, &inside.name, &mut |object| read(object)),
            };
            if !objects.is_empty() {
                let name = match part {
                    Part::Whole(_) => inside.name.clone(),
                    Part::Object(at, _) => format!("{at}.{}", inside.name),
                };
                found.insert(name, objects.into());
            }
        }
        (found, ignored)
    }

    fn unmapped(&self, path: &str, value: &Value, ctx: &QueryContext, found: &mut Map<String, Value>) {
        match value {
            // It is there as a whole.
            _ if self.shows(path) || ctx.builder.mapper().special(path).is_some() => {}
            // These have their own.
            _ if self.inside.iter().any(|inside| rest_of(path, &inside.path).is_some()) => {}
            Value::Object(object) => {
                for (key, value) in object {
                    self.unmapped(&format!("{path}.{key}"), value, ctx, found);
                }
            }
            // What is in lists and objects comes first.
            Value::Array(items) => {
                let (nested, single): (Vec<_>, Vec<_>) =
                    items.iter().partition(|item| item.is_array() || item.is_object());
                nested.into_iter().chain(single).for_each(|item| self.unmapped(path, item, ctx, found));
            }
            Value::Null => {}
            value
                if ctx.builder.mapper().mapped(path).is_none()
                    && ctx.builder.mapper().constant(path).is_none() =>
            {
                if self.unmapped.iter().any(|pattern| glob(pattern, path))
                    && let Value::Array(values) =
                        found.entry(path).or_insert_with(|| Value::Array(Vec::new()))
                {
                    values.push(value.clone());
                }
            }
            _ => {}
        }
    }
}

/// Which of the fields that are to be stored to return, and how to write
/// them.
#[derive(Debug, Default)]
pub(crate) struct StoredPlan(BTreeMap<String, Format>);

impl StoredPlan {
    pub fn resolve(asked: Option<&StoredFields>, ctx: &QueryContext) -> Result<Self> {
        let Some(StoredFields::Named { names, .. }) = asked else { return Ok(Self::default()) };
        let mut fields = BTreeMap::new();
        let matching = names.iter().flat_map(|name| ctx.builder.mapper().holders(name));
        for (field, name, _) in matching.filter(|(field, ..)| field.stored) {
            let format = match field.kind {
                Kind::Date | Kind::DateNanos => Format::Date(date_format(ctx, name, field.kind)?),
                _ => Format::Plain,
            };
            fields.insert(name.to_owned(), format);
        }
        Ok(Self(fields))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn shows(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// The values of the fields, as far as `found` does not have them yet.
    pub fn read(&self, held: &Held<'_>, ctx: &QueryContext, found: &mut Map<String, Value>) {
        for (name, format) in &self.0 {
            let field = ctx.builder.mapper().mapped(name);
            let Some(field) = field.filter(|_| !found.contains_key(name)) else { continue };
            let given = held.stored(field).unwrap_or_else(|| {
                let sources = std::iter::once(field.source.as_str()).chain(ctx.copied_to(&field.source));
                sources.flat_map(|source| held.source.given(field, source)).collect()
            });
            if let Some(ends) = field.reading().ends.as_deref() {
                let shown = given.into_iter().filter_map(|value| ends.show_stored(value).ok());
                let shown: Vec<Value> = shown.map(Value::from).collect();
                if !shown.is_empty() {
                    found.insert(name.clone(), shown.into());
                }
                continue;
            }
            let values: Vec<Value> = as_stored(field, given, format);
            if !values.is_empty() {
                found.insert(name.clone(), values.into());
            }
        }
    }
}

/// The object of a flattened field without what was left out of the index
/// right under its keys. `None` if nothing else is there.
fn indexed(field: &MappedField, object: &Map<String, Value>) -> Option<Value> {
    let is_kept = |value: &Value| !value.is_string() || field.taken(value).is_ok();
    let mut found = Map::new();
    for (key, value) in object {
        let value = match value {
            Value::Array(items) => {
                let mut items: Vec<Value> = items.iter().filter(|item| is_kept(item)).cloned().collect();
                if items.len() > 1 { Value::Array(items) } else { items.pop().unwrap_or_default() }
            }
            value if is_kept(value) => value.clone(),
            _ => Value::Null,
        };
        if !value.is_null() {
            found.insert(key.clone(), value);
        }
    }
    (!found.is_empty()).then(|| found.into())
}

fn as_stored(field: &MappedField, given: Vec<&Value>, format: &Format) -> Vec<Value> {
    let taken = given.into_iter().filter_map(|value| field.taken(value).ok().flatten());
    let shown = taken.map(|scalar| match scalar {
        // Clients expect these as text, as they may not fit.
        Scalar::UnsignedLong(n) => n.to_string().into(),
        scalar => shown(field, scalar, format),
    });
    shown.collect()
}

/// What is stored of one field, for scripts.
pub(crate) fn stored_values(field: &MappedField, held: &Held<'_>) -> Vec<Value> {
    let format = match field.kind {
        Kind::DateNanos => parse_date_format("strict_date_optional_time_nanos"),
        Kind::Date => parse_date_format("strict_date_optional_time"),
        _ => return as_stored(field, given(field, held), &Format::Plain),
    };
    format.map(|format| as_stored(field, given(field, held), &Format::Date(format))).unwrap_or_default()
}

fn given<'a>(field: &MappedField, held: &'a Held<'_>) -> Vec<&'a Value> {
    held.stored(field).unwrap_or_else(|| held.source.given(field, &field.source))
}

fn shown(field: &MappedField, scalar: Scalar, format: &Format) -> Value {
    match scalar {
        Scalar::Text(text) => text.into(),
        Scalar::Long(n) => n.into(),
        Scalar::UnsignedLong(n) => n.into(),
        Scalar::Double(n) if matches!(field.kind, Kind::Float | Kind::HalfFloat) => single(n as f32),
        Scalar::Double(n) => n.into(),
        Scalar::Boolean(b) => b.into(),
        Scalar::Date(nanos) => show_date(nanos, format),
        Scalar::Ip(ip) => ip_text(ip).into(),
        Scalar::Binary(bytes) => base64_text(&bytes).into(),
        Scalar::Range(span) => format.show_span(span),
        Scalar::Point(point) => format.show_point(point),
        Scalar::Place(place) => format.show_place(place),
        Scalar::Shape(shape) => format.show_shape(&shape),
    }
}
