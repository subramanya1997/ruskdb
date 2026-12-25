//! Clauses about what is in a document, which has to be read before the query
//! can be made: `terms` with its values, those about shapes with its shape,
//! and `more_like_this`.

use serde_json::{Map, Value};

/// Where the sources are put of a document that `more_like_this` names, by
/// the index it was found in. Nobody gives such a key by accident.
pub(crate) const SOURCES: &str = "\u{1}sources";
/// Stands for every index that is searched.
pub(crate) const ANY_INDEX: &str = "*";

/// Where the values are.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TermsLookup {
    pub index: String,
    pub id: String,
    pub path: String,
}

impl TermsLookup {
    /// None for values that are given, and for a lookup that is wrong.
    pub fn read(values: &Value) -> Option<Self> {
        let lookup = values.as_object()?;
        let text = |key: &str| lookup.get(key)?.as_str().map(str::to_owned);
        let is_known = |(key, value): (&String, &Value)| match key.as_str() {
            "index" | "id" | "path" => true,
            // A document is found wherever it was routed to.
            "routing" => value.is_string() || value.is_null(),
            _ => false,
        };
        let is_right = lookup.iter().all(is_known);
        Some(Self { index: text("index")?, id: text("id")?, path: text("path")? }).filter(|_| is_right)
    }
}

/// Where a shape is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ShapeLookup {
    pub index: String,
    pub id: String,
    pub path: String,
}

impl ShapeLookup {
    /// `None` for a shape that is given, and for a lookup without a document.
    fn read(asked: &Value) -> Option<Self> {
        let asked = asked.as_object()?;
        if asked.get("shape").is_some_and(|shape| !shape.is_null()) {
            return None;
        }
        let from = asked.get("indexed_shape")?.as_object()?;
        let text = |key: &str| match from.get(key)? {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        };
        // Where it was routed to and whatever else is said does not matter.
        let or = |key: &str, default: &str| text(key).unwrap_or_else(|| default.into());
        Some(Self { index: or("index", "shapes"), id: text("id")?, path: or("path", "shape") })
    }
}

fn is_about_shapes(clause: &str) -> bool {
    matches!(clause, "geo_shape" | "shape")
}

/// Whether [`shape_lookups`] would find any.
pub(crate) fn asks_shapes(dsl: &Value) -> bool {
    match dsl {
        Value::Object(object) => object.iter().any(|(key, body)| {
            let looks_up = |clause: &Map<String, Value>| {
                is_about_shapes(key) && clause.values().any(|asked| ShapeLookup::read(asked).is_some())
            };
            key != "params" && (body.as_object().is_some_and(looks_up) || asks_shapes(body))
        }),
        Value::Array(items) => items.iter().any(asks_shapes),
        _ => false,
    }
}

/// What is said about a field where a shape is missing, and where to take it
/// from.
pub(crate) fn shape_lookups(dsl: &mut Value) -> Vec<(&mut Map<String, Value>, ShapeLookup)> {
    let mut found = Vec::new();
    collect_shapes(dsl, &mut found);
    found
}

