//! The `sort` section and `search_after`.

use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_geo::{NOT_NUMBERS, is_point_list, points_in};
use ruskdb_script::Asked;
use serde_json::{Map, Value};

use super::SearchRequest;
use super::options::script;
use super::order::members;
use super::parse::{parsing, token, unknown_key, x_content};
use crate::geo::{Beyond, Distance, around, asked_point, invalid, is_plane, no_point, off_the_earth, unit};
use crate::query::on_shard;

/// Keys one search may sort by.
const MAX_KEYS: usize = 64;

/// Places that a sort by distance may measure from. Each document is
/// measured from all of them.
const MAX_ORIGINS: usize = 100;

/// Which of several values of a document counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Min,
    Max,
    Sum,
    Avg,
    Median,
}

/// Where documents without a value go.
#[derive(Debug, Clone, PartialEq)]
pub enum Missing {
    Last,
    First,
    /// To where they would be with this value.
    Value(Value),
}

/// What to turn numbers into before comparing them, for a field that has
/// different types in different indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericType {
    Long,
    Double,
    Date,
    DateNanos,
}

/// What the result of a script is sorted as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    Number,
    Text,
    /// Software versions: 1.9 comes before 1.10.
    Version,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortScript {
    pub kind: ScriptKind,
    pub script: Asked,
}

/// Sorts by how far away the points of the field are.
#[derive(Debug, Clone, PartialEq)]
pub struct SortDistance {
    pub distance: Distance,
    /// Whether all documents are equally far if there is no such field.
    pub ignores_unmapped: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    /// A field, `_score`, or `_doc` and `_shard_doc` for the order in which
    /// documents are held.
    pub field: String,
    pub descending: bool,
    pub missing: Missing,
    /// `None` takes the value that comes first in the order asked for.
    pub mode: Option<Mode>,
    pub unmapped_type: Option<String>,
    pub numeric_type: Option<NumericType>,
    /// How dates are written.
    pub format: Option<String>,
    /// Makes the values, instead of a field.
    pub script: Option<SortScript>,
    pub distance: Option<SortDistance>,
    /// Which nested objects the values are of.
    pub nested: Option<Box<NestedSort>>,
}

/// Nested objects to sort by. Those at the innermost path count.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedSort {
    pub path: String,
    pub filter: Option<Value>,
    /// How many objects of a document count at most.
    pub max_children: Option<i64>,
    pub nested: Option<Box<NestedSort>>,
}

impl NestedSort {
    /// Without a path there is nothing to sort by, which is no error.
    fn from_json(value: &Value) -> Result<Self> {
        let malformed = |why: String| Error::from(Problem::bad("illegal_argument_exception", why));
        let Value::Object(options) = value else {
            return Err(malformed("malformed nested sort format, must start with an object".into()));
        };
        let mut sort = Self { path: String::new(), filter: None, max_children: None, nested: None };
        for (option, value) in options {
            match (option.as_str(), value) {
                ("path", Value::String(_) | Value::Number(_) | Value::Bool(_)) => {
                    sort.path = java_text(value);
                }
                ("filter", Value::Object(_)) => sort.filter = Some(value.clone()),
                ("max_children", value) if whole(value).is_some() => sort.max_children = whole(value),
                ("nested", Value::Object(_)) => sort.nested = Some(Box::new(Self::from_json(value)?)),
                _ => {
                    let reason = format!("malformed nested sort format, unknown field name [{option}]");
                    return Err(malformed(reason));
                }
            }
        }
        Ok(sort)
    }

    /// This one and those in it.
    pub fn each(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |sort| sort.nested.as_deref())
    }
}

