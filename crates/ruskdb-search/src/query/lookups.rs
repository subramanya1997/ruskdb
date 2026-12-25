//! `terms` clauses whose values are those of a document, which has to be
//! read before the query can be made.

use serde_json::Value;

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
