//! JSON that has another shape than it should, in the words Elasticsearch has
//! for it.

use serde_json::Value;

use crate::{Error, Problem, Result, java_text};

/// What a JSON parser calls the start of a value.
pub fn token(value: &Value) -> &'static str {
    match value {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

pub fn parsing(reason: impl Into<String>) -> Error {
    Problem::bad("parsing_exception", reason).into()
}

/// An option nobody knows, or one that takes other kinds of values.
pub fn unknown_key(key: &str, value: &Value) -> Error {
    parsing(format!("Unknown key for a {} in [{key}].", token(value)))
}

/// A name or a list of names.
pub fn names(key: &str, value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(name) => Ok(name.clone()),
                Value::Number(_) | Value::Bool(_) => Ok(java_text(item)),
                other => Err(unknown_key(key, other)),
            })
            .collect(),
        Value::String(name) => Ok(vec![name.clone()]),
        other => Err(unknown_key(key, other)),
    }
}

pub fn flag_text(text: &str) -> Result<bool> {
    match text {
        "" | "true" => Ok(true),
        "false" => Ok(false),
        other => Err(Error::invalid(format!(
            "Failed to parse value [{other}] as only [true] or [false] are allowed."
        ))),
    }
}

pub fn flag(key: &str, value: &Value) -> Result<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::String(text) if !text.is_empty() => flag_text(text),
        Value::String(_) => {
            Err(Error::invalid("Failed to parse value [] as only [true] or [false] are allowed."))
        }
        other => Err(unknown_key(key, other)),
    }
}
