//! Choosing the fields of `_source` to return.

use std::collections::BTreeMap;

use ruskdb_common::{Error, Result, glob};
use serde_json::{Map, Value, value::RawValue};

use super::parse::{names, parsing, token, unknown_key};

/// The fields of a document to return. Names are paths (`price.amount`)
/// and may use `*`; naming an object keeps everything inside it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SourceFilter {
    /// Empty keeps every field that is not excluded.
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
}

impl SourceFilter {
    pub fn from_json(value: &Value) -> Result<Self> {
        match value {
            Value::Object(options) => {
                let mut filter = Self::default();
                for (key, value) in options {
                    match (key.as_str(), value) {
                        ("includes" | "include", Value::Array(_) | Value::String(_)) => {
                            filter.includes = names(key, value)?;
                        }
                        ("excludes" | "exclude", Value::Array(_) | Value::String(_)) => {
                            filter.excludes = names(key, value)?;
                        }
                        _ => return Err(unknown_key(key, value)),
                    }
                }
                Ok(filter)
            }
            Value::Array(_) | Value::String(_) => {
                Ok(Self { includes: names("_source", value)?, excludes: Vec::new() })
            }
            other => Err(parsing(format!(
                "Expected one of [VALUE_BOOLEAN, VALUE_STRING, START_ARRAY, START_OBJECT] but found [{}]",
                token(other)
            ))),
        }
    }

    /// The wanted fields of a document given as JSON text.
    pub fn apply_to_text(&self, raw: &str) -> Result<Box<RawValue>> {
        self.pick(&serde_json::from_str(raw).map_err(Error::internal)?)
    }

    /// The wanted ones of a document's fields, as they were written. Only
    /// objects that are wanted in part are taken apart.
    pub(crate) fn pick(&self, fields: &BTreeMap<String, &RawValue>) -> Result<Box<RawValue>> {
        let mut out = String::from("{");
        let mut add = |key: &str, value: &str| -> Result<()> {
            if out.len() > 1 {
                out.push(',');
            }
            out.push_str(&serde_json::to_string(key).map_err(Error::internal)?);
            out.push(':');
            out.push_str(value);
            Ok(())
        };
        for (key, value) in fields {
            let kept = self.keeps(key);
            if kept == Kept::Not {
                continue;
            }
            if !value.get().starts_with(['{', '[']) || (kept == Kept::Wanted && !self.reaches_into(key)) {
                if kept == Kept::Wanted {
                    add(key, value.get())?;
                }
                continue;
            }
            let parsed: Value = serde_json::from_str(value.get()).map_err(Error::internal)?;
            if let Some(part) = self.part(&parsed, key, kept == Kept::Wanted) {
                add(key, &part.to_string())?;
            }
        }
        out.push('}');
        RawValue::from_string(out).map_err(Error::internal)
    }

    /// `source` with only the wanted fields.
    pub fn apply(&self, source: &Value) -> Value {
        let Value::Object(object) = source else { return source.clone() };
        Value::Object(self.object(object, ""))
    }

    fn keeps(&self, path: &str) -> Kept {
        // Named itself, or inside something named.
        let names = |pattern: &String| {
            glob(pattern, path) || path.strip_prefix(pattern.as_str()).is_some_and(|rest| rest.starts_with('.'))
        };
        if self.excludes.iter().any(names) {
            return Kept::Not;
        }
        match self.includes.is_empty() || self.includes.iter().any(names) {
            true => Kept::Wanted,
            false => Kept::Perhaps,
        }
    }

    /// Whether something in the object at `path` may be excluded.
    fn reaches_into(&self, path: &str) -> bool {
        self.excludes.iter().any(|pattern| {
            let literal = pattern.split('*').next().unwrap_or_default();
            let inside = |rest: &str| rest.starts_with('.');
            literal.strip_prefix(path).is_some_and(inside)
                || (literal.len() < pattern.len()
                    && (path.starts_with(literal) || literal.strip_prefix(path) == Some(".")))
        })
    }

    fn object(&self, object: &Map<String, Value>, prefix: &str) -> Map<String, Value> {
        let mut out = Map::new();
        for (key, inner) in object {
            let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
            let kept = self.keeps(&path);
            if kept != Kept::Not
                && let Some(part) = self.part(inner, &path, kept == Kept::Wanted)
            {
                out.insert(key.clone(), part);
            }
        }
        out
    }

    /// What is wanted of a value, which is all there is if it is `wanted`
    /// and nothing in it is excluded.
    fn part(&self, value: &Value, path: &str, wanted: bool) -> Option<Value> {
        match value {
            Value::Object(object) => {
                let part = self.object(object, path);
                (wanted || !part.is_empty()).then_some(Value::Object(part))
            }
            Value::Array(items) => {
                let part: Vec<Value> = items.iter().filter_map(|item| self.part(item, path, wanted)).collect();
                (wanted || !part.is_empty()).then_some(Value::Array(part))
            }
            scalar => wanted.then(|| scalar.clone()),
        }
    }
}

/// What becomes of a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    Not,
    /// It is not named, but something inside it may be.
    Perhaps,
    Wanted,
}