fn whole(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

impl SortKey {
    pub fn by(field: impl Into<String>, descending: bool) -> Self {
        Self {
            field: field.into(),
            descending,
            missing: Missing::Last,
            mode: None,
            unmapped_type: None,
            numeric_type: None,
            format: None,
            script: None,
            nested: None,
            distance: None,
        }
    }

    /// Elasticsearch's defaults: the best score first, the lowest value first.
    fn plain(field: &str) -> Self {
        Self::by(field, field == "_score")
    }

    fn is_score(&self) -> bool {
        self.field == "_score"
    }

    fn from_json(field: &str, spec: &Value) -> Result<Self> {
        if let ("_script", Value::Object(options)) = (field, spec) {
            return Self::by_script(options);
        }
        if let ("_geo_distance" | "_geoDistance", Value::Object(options)) = (field, spec) {
            return Self::by_distance(options);
        }
        let mut key = Self::plain(field);
        match spec {
            Value::String(order) => key.descending = descending(order)?,
            Value::Object(options) => key.read(options)?,
            other => return Err(unknown_key(field, other)),
        }
        Ok(key)
    }

    fn by_script(options: &Map<String, Value>) -> Result<Self> {
        let failed = |option: &str, why: Problem| -> Error {
            let reason = format!("[_script] failed to parse field [{option}]");
            Problem::bad("x_content_parse_exception", reason).because(why).into()
        };
        let mut key = Self::plain("_script");
        let (mut kind, mut asked) = (None, None);
        for (option, value) in options {
            let text = || {
                value.as_str().ok_or_else(|| {
                    let found = token(value);
                    x_content(format!("[_script] {option} doesn't support values of type: {found}"))
                })
            };
            let bad = |reason: String| failed(option, Problem::bad("illegal_argument_exception", reason));
            match option.as_str() {
                "type" => {
                    kind = Some(match text()?.to_ascii_lowercase().as_str() {
                        "number" => ScriptKind::Number,
                        "string" => ScriptKind::Text,
                        "version" => ScriptKind::Version,
                        _ => return Err(bad(format!("Unknown ScriptSortType [{}]", text()?))),
                    });
                }
                "script" => asked = Some(script(value)?),
                "order" => {
                    let order = text()?;
                    key.descending = descending(order).map_err(|_| {
                        let name = order.to_ascii_uppercase();
                        bad(format!("No enum constant org.elasticsearch.search.sort.SortOrder.{name}"))
                    })?;
                }
                "mode" => key.mode = Some(mode(text()?).map_err(|why| failed(option, why))?),
                "nested" => {
                    key.nested =
                        Some(Box::new(NestedSort::from_json(value).map_err(|why| in_field(option, why))?));
                }
                _ => return Err(x_content(format!("[_script] unknown field [{option}]"))),
            }
        }
        let required = |option: &str| Error::invalid(format!("Required [{option}]"));
        let (kind, asked) = match (kind, asked) {
            (Some(kind), Some(asked)) => (kind, asked),
            (None, Some(_)) => return Err(required("type")),
            (Some(_), None) => return Err(required("script")),
            (None, None) => return Err(required("script, type")),
        };
        if let Some(mode @ (Mode::Sum | Mode::Avg | Mode::Median)) = key.mode
            && kind != ScriptKind::Number
        {
            let (kind, mode) = (format!("{kind:?}").to_lowercase(), format!("{mode:?}").to_lowercase());
            let kind = if kind == "text" { "string" } else { &kind };
            let reason = format!("script sort of type [{kind}] doesn't support mode [{mode}]");
            return Err(failed("mode", Problem::bad("illegal_argument_exception", reason)));
        }
        if key.nested.is_some() && kind != ScriptKind::Number {
            return Err(Error::invalid(
                "sorting by texts of nested objects from a script is not supported yet",
            ));
        }
        // There is one value, whichever is to count.
        if key.nested.is_none() {
            key.mode = None;
        }
        key.script = Some(SortScript { kind, script: asked });
        Ok(key)
    }

    fn by_distance(options: &Map<String, Value>) -> Result<Self> {
        const PARSER: &str = "_geo_distance";
        let illegal = |reason: String| Problem::bad("illegal_argument_exception", reason);
        let mut key = Self::plain("");
        let mut distance = Distance { origins: Vec::new(), is_plane: false, unit: 1.0 };
        let (mut beyond, mut ignores_unmapped, mut given) = (Beyond::IsRefused, false, None);
        for (option, value) in options {
            let text = || match value {
                Value::Array(_) | Value::Object(_) | Value::Null => Err(parsing(format!(
                    "[{PARSER}] {option} doesn't support values of type: {}",
                    token(value)
                ))),
                value => Ok(java_text(value)),
            };
            match option.as_str() {
                "order" => {
                    let order = text()?;
                    key.descending = descending(&order).map_err(|_| {
                        let name = order.to_ascii_uppercase();
                        illegal(format!("No enum constant org.elasticsearch.search.sort.SortOrder.{name}"))
                    })?;
                }
                "unit" => distance.unit = unit(&text()?)?,
                "distance_type" => distance.is_plane = is_plane(&text()?)?,
                "validation_method" => beyond = Beyond::parse(&text()?)?,
                "ignore_unmapped" => {
                    ignores_unmapped = match text()?.as_str() {
                        "true" => true,
                        "false" => false,
                        other => {
                            return Err(Error::from(illegal(format!(
                                "Failed to parse value [{other}] as only [true] or [false] are allowed."
                            ))));
                        }
                    };
                }
                "mode" | "sort_mode" => {
                    key.mode = Some(match mode(&text()?)? {
                        Mode::Sum => {
                            let reason = "sort_mode [sum] isn't supported for sorting by geo distance";
                            return Err(illegal(reason.into()).into());
                        }
                        mode => mode,
                    });
                }
                "nested" if value.is_object() => {
                    key.nested = Some(Box::new(NestedSort::from_json(value)?));
                }
                field if !key.field.is_empty() => {
                    let fields = format!("found [{}] and [{field}]", key.field);
                    return Err(parsing(format!("[{PARSER}] takes one field, {fields}")));
                }
                field if matches!(value, Value::Number(_) | Value::Bool(_)) => {
                    return Err(parsing(format!("[{PARSER}] does not support [{field}]")));
                }
                field => {
                    key.field = field.to_string();
                    given = Some(value);
                }
            }
        }
        distance.origins = given.map(origins).transpose()?.unwrap_or_default();
        if distance.origins.is_empty() {
            return Err(illegal("Geo distance sorting needs at least one point.".into()).into());
        }
        for origin in &mut distance.origins {
            match (beyond, off_the_earth(*origin)) {
                (Beyond::GoesAround, _) => *origin = around(*origin)?,
                (_, None) => {}
                (Beyond::IsTaken, Some(wrong)) => return Err(on_shard(illegal(invalid(wrong)))),
                (Beyond::IsRefused, Some((what, value))) => {
                    return Err(on_shard(no_point(format!(
                        "illegal {what} value [{value:?}] for [GeoDistanceSort] for field [{}].",
                        key.field
                    ))));
                }
            }
        }
        key.distance = Some(SortDistance { distance, ignores_unmapped });
        Ok(key)
    }

    fn read(&mut self, options: &Map<String, Value>) -> Result<()> {
        let parser = if self.is_score() { "_score" } else { "field_sort" };
        for (option, value) in options {
            let text = || {
                value.as_str().ok_or_else(|| {
                    x_content(format!("[{parser}] {option} doesn't support values of type: {}", token(value)))
                })
            };
            match option.as_str() {
                "order" => self.descending = descending(text()?)?,
                _ if self.is_score() => {
                    return Err(x_content(format!("[{parser}] unknown field [{option}]")));
                }
                "missing" => {
                    self.missing = match value {
                        Value::String(place) if place == "_last" => Missing::Last,
                        Value::String(place) if place == "_first" => Missing::First,
                        Value::Array(_) | Value::Object(_) => return Err(unknown_key(option, value)),
                        value => Missing::Value(value.clone()),
                    };
                }
                "mode" => {
                    let mode = mode(text()?).map_err(|why| {
                        let reason = "[field_sort] failed to parse field [mode]";
                        Problem::bad("x_content_parse_exception", reason).because(why)
                    })?;
                    self.mode = Some(mode);
                }
                "unmapped_type" => self.unmapped_type = Some(text()?.to_string()),
                "numeric_type" => {
                    self.numeric_type = Some(match text()? {
                        "long" => NumericType::Long,
                        "double" => NumericType::Double,
                        "date" => NumericType::Date,
                        "date_nanos" => NumericType::DateNanos,
                        other => {
                            return Err(Error::invalid(format!(
                                "invalid value for [numeric_type], must be [long, double, date, date_nanos], got \
                                 {other}"
                            )));
                        }
                    });
                }
                "format" => self.format = Some(text()?.to_string()),
                "nested" => {
                    let nested = NestedSort::from_json(value).map_err(|why| in_field(option, why))?;
                    self.nested = Some(Box::new(nested));
                }
                "nested_path" | "nested_filter" => {
                    return Err(x_content(format!(
                        "[{parser}] unknown field [{option}] did you mean [nested]?"
                    )));
                }
                _ => return Err(x_content(format!("[{parser}] unknown field [{option}]"))),
            }
        }
        Ok(())
    }
}

fn in_field(option: &str, why: Error) -> Error {
    let reason = format!("[field_sort] failed to parse field [{option}]");
    match why {
        Error::Problem(why) => Problem::bad("x_content_parse_exception", reason).because(*why).into(),
        why => why,
    }
}

/// One place or a list of them.
fn origins(value: &Value) -> Result<Vec<ruskdb_geo::Point>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    if let Value::Array(items) = value
        && is_point_list(items)
        && items.len() != 2
    {
        let reason = "geo point parsing: expected second number but got [END_ARRAY] instead";
        return Err(no_point(reason.into()).into());
    }
    let points: Vec<_> = points_in(value).collect();
    if points.len() > MAX_ORIGINS {
        return Err(Error::invalid(format!(
            "[_geo_distance] takes at most {MAX_ORIGINS} points, got {}",
            points.len()
        )));
    }
    let read = |point| match point {
        Ok(point) => asked_point(point),
        Err(_) => Err(no_point(NOT_NUMBERS.into())),
    };
    Ok(points.into_iter().map(read).collect::<Result<_, _>>()?)
}

