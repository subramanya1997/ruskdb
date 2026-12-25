//! The `sort` section and `search_after`.

use ruskdb_common::{Error, Problem, Result};
use serde_json::{Map, Value};

use super::SearchRequest;
use super::parse::{parsing, token, unknown_key, x_content};

/// Keys one search may sort by.
const MAX_KEYS: usize = 64;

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
        if matches!(field, "_script" | "_geo_distance" | "_geoDistance") {
            return Err(Error::invalid(format!("sorting by [{field}] is not supported yet")));
        }
        let mut key = Self::plain(field);
        match spec {
            Value::String(order) => key.descending = descending(order)?,
            Value::Object(options) => key.read(options)?,
            other => return Err(unknown_key(field, other)),
        }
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
                    let mode = match text()?.to_ascii_lowercase().as_str() {
                        "min" => Mode::Min,
                        "max" => Mode::Max,
                        "sum" => Mode::Sum,
                        "avg" => Mode::Avg,
                        "median" => Mode::Median,
                        _ => {
                            let cause = format!("Unknown SortMode [{}]", text()?);
                            return Err(Problem::bad(
                                "x_content_parse_exception",
                                "[field_sort] failed to parse field [mode]",
                            )
                            .because(Problem::bad("illegal_argument_exception", cause))
                            .into());
                        }
                    };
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
                "nested" | "nested_path" | "nested_filter" => {
                    return Err(Error::invalid(format!("[{option}] in a sort is not supported yet")));
                }
                _ => return Err(x_content(format!("[{parser}] unknown field [{option}]"))),
            }
        }
        Ok(())
    }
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
                for (field, spec) in fields {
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
