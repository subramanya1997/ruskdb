//! `wrapper`: a query that is given as text in base64.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ruskdb_common::{Problem, Result};
use serde_json::{Deserializer, Value};
use tantivy::query::Query;

use super::Building;
use super::options::{illegal, unreadable};

fn cannot_read(why: impl std::fmt::Display) -> ruskdb_common::Error {
    Problem::bad("x_content_parse_exception", format!("[wrapper] cannot read [query]: {why}")).into()
}

/// The query in a `wrapper` clause.
pub(super) fn unwrapped(body: &Value) -> Result<Value> {
    let Some(object) = body.as_object().filter(|object| !object.is_empty()) else {
        return Err(unreadable("[wrapper] query malformed"));
    };
    if let Some((other, _)) = object.iter().find(|(key, _)| *key != "query") {
        return Err(unreadable(match object.contains_key("query") {
            true => "[wrapper] malformed query, expected [END_OBJECT] but found [FIELD_NAME]".to_string(),
            false => format!("[wrapper] query malformed, expected `query` but was {other}"),
        }));
    }
    let Some(text) = object["query"].as_str() else {
        return Err(cannot_read("it is no text in base64"));
    };
    if text.is_empty() {
        return Err(illegal("query source text cannot be null or empty"));
    }
    let json = STANDARD.decode(text).map_err(cannot_read)?;
    // What follows the query is of no interest.
    match Deserializer::from_slice(&json).into_iter::<Value>().next() {
        Some(query) => query.map_err(cannot_read),
        None => Err(cannot_read("there is nothing in it")),
    }
}

/// Whether something is so of the query in what stands under `key`, if that
/// is a `wrapper` clause.
pub(super) fn is_inside(key: &str, body: &Value, is_so: impl FnOnce(&Value) -> bool) -> bool {
    key == "wrapper" && unwrapped(body).is_ok_and(|query| is_so(&query))
}

impl Building<'_> {
    pub(super) fn wrapper(&self, body: &Value) -> Result<Box<dyn Query>> {
        self.clause(&unwrapped(body)?)
    }
}
