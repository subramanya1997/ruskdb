//! `fields`: values as the source has them, in the form the mapping gives
//! them.

use std::collections::BTreeMap;

use ruskdb_common::{DOC_COUNT, Kind, MODE_FIELD, Problem, Result, glob};
use ruskdb_geo::Point;
use ruskdb_split::{MappedField, Scalar, base64_text, ip_text};
use serde_json::{Map, Value, json};

use super::columns::{ColumnAsked, Format, date_format, parse_date_format, point_text, show_date};
use super::document::Held;
use super::features::FeaturePlan;
use crate::aggs::java_double;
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
    /// Metadata, by name.
    pub system: Vec<String>,
    /// What says which series a document belongs to, and what is the same for
    /// all documents.
    pub series: Vec<ColumnAsked>,
    /// Patterns for what is not mapped.
    unmapped: Vec<String>,
    features: FeaturePlan,
}

/// Metadata that can be asked for like a field.
const READABLE: &[&str] = &[DOC_COUNT, "_id", "_ignored", "_index", MODE_FIELD, "_routing", "_version"];
const INTERNAL: &[&str] = &["_field_names", "_primary_term", "_seq_no", "_source"];

impl FieldPlan {
    pub fn resolve(asked: &[FieldAsked], ctx: &QueryContext, occasion: &Occasion) -> Result<Self> {
        let mut plan = Self { features: FeaturePlan::resolve(asked, ctx)?, ..Self::default() };
        let fails = |name: &str, why: String| {
            let cause = Problem::bad("illegal_argument_exception", why.clone());
            Problem::bad("illegal_argument_exception", format!("error fetching [{name}]: {why}"))
                .because(cause)
        };
        for asked in asked {
            let name = asked.name.as_str();
            if INTERNAL.contains(&name) {
                let why = format!("Cannot fetch values for internal field [{name}].");
                return Err(fails(name, why).into());
            }
            if READABLE.contains(&name) {
                plan.system.push(name.to_string());
                continue;
            }
            // Not in the source, but in a column.
            if ctx.builder.mapper().series_column(name).is_some() {
                plan.series.push(ColumnAsked::of_series(name));
                continue;
            }
            for (name, constant) in ctx.builder.mapper().constants_called(name) {
                if asked.format.is_some() {
                    let kind = Kind::ConstantKeyword.name();
                    let why = format!("Field [{name}] of type [{kind}] doesn't support formats.");
                    return Err(fails(&asked.name, why).into());
                }
                if let Some(value) = constant.value().filter(|_| !plan.has_series(name)) {
                    plan.series.push(ColumnAsked::of_same(name, value));
                }
            }
            for (field, name, _) in ctx.builder.mapper().holders(name) {
                if field.runtime.is_some() || field.script.is_some() {
                    plan.computed.retain(|known| known.name != name);
                    let format = asked.format.as_deref();
                    plan.computed.push(ColumnAsked::made(field, format, ctx, occasion)?);
                    continue;
                }
                let is_date = matches!(field.kind, Kind::Date | Kind::DateNanos | Kind::DateRange);
                let is_point = field.kind == Kind::GeoPoint;
                let format = match &asked.format {
                    None if is_date => Format::Date(date_format(ctx, name, field.kind)?),
                    None => Format::Plain,
                    Some(pattern) if is_date => Format::Date(parse_date_format(pattern)?),
                    Some(form) if is_point => match form.as_str() {
                        "geojson" => Format::Plain,
                        "wkt" => Format::Wkt,
                        form if form.starts_with("mvt") => {
                            let why = format!("the format [mvt] of the field [{name}] is not supported yet");
                            return Err(fails(&asked.name, why).into());
                        }
                        _ => {
                            let why = format!("Unrecognized geometry format [{form}].");
                            return Err(fails(&asked.name, why).into());
                        }
                    },
                    Some(_) => {
                        let kind = field.kind.name();
                        let why = format!("Field [{name}] of type [{kind}] doesn't support formats.");
                        return Err(fails(&asked.name, why).into());
                    }
                };
                // Of several requests for a field, the last one counts.
                plan.mapped.insert(name.to_string(), format);
            }
            if asked.include_unmapped {
                plan.unmapped.push(asked.name.clone());
            }
        }
        Ok(plan)
    }

    fn has_series(&self, name: &str) -> bool {
        self.series.iter().any(|asked| asked.name == name)
    }

    pub fn shows(&self, name: &str) -> bool {
        self.mapped.contains_key(name)
    }

    /// Whether the source has to be read.
    pub fn reads_source(&self) -> bool {
        !self.mapped.is_empty() || !self.unmapped.is_empty() || !self.features.is_empty()
    }

    /// The values of the fields, and those that were left out of the index.
    pub fn read(&self, held: &Held<'_>, ctx: &QueryContext) -> (Map<String, Value>, Map<String, Value>) {
        let mapper = ctx.builder.mapper();
        let (mut found, mut ignored) = (Map::new(), Map::new());
        for (name, format) in &self.mapped {
            let Some((field, _)) = mapper.holder(name) else { continue };
            let (mut values, mut left_out) = (Vec::new(), Vec::new());
            let key = mapper.keyed(name).map(|keyed| keyed.whole_name());
            let is_key = key.is_some();
            // Copies to a key are found there, but not shown.
            let own = key.as_deref().unwrap_or(&field.source);
            let copied = ctx.copied_to(&field.name).filter(|_| !is_key);
            let sources = std::iter::once(own).chain(copied);
            for value in sources.flat_map(|source| held.source.given(field, source)) {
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
                let is_point = field.kind == Kind::GeoPoint;
                match field.taken(value) {
                    // Of points nothing is told but what was given and read.
                    _ if is_point && value.is_null() => {}
                    Err(_) if is_point => {}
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
        self.features.read(held, ctx, &mut found);
        if !self.unmapped.is_empty() {
            for (key, value) in held.source.top() {
                self.unmapped(key, value, ctx, &mut found);
            }
        }
        (found, ignored)
    }

    fn unmapped(&self, path: &str, value: &Value, ctx: &QueryContext, found: &mut Map<String, Value>) {
        match value {
            // It is there as a whole.
            _ if self.shows(path) || ctx.builder.mapper().special(path).is_some() => {}
            Value::Object(object) => {
                for (key, value) in object {
                    self.unmapped(&format!("{path}.{key}"), value, ctx, found);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.unmapped(path, item, ctx, found)),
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
                let sources = std::iter::once(field.source.as_str()).chain(ctx.copied_to(&field.name));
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
        Scalar::Point(point) => point_text(point).into(),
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
        Scalar::Point(Point { lat, lon }) => match format {
            Format::Wkt => format!("POINT ({} {})", java_double(lon), java_double(lat)).into(),
            _ => json!({ "type": "Point", "coordinates": [lon, lat] }),
        },
    }
}
