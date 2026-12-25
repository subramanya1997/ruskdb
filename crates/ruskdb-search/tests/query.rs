//! Query DSL translation: what is accepted, what is rejected, and the time
//! bounds used for split pruning.

use ruskdb_common::Error;
use ruskdb_search::{QueryBuilder, time_bounds};
use ruskdb_split::DocMapper;
use ruskdb_testkit::logs_config;
use serde_json::{Value, json};

fn builder() -> QueryBuilder {
    QueryBuilder::new(DocMapper::new(&logs_config("logs")).unwrap())
}

fn rejects(dsl: Value, needle: &str) {
    match builder().build(&dsl) {
        Err(error @ (Error::InvalidRequest(_) | Error::Problem(_))) => {
            let message = error.to_string();
            assert!(message.contains(needle), "expected [{needle}] in [{message}] for {dsl}")
        }
        Err(other) => panic!("expected InvalidRequest for {dsl}, got {other:?}"),
        Ok(_) => panic!("expected {dsl} to be rejected"),
    }
}

/// No document has a value in a field that is not mapped, and nothing is
/// wrong with looking for one.
#[test]
fn unmapped_fields_match_nothing() {
    let b = builder();
    for dsl in [
        json!({ "match": { "nope": "x" } }),
        json!({ "match_phrase": { "nope": "x y" } }),
        json!({ "term": { "nope": 1 } }),
        json!({ "terms": { "nope": [1, 2] } }),
        json!({ "range": { "nope": { "gte": 1 } } }),
        json!({ "exists": { "field": "nope" } }),
        json!({ "query_string": { "query": "a", "fields": ["nope"] } }),
    ] {
        let query = b.build(&dsl).unwrap_or_else(|e| panic!("{dsl}: {e}"));
        assert!(query.is::<tantivy::query::EmptyQuery>(), "{dsl}: {query:?}");
    }
}

#[test]
fn accepts_every_supported_clause() {
    let b = builder();
    for dsl in [
        json!({ "match_all": {} }),
        json!({ "match_none": {} }),
        json!({ "match": { "message": "hello world" } }),
        json!({ "match": { "message": { "query": "hello world", "operator": "AND" } } }),
        json!({ "match": { "level": "error" } }),
        json!({ "match": { "status": 500 } }),
        json!({ "match_phrase": { "message": "hello world" } }),
        json!({ "match_phrase": { "message": { "query": "hello big world", "slop": 2 } } }),
        json!({ "term": { "level": "error" } }),
        json!({ "term": { "level": { "value": "error" } } }),
        json!({ "term": { "status": 500 } }),
        json!({ "term": { "status": "500" } }),
        json!({ "term": { "ok": true } }),
        json!({ "term": { "latency_ms": 1.5 } }),
        json!({ "term": { "ts": "2026-01-01T00:00:00Z" } }),
        json!({ "term": { "_id": "abc" } }),
        json!({ "terms": { "service": ["auth", "billing"] } }),
        json!({ "terms": { "status": [200, 404] } }),
        json!({ "ids": { "values": ["a", "b", 3] } }),
        json!({ "range": { "status": { "gte": 400, "lt": 500 } } }),
        json!({ "range": { "latency_ms": { "gt": 1.5 } } }),
        json!({ "range": { "ts": { "gte": "2026-01-01T00:00:00Z", "lte": 1_767_225_600_000i64 } } }),
        json!({ "range": { "level": { "gte": "a", "lte": "f" } } }),
        json!({ "range": { "message": { "gte": "a", "lt": "b" } } }),
        json!({ "exists": { "field": "status" } }),
        json!({ "exists": { "field": "message" } }),
        json!({ "bool": {} }),
        json!({ "bool": { "must": { "match_all": {} } } }),
        json!({ "bool": {
            "must": [{ "match": { "message": "a" } }],
            "filter": [{ "term": { "level": "error" } }, { "range": { "status": { "gte": 500 } } }],
            "should": [{ "term": { "service": "auth" } }, { "term": { "service": "cart" } }],
            "must_not": { "term": { "ok": true } },
            "minimum_should_match": 1,
        } }),
        json!({ "query_string": { "query": "hello AND world" } }),
        json!({ "query_string": { "query": "level:error", "default_field": "message" } }),
        json!({ "simple_query_string": { "query": "hello", "fields": ["message"], "default_operator": "and" } }),
    ] {
        if let Err(error) = b.build(&dsl) {
            panic!("{dsl} should be accepted: {error}");
        }
    }
}

