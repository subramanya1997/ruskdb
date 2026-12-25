//! Choosing the fields of `_source` to return.

use std::collections::BTreeMap;

use ruskdb_common::{Error, Result, glob};
use serde_json::{Map, Value, value::RawValue};

use super::parse::{flag, names, parsing, token, unknown_key};

/// The fields of a document to return. Names are paths (`price.amount`)
/// and may use `*`; naming an object keeps everything inside it.
///
/// In `includes`, a `*` stands for one name or a part of it, and `**` for
/// one or more names. If one of `excludes` has a `*`, it stands for any
/// part of a path in all of them. That is how Elasticsearch reads them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SourceFilter {
    /// Empty keeps every field that is not excluded.
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    /// Whether to leave out vectors that are not named; if nothing is said it
    /// depends on the index.
    pub exclude_vectors: Option<bool>,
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
                        ("exclude_vectors", Value::Bool(_) | Value::String(_)) => {
                            filter.exclude_vectors = Some(flag(key, value)?);
                        }
                        _ => return Err(unknown_key(key, value)),
                    }
                }
                Ok(filter)
            }
            Value::Array(_) | Value::String(_) => {
                Ok(Self { includes: names("_source", value)?, ..Self::default() })
            }
            other => Err(parsing(format!(
                "Expected one of [VALUE_BOOLEAN, VALUE_STRING, START_ARRAY, START_OBJECT] but found [{}]",
                token(other)
            ))),
        }
    }

    /// Whether it names any fields.
    pub(crate) fn chooses(&self) -> bool {
        !self.includes.is_empty() || !self.excludes.is_empty()
    }

    /// The wanted fields of a document given as JSON text.
    pub fn apply_to_text(&self, raw: &str) -> Result<Box<RawValue>> {
        self.pick(&serde_json::from_str(raw).map_err(Error::internal)?)
    }

    /// The wanted ones of a document's fields, as they were written. Only
    /// what is wanted in part is taken apart.
    pub(crate) fn pick(&self, fields: &BTreeMap<String, &RawValue>) -> Result<Box<RawValue>> {
        let mut out = String::new();
        self.pick_fields(fields, "", &mut out)?;
        RawValue::from_string(out).map_err(Error::internal)
    }

    /// Writes an object with the wanted ones of its fields. Returns whether
    /// there are any.
    fn pick_fields(
        &self,
        fields: &BTreeMap<String, &RawValue>,
        prefix: &str,
        out: &mut String,
    ) -> Result<bool> {
        out.push('{');
        let start = out.len();
        for (key, value) in fields {
            let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
            let kept = self.keeps(&path);
            if kept == Kept::Not {
                continue;
            }
            let before = out.len();
            if before > start {
                out.push(',');
            }
            out.push_str(&serde_json::to_string(key).map_err(Error::internal)?);
            out.push(':');
            let any = match kept == Kept::Wanted && !reaches_into(&self.excludes, &path) {
                true => {
                    out.push_str(value.get());
                    true
                }
                false => self.pick_value(value.get(), &path, kept == Kept::Wanted, out)?,
            };
            if !any {
                out.truncate(before);
            }
        }
        let any = out.len() > start;
        out.push('}');
        Ok(any)
    }

    /// Writes what is wanted of a value, and returns whether that is
    /// anything. If the value itself is `wanted`, it is there even if all
    /// that is in it is excluded.
    fn pick_value(&self, raw: &str, path: &str, wanted: bool, out: &mut String) -> Result<bool> {
        match raw.as_bytes().first() {
            Some(b'{') => {
                let fields: BTreeMap<String, &RawValue> =
                    serde_json::from_str(raw).map_err(Error::internal)?;
                Ok(self.pick_fields(&fields, path, out)? || wanted)
            }
            Some(b'[') => {
                let items: Vec<&RawValue> = serde_json::from_str(raw).map_err(Error::internal)?;
                out.push('[');
                let start = out.len();
                for item in items {
                    let before = out.len();
                    if before > start {
                        out.push(',');
                    }
                    if !self.pick_value(item.get(), path, wanted, out)? {
                        out.truncate(before);
                    }
                }
                let any = out.len() > start;
                out.push(']');
                Ok(any || wanted)
            }
            _ => {
                if wanted {
                    out.push_str(raw);
                }
                Ok(wanted)
            }
        }
    }

    /// `source` with only the wanted fields.
    pub fn apply(&self, source: &Value) -> Value {
        let Value::Object(object) = source else { return source.clone() };
        Value::Object(self.object(object, ""))
    }

    fn keeps(&self, path: &str) -> Kept {
        // Named itself, or inside something named.
        let names = |pattern: &String| {
            glob(pattern, path)
                || path.strip_prefix(pattern.as_str()).is_some_and(|rest| rest.starts_with('.'))
        };
        if self.excludes.iter().any(names) {
            return Kept::Not;
        }
        if self.includes.is_empty() {
            return Kept::Wanted;
        }
        let across = self.excludes.iter().any(|pattern| pattern.contains('*'));
        let keeps = |pattern: &String| match pattern.contains('*') && !across {
            true => name_by_name(pattern, path),
            false if names(pattern) => Kept::Wanted,
            false if reaches_into(std::slice::from_ref(pattern), path) => Kept::Perhaps,
            false => Kept::Not,
        };
        self.includes.iter().map(keeps).max().unwrap_or(Kept::Not)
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
                let part: Vec<Value> =
                    items.iter().filter_map(|item| self.part(item, path, wanted)).collect();
                (wanted || !part.is_empty()).then_some(Value::Array(part))
            }
            scalar => wanted.then(|| scalar.clone()),
        }
    }
}

/// Whether one of `patterns` may name something in the object at `path`.
fn reaches_into(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|pattern| {
        let literal = pattern.split('*').next().unwrap_or_default();
        let inside = |rest: &str| rest.starts_with('.');
        literal.strip_prefix(path).is_some_and(inside)
            || (literal.len() < pattern.len()
                && (path.starts_with(literal) || literal.strip_prefix(path) == Some(".")))
    })
}

/// What a pattern that is read name by name makes of the field at `path`.
fn name_by_name(pattern: &str, path: &str) -> Kept {
    let length = pattern.split('.').count();
    if length >= u128::BITS as usize {
        // No document is as deep.
        return Kept::Not;
    }
    // A bit for each name of the pattern that may be the next one.
    let mut places: u128 = 1;
    for name in path.split('.') {
        if places >> length & 1 == 1 {
            break;
        }
        let next = pattern.split('.').enumerate().filter(|(at, _)| places >> at & 1 == 1);
        let next = next.map(|(at, wanted)| match wanted {
            // One name or more.
            "**" => 0b11 << at,
            _ if glob(wanted, name) => 1 << (at + 1),
            _ => 0,
        });
        places = next.fold(0, |places, place| places | place);
    }
    match places {
        0 => Kept::Not,
        places if places >> length & 1 == 1 => Kept::Wanted,
        _ => Kept::Perhaps,
    }
}

/// What becomes of a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kept {
    Not,
    /// It is not named, but something inside it may be.
    Perhaps,
    Wanted,
}