fn mode(text: &str) -> Result<Mode, Problem> {
    Ok(match text.to_ascii_lowercase().as_str() {
        "min" => Mode::Min,
        "max" => Mode::Max,
        "sum" => Mode::Sum,
        "avg" => Mode::Avg,
        "median" => Mode::Median,
        _ => return Err(Problem::bad("illegal_argument_exception", format!("Unknown SortMode [{text}]"))),
    })
}

fn descending(order: &str) -> Result<bool> {
    match order.to_ascii_lowercase().as_str() {
        "desc" => Ok(true),
        "asc" => Ok(false),
        _ => Err(Error::invalid(format!("sort order must be [asc] or [desc], got [{order}]"))),
    }
}

fn limited(keys: Vec<SortKey>) -> Result<Vec<SortKey>> {
    match keys.len() > MAX_KEYS {
        true => Err(Error::invalid(format!("[sort] takes at most {MAX_KEYS} keys, got {}", keys.len()))),
        false => Ok(keys),
    }
}

impl SearchRequest {
    /// Sorting by relevance alone is what happens anyway.
    pub(super) fn sort_by(&mut self, keys: Vec<SortKey>) {
        self.sorts_by_score = matches!(&keys[..], [only] if only.is_score() && only.descending);
        self.sort = if self.sorts_by_score { Vec::new() } else { keys };
    }
}