#[test]
fn rejects_malformed_clauses_with_useful_messages() {
    rejects(json!({ "span_near": { "message": "x" } }), "unsupported query type [span_near]");
    rejects(json!({ "fuzzy": { "message": { "value": "x", "fuzziness": 9 } } }), "fuzziness must be");
    rejects(json!({ "match": { "message": { "query": "x", "boost": -1 } } }), "[boost]");
    rejects(json!({ "multi_match": { "fields": ["message"] } }), "requires [query]");
    rejects(json!({ "dis_max": {} }), "[queries] array");
    rejects(json!({}), "exactly one key");
    rejects(json!({ "match_all": {}, "term": {} }), "exactly one key");
    rejects(json!("match_all"), "exactly one key");
    rejects(json!({ "match": { "message": { "operator": "and" } } }), "requires [query]");
    rejects(json!({ "match": { "message": { "query": "x", "operator": "xor" } } }), "operator");
    rejects(json!({ "match": { "message": ["a"] } }), "scalar");
    rejects(json!({ "term": { "status": "abc" } }), "For input string: \"abc\"");
    rejects(json!({ "term": { "ok": "maybe" } }), "[maybe]");
    rejects(json!({ "term": { "ts": "yesterday" } }), "yesterday");
    rejects(json!({ "terms": { "level": "error" } }), "requires an array");
    rejects(json!({ "ids": { "values": "a" } }), "[values] array");
    rejects(json!({ "range": { "status": { "from": 1 } } }), "does not support [from]");
    rejects(json!({ "range": { "status": 5 } }), "object of bounds");
    rejects(json!({ "exists": {} }), "[field] string");
    rejects(json!({ "bool": { "musts": [] } }), "does not support [musts]");
    rejects(json!({ "bool": { "must": [{ "nope": {} }] } }), "unsupported query type [nope]");
    rejects(
        json!({ "bool": { "should": [{ "match_all": {} }], "minimum_should_match": "most" } }),
        "minimum_should_match",
    );
    rejects(json!({ "query_string": {} }), "[query] string");
    rejects(json!({ "query_string": { "query": "message:(unclosed" } }), "failed to parse");
}

#[test]
fn time_bounds_from_range_clauses() {
    let ms = |t: i64| t * 1000;
    let bounds = |dsl: Value| time_bounds(&dsl, "ts");

    assert_eq!(bounds(json!({ "match_all": {} })), (None, None));
    assert_eq!(
        bounds(json!({ "range": { "ts": { "gte": 100, "lte": 200 } } })),
        (Some(ms(100)), Some(ms(200)))
    );
    assert_eq!(bounds(json!({ "range": { "ts": { "gt": 100 } } })), (Some(ms(100)), None));
    assert_eq!(bounds(json!({ "range": { "ts": { "lt": 200 } } })), (None, Some(ms(200))));
    // A range on some other field says nothing about time.
    assert_eq!(bounds(json!({ "range": { "status": { "gte": 100 } } })), (None, None));

    // Clauses every hit must satisfy narrow the bounds; they intersect.
    let dsl = json!({ "bool": {
        "must": [{ "range": { "ts": { "gte": 100 } } }, { "match": { "message": "x" } }],
        "filter": [{ "range": { "ts": { "gte": 150, "lte": 400 } } }, { "range": { "ts": { "lte": 300 } } }],
    } });
    assert_eq!(bounds(dsl), (Some(ms(150)), Some(ms(300))));

    // Nested bools are followed.
    let dsl = json!({ "bool": { "filter": { "bool": { "must": { "range": { "ts": { "gte": 7 } } } } } } });
    assert_eq!(bounds(dsl), (Some(ms(7)), None));
}

#[test]
fn time_bounds_never_narrow_on_optional_or_negated_clauses() {
    let range = json!({ "range": { "ts": { "gte": 100, "lte": 200 } } });
    for dsl in [
        json!({ "bool": { "should": [range.clone()] } }),
        json!({ "bool": { "must_not": [range.clone()] } }),
        json!({ "bool": { "should": [range.clone(), { "match_all": {} }] } }),
    ] {
        assert_eq!(time_bounds(&dsl, "ts"), (None, None), "{dsl}");
    }
    // An unparseable bound is ignored rather than guessed.
    assert_eq!(time_bounds(&json!({ "range": { "ts": { "gte": "soon" } } }), "ts"), (None, None));
}
