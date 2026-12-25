//! Clauses of a query that have a name, to tell which of them a hit matches.

use serde_json::{Map, Value};

/// Every clause with a `_name`, by that name.
pub(crate) fn clauses(dsl: &Value) -> Vec<(String, Value)> {
    let mut found = Vec::new();
    walk(dsl, &mut found);
    found
}

fn walk(value: &Value, found: &mut Vec<(String, Value)>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| walk(item, found)),
        Value::Object(object) => {
            for (kind, body) in object {
                let name = name_of(body);
                if let Some((name, _)) = name {
                    found.push((
                        name.to_string(),
                        Value::Object(Map::from_iter([(kind.clone(), body.clone())])),
                    ));
                }
                // The options for a field hold no other clauses.
                if !matches!(name, Some((_, Place::Field))) {
                    walk(body, found);
                }
            }
        }
        _ => {}
    }
}

/// Where in the body of a clause its name is.
#[derive(Clone, Copy)]
enum Place {
    Body,
    Field,
}

/// The name in the body of a clause, or one level down for clauses that
/// give their options by field.
fn name_of(body: &Value) -> Option<(&str, Place)> {
    if let Some(name) = body.get("_name") {
        return Some((name.as_str()?, Place::Body));
    }
    // An option that is a clause has a kind around its body, so what is
    // named right here is a field.
    let (key, options) = body.as_object()?.iter().find(|(_, value)| value.get("_name").is_some())?;
    match is_clause_kind(key) {
        true => None,
        false => Some((options.get("_name")?.as_str()?, Place::Field)),
    }
}

/// Whether the key names a kind of clause rather than a field: the clause
/// is then found when its turn comes.
fn is_clause_kind(key: &str) -> bool {
    const KINDS: &[&str] = &[
        "bool",
        "boosting",
        "combined_fields",
        "constant_score",
        "dis_max",
        "distance_feature",
        "exists",
        "function_score",
        "fuzzy",
        "ids",
        "intervals",
        "match",
        "match_all",
        "match_bool_prefix",
        "match_none",
        "match_phrase",
        "match_phrase_prefix",
        "more_like_this",
        "multi_match",
        "nested",
        "prefix",
        "query_string",
        "range",
        "regexp",
        "script_score",
        "simple_query_string",
        "term",
        "terms",
        "terms_set",
        "wildcard",
    ];
    KINDS.contains(&key)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn names_at_every_level() {
        let query = json!({ "bool": {
            "_name": "all",
            "must": [{ "match": { "title": { "query": "x", "_name": "title" } } }],
            "filter": { "range": { "n": { "gt": 1, "_name": "range" } } },
            "should": [{ "constant_score": { "filter": { "exists": { "field": "a", "_name": "has a" } } } }],
        } });
        let mut found: Vec<(String, String)> = clauses(&query)
            .into_iter()
            .map(|(name, q)| (name, q.as_object().unwrap().keys().next().unwrap().clone()))
            .collect();
        found.sort();
        let wanted = [("all", "bool"), ("has a", "exists"), ("range", "range"), ("title", "match")];
        assert_eq!(found, wanted.map(|(name, kind)| (name.to_string(), kind.to_string())));
        assert!(clauses(&json!({ "match_all": {} })).is_empty());
    }
}