/// The keys to sort by.
pub(crate) fn parse_sort(value: &Value) -> Result<Vec<SortKey>> {
    let mut keys = Vec::new();
    let mut add = |item: &Value| -> Result<()> {
        match item {
            Value::String(field) => keys.push(SortKey::plain(field)),
            Value::Object(fields) => {
                for (field, spec) in members(fields) {
                    keys.push(SortKey::from_json(field, spec)?);
                }
            }
            _ => {
                return Err(Error::invalid(
                    "malformed sort format, within the sort array, an object, or an actual string are allowed",
                ));
            }
        }
        Ok(())
    };
    match value {
        Value::Array(items) => items.iter().try_for_each(add)?,
        Value::Number(_) | Value::Bool(_) => add(&Value::String(ruskdb_common::java_text(value)))?,
        Value::Null => return Err(unknown_key("sort", value)),
        single => add(single)?,
    }
    limited(keys)
}

/// `sort` in the URL: `field,other:desc`.
pub(crate) fn parse_sort_text(text: &str) -> Result<Vec<SortKey>> {
    let keys =
        text.split(',').map(str::trim).filter(|key| !key.is_empty()).map(|key| match key.rsplit_once(':') {
            Some((field, order)) => match order {
                "asc" => SortKey::by(field, false),
                "desc" => SortKey::by(field, true),
                // Taken for part of nothing.
                _ => SortKey::plain(field),
            },
            None => SortKey::plain(key),
        });
    limited(keys.collect())
}

pub(crate) fn parse_search_after(value: &Value) -> Result<Vec<Value>> {
    let Value::Array(values) = value else { return Err(unknown_key("search_after", value)) };
    if values.is_empty() {
        return Err(Error::invalid("Values must contains at least one value."));
    }
    if let Some(value) = values.iter().find(|value| value.is_array() || value.is_object()) {
        return Err(parsing(format!(
            "Expected [VALUE_STRING] or [VALUE_NUMBER] or [VALUE_BOOLEAN] or [VALUE_NULL] but found [{}] inside \
             search_after.",
            token(value)
        )));
    }
    Ok(values.clone())
}
