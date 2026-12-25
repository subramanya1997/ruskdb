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

/// Queries in `wrapper` clauses in each other that are taken out of them
/// before a request is run.
const MAX_WRAPPED: usize = 8;

/// The query in a `wrapper` clause, if `dsl` is one that can be read. `under`
/// is the key it stands at.
fn wrapped(under: &str, dsl: &Value) -> Option<Value> {
    // There it is the name of a field.
    if matches!(under, "match" | "match_bool_prefix" | "match_phrase" | "match_phrase_prefix") {
        return None;
    }
    let object = dsl.as_object().filter(|object| object.len() == 1)?;
    unwrapped(object.get("wrapper")?).ok()
}

/// Whether [`unwrap_all`] would find any in a query, or in anything that has
/// queries in it.
pub(crate) fn has_wrapped(dsl: &Value) -> bool {
    fn at(under: &str, dsl: &Value) -> bool {
        match dsl {
            Value::Object(object) => {
                wrapped(under, dsl).is_some()
                    || object.iter().any(|(key, value)| key != "params" && at(key, value))
            }
            Value::Array(items) => items.iter().any(|item| at(under, item)),
            _ => false,
        }
    }
    at("", dsl)
}

/// Puts the queries in `wrapper` clauses in the place of these, for whatever
/// has to be known of a request before its queries are built. Those that
/// cannot be read stay, and are refused when they are built.
pub(crate) fn unwrap_all(dsl: &mut Value) {
    fn at(under: &str, dsl: &mut Value, mut most: usize) {
        while let Some(query) = wrapped(under, dsl).filter(|_| most > 0) {
            *dsl = query;
            most -= 1;
        }
        match dsl {
            Value::Object(object) => {
                let inner = object.iter_mut().filter(|(key, _)| *key != "params");
                inner.for_each(|(key, value)| at(key, value, most));
            }
            Value::Array(items) => items.iter_mut().for_each(|item| at(under, item, most)),
            _ => {}
        }
    }
    at("", dsl, MAX_WRAPPED);
}

impl Building<'_> {
    pub(super) fn wrapper(&self, body: &Value) -> Result<Box<dyn Query>> {
        self.clause(&unwrapped(body)?)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn wrap(query: &Value) -> Value {
        json!({ "wrapper": { "query": STANDARD.encode(query.to_string()) } })
    }

    #[test]
    fn queries_are_taken_out_of_their_wrappers() {
        let term = || json!({ "term": { "k": "a" } });
        let body = |clause: &Value| {
            json!({
                "query": { "bool": { "must": [clause], "must_not": clause } },
                "aggs": { "wrapper": { "filters": { "filters": [clause] } } },
            })
        };
        let twice = wrap(&json!({ "bool": { "filter": wrap(&term()) } }));
        for (clause, plain) in [
            (wrap(&term()), term()),
            (wrap(&wrap(&term())), term()),
            (twice, json!({ "bool": { "filter": term() } })),
        ] {
            let mut dsl = body(&clause);
            assert!(has_wrapped(&dsl));
            unwrap_all(&mut dsl);
            assert_eq!(dsl, body(&plain));
            assert!(!has_wrapped(&dsl));
        }
        // The name of a field, values of a script, and what is no query.
        for left in [
            json!({ "match": wrap(&term()) }),
            json!({ "script": { "params": wrap(&term()) } }),
            json!({ "wrapper": { "query": "zz" } }),
        ] {
            let mut dsl = left.clone();
            assert!(!has_wrapped(&dsl), "{left}");
            unwrap_all(&mut dsl);
            assert_eq!(dsl, left);
        }
        let mut deep = term();
        for _ in 0..MAX_WRAPPED + 1 {
            deep = wrap(&deep);
        }
        unwrap_all(&mut deep);
        assert_eq!(deep, wrap(&term()));
    }
}
