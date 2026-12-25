//! Reading the options of a definition as Elasticsearch does. To it every
//! setting is text: numbers and flags may be strings, and a list may be
//! written as one string with commas.

use ruskdb_common::Result;
use serde_json::Value;

use crate::bad;

/// The options of one definition; none when a component is used by name.
#[derive(Clone, Copy)]
pub(crate) struct Options<'a>(Option<&'a Value>);

impl<'a> Options<'a> {
    pub(crate) fn new(definition: Option<&'a Value>) -> Self {
        Self(definition)
    }

    /// Whether there is a definition at all.
    pub(crate) fn defined(&self) -> bool {
        self.0.is_some()
    }

    /// The setting as it was given.
    pub(crate) fn value(&self, key: &str) -> Option<&'a Value> {
        self.0?.get(key).filter(|value| !value.is_null())
    }

    pub(crate) fn has(&self, key: &str) -> bool {
        self.value(key).is_some()
    }

    pub(crate) fn text(&self, key: &str) -> Option<String> {
        self.value(key).map(as_text)
    }

    pub(crate) fn number<T: std::str::FromStr>(&self, key: &str, default: T) -> Result<T> {
        match self.text(key) {
            None => Ok(default),
            Some(text) => text
                .trim()
                .parse()
                .map_err(|_| bad(format!("Failed to parse int setting [{key}] with value [{text}]"))),
        }
    }

    pub(crate) fn flag(&self, key: &str, default: bool) -> Result<bool> {
        match self.text(key).as_deref() {
            None => Ok(default),
            Some("true") => Ok(true),
            Some("false" | "") => Ok(false),
            Some(other) => {
                Err(bad(format!("Failed to parse value [{other}] as only [true] or [false] are allowed.")))
            }
        }
    }

    /// One character, or nothing when the option is absent.
    pub(crate) fn character(&self, key: &str) -> Result<Option<char>> {
        let Some(text) = self.text(key) else { return Ok(None) };
        let mut chars = text.chars();
        match (chars.next(), chars.next()) {
            (Some(one), None) => Ok(Some(one)),
            _ => Err(bad(format!("{key} must be a one char value"))),
        }
    }

    pub(crate) fn list(&self, key: &str) -> Option<Vec<String>> {
        match self.value(key)? {
            Value::Array(items) => Some(items.iter().filter(|v| !v.is_null()).map(as_text).collect()),
            Value::Object(_) => None,
            one => {
                let text = as_text(one);
                let parts = text.split(',').map(str::trim).map(str::to_owned);
                Some(if text.is_empty() { Vec::new() } else { parts.collect() })
            }
        }
    }

    /// Lists may be kept in files next to Elasticsearch's configuration. A
    /// node here has no such place, so they are refused: without its words
    /// the filter would do something else.
    pub(crate) fn no_file(&self, key: &str) -> Result<()> {
        match self.text(key) {
            None => Ok(()),
            Some(path) => {
                let list = key.trim_end_matches("_path");
                Err(bad(format!(
                    "Access denied trying to read file {key}: [{path}]. Files are not supported; \
                     put the entries into [{list}]"
                )))
            }
        }
    }
}

fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