fn collect_shapes<'a>(dsl: &'a mut Value, found: &mut Vec<(&'a mut Map<String, Value>, ShapeLookup)>) {
    match dsl {
        Value::Object(object) => {
            for (key, body) in object.iter_mut().filter(|(key, _)| *key != "params") {
                if !is_about_shapes(key) {
                    collect_shapes(body, found);
                    continue;
                }
                for asked in body.as_object_mut().into_iter().flat_map(Map::values_mut) {
                    match (ShapeLookup::read(asked), asked) {
                        (Some(lookup), Value::Object(asked)) => found.push((asked, lookup)),
                        (_, asked) => collect_shapes(asked, found),
                    }
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| collect_shapes(item, found)),
        _ => {}
    }
}

/// The clause's field, in most cases. An aggregation of the same name has
/// no such values.
fn is_about_field(key: &str) -> bool {
    !matches!(key, "boost" | "_name")
}

/// Whether [`terms_lookups`] would find any in a query, or in anything that
/// has queries in it.
pub(crate) fn asks_terms(dsl: &Value) -> bool {
    match dsl {
        Value::Object(object) => object.iter().any(|(key, body)| match (key.as_str(), body) {
            ("params", _) => false,
            ("terms", Value::Object(clause)) => {
                let looks_up = |(key, values): (&String, &Value)| {
                    is_about_field(key) && TermsLookup::read(values).is_some()
                };
                clause.iter().any(looks_up) || asks_terms(body)
            }
            _ => asks_terms(body),
        }),
        Value::Array(items) => items.iter().any(asks_terms),
        _ => false,
    }
}

/// The places where values are missing, and where to take them from.
pub(crate) fn terms_lookups(dsl: &mut Value) -> Vec<(&mut Value, TermsLookup)> {
    let mut found = Vec::new();
    collect(dsl, &mut found);
    found
}

fn collect<'a>(dsl: &'a mut Value, found: &mut Vec<(&'a mut Value, TermsLookup)>) {
    match dsl {
        Value::Object(object) => {
            for (key, body) in object {
                match (key.as_str(), body) {
                    ("params", _) => {}
                    ("terms", Value::Object(clause)) => {
                        for (key, values) in clause {
                            match TermsLookup::read(values).filter(|_| is_about_field(key)) {
                                Some(lookup) => found.push((values, lookup)),
                                None => collect(values, found),
                            }
                        }
                    }
                    (_, body) => collect(body, found),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| collect(item, found)),
        _ => {}
    }
}

/// Whether [`liked`] would find any.
pub(crate) fn asks_liked(dsl: &Value) -> bool {
    match dsl {
        Value::Object(object) => object.iter().any(|(key, body)| match key.as_str() {
            "params" => false,
            "more_like_this" => {
                ["like", "unlike"].iter().filter_map(|key| body.get(key)).any(|items| match items {
                    Value::Array(items) => items.iter().any(is_named),
                    only => is_named(only),
                })
            }
            _ => asks_liked(body),
        }),
        Value::Array(items) => items.iter().any(asks_liked),
        _ => false,
    }
}

fn is_named(item: &Value) -> bool {
    item.as_object().is_some_and(|item| item.contains_key("_id") && !item.contains_key(SOURCES))
}

/// The documents that `more_like_this` clauses name and that nobody has
/// looked up yet.
pub(crate) fn liked(dsl: &mut Value) -> Vec<&mut Map<String, Value>> {
    let mut found = Vec::new();
    collect_liked(dsl, &mut found);
    found
}

fn collect_liked<'a>(dsl: &'a mut Value, found: &mut Vec<&'a mut Map<String, Value>>) {
    match dsl {
        Value::Object(object) => {
            for (key, body) in object {
                match (key.as_str(), body) {
                    ("params", _) => {}
                    ("more_like_this", Value::Object(clause)) => {
                        let items =
                            clause.iter_mut().filter(|(key, _)| matches!(key.as_str(), "like" | "unlike"));
                        let items = items.flat_map(|(_, items)| match items {
                            Value::Array(items) => &mut items[..],
                            only => std::slice::from_mut(only),
                        });
                        found.extend(items.filter(|item| is_named(item)).filter_map(Value::as_object_mut));
                    }
                    (_, body) => collect_liked(body, found),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| collect_liked(item, found)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_lookups_wherever_a_query_may_be() {
        let from = |id: &str| json!({ "index": "lists", "id": id, "path": "a.b" });
        let mut dsl = json!({
            "query": { "bool": { "must_not": [{ "terms": { "k": from("1"), "boost": 2 } }] } },
            "aggs": {
                "terms": { "filter": { "terms": { "terms": from("2") } } },
                "top": { "terms": { "field": "k", "order": { "_count": "asc" } } },
                "by": { "filters": { "filters": { "x": { "terms": { "k": from("3") } } } } }
            }
        });
        assert!(asks_terms(&dsl));
        let mut ids: Vec<String> = Vec::new();
        for (values, lookup) in terms_lookups(&mut dsl) {
            assert_eq!((lookup.index.as_str(), lookup.path.as_str()), ("lists", "a.b"));
            ids.push(lookup.id);
            *values = json!([]);
        }
        ids.sort();
        assert_eq!(ids, ["1", "2", "3"]);
        assert!(!asks_terms(&dsl));
    }

    #[test]
    fn finds_shapes_to_look_up() {
        let mut dsl = json!({ "bool": { "filter": [
            { "geo_shape": { "p": { "indexed_shape": { "id": "1" } } } },
            { "shape": { "shape": { "indexed_shape": { "id": 2, "index": "i", "path": "a.b", "x": 1 } } } },
            { "shape": { "p": { "indexed_shape": { "id": "3" }, "shape": "POINT(1 2)" } } },
            { "shape": { "p": { "indexed_shape": { "index": "i" } } } },
            { "geo_distance": { "p": { "indexed_shape": { "id": "4" } } } }
        ] } });
        assert!(asks_shapes(&dsl));
        let mut lookups = Vec::new();
        for (asked, ShapeLookup { index, id, path }) in shape_lookups(&mut dsl) {
            lookups.push([index, id, path].join(" "));
            asked.insert("shape".into(), json!("POINT(1 2)"));
        }
        assert_eq!(lookups, ["shapes 1 shape", "i 2 a.b"]);
        assert!(!asks_shapes(&dsl));
    }

    #[test]
    fn finds_documents_to_be_like() {
        let clause = json!({ "more_like_this": {
            "like": ["red", { "_id": "1" }, { "doc": { "t": "red" } }], "unlike": { "_id": 2 }
        } });
        let mut dsl =
            json!({ "query": { "nested": { "path": "a", "query": clause } }, "post_filter": clause });
        assert!(asks_liked(&dsl));
        for item in liked(&mut dsl) {
            item.insert(SOURCES.into(), json!({}));
        }
        assert_eq!(dsl["query"]["nested"]["query"]["more_like_this"]["like"][1][SOURCES], json!({}));
        assert_eq!(dsl["post_filter"]["more_like_this"]["unlike"][SOURCES], json!({}));
        assert!(!asks_liked(&dsl));
        assert!(liked(&mut dsl).is_empty());
    }

    #[test]
    fn leaves_what_is_no_lookup() {
        for dsl in [
            json!({ "terms": { "k": ["index", "id", "path"] } }),
            json!({ "terms": { "k": { "index": "lists", "id": "1" } } }),
            json!({ "terms": { "k": { "index": "lists", "id": 1, "path": "p" } } }),
            json!({ "terms": { "k": { "index": "lists", "id": "1", "path": "p", "more": 1 } } }),
            json!({ "script": { "params": { "terms": { "k": { "index": "i", "id": "1", "path": "p" } } } } }),
        ] {
            assert!(!asks_terms(&dsl), "{dsl}");
            assert!(terms_lookups(&mut dsl.clone()).is_empty(), "{dsl}");
        }
    }
}
