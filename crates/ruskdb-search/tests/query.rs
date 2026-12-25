//! Query DSL translation: what is accepted, what is rejected, and the time
//! bounds used for split pruning.

use ruskdb_common::Error;
use ruskdb_search::QueryBuilder;
use ruskdb_split::DocMapper;
use ruskdb_testkit::logs_config;
use serde_json::{Value, json};

fn builder() -> QueryBuilder {
    QueryBuilder::new(DocMapper::new(&logs_config("logs")).unwrap())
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
    // That says nothing about a field that the text names itself.
    let named = json!({ "query_string": { "query": "status:500", "fields": ["nope"] } });
    assert!(!b.build(&named).unwrap().is::<tantivy::query::EmptyQuery>());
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
        json!({ "constant_score": { "filter": { "match_all": {} }, "boost": 2, "_name": "all" } }),
        json!({ "boosting": {
            "positive": { "match_all": {} }, "negative": { "term": { "ok": true } }, "negative_boost": 0.5,
        } }),
        json!({ "regexp": { "level": { "value": "e.*|~w", "flags": "COMPLEMENT", "case_insensitive": true } } }),
        json!({ "wildcard": { "level": { "wildcard": "e*r?", "rewrite": "top_terms_5" } } }),
        json!({ "terms": { "ts": ["2026-01-01", 1_767_225_600_000i64], "boost": 2 } }),
        json!({ "simple_query_string": { "query": "hello", "fields": ["message"], "default_operator": "and" } }),
    ] {
        if let Err(error) = b.build(&dsl) {
            panic!("{dsl} should be accepted: {error}");
        }
    }
}

#[test]
fn rejects_malformed_clauses_with_useful_messages() {
    for (dsl, needle) in [
        (json!({}), "empty clause found"),
        (json!({ "match_all": {}, "term": {} }), "[match_all] malformed query, expected [END_OBJECT]"),
        (json!("match_all"), "must start with start_object"),
        (json!({ "mtch": { "message": "x" } }), "unknown query [mtch] did you mean [match]?"),
        (json!({ "nested": { "path": "x" } }), "[nested] requires 'query' field"),
        (json!({ "nested": { "path": "x", "query": { "match_all": {} } } }), "nested object under path [x]"),
        (json!({ "has_child": { "type": "x" } }), "[has_child] is not supported yet"),
        (json!({ "match_all": { "x": 1 } }), "[match_all] query does not support [x]"),
        (json!({ "fuzzy": { "message": { "value": "x", "fuzziness": 9 } } }), "Valid edit distances are"),
        (json!({ "match": {} }), "No text specified for text query"),
        (json!({ "match": { "message": { "query": "x", "boost": -1 } } }), "negative [boost]"),
        (json!({ "match": { "message": { "query": "x", "cutoff_frequency": 1 } } }), "[cutoff_frequency]"),
        (json!({ "match": { "message": { "query": "x", "analyzer": "no" } } }), "analyzer [no] not found"),
        (json!({ "match": { "message": { "operator": "and" } } }), "No text specified for text query"),
        (json!({ "match": { "message": { "query": "x", "operator": "xor" } } }), "operator"),
        (json!({ "match": { "message": ["a"] } }), "[match] unknown token [START_ARRAY] after [query]"),
        (json!({ "match": { "level": "a", "message": "b" } }), "found [level] and [message]"),
        (json!({ "multi_match": { "fields": ["message"] } }), "No text specified for multi_match query"),
        (json!({ "multi_match": { "query": "a", "type": "best" } }), "query type [best]"),
        (json!({ "dis_max": {} }), "'queries' field with at least one clause"),
        (json!({ "boosting": { "positive": { "match_all": {} } } }), "'negative' query to be set"),
        (json!({ "term": { "status": "abc" } }), "For input string: \"abc\""),
        (json!({ "term": { "ok": "maybe" } }), "[maybe]"),
        (json!({ "term": { "ts": "yesterday" } }), "failed to parse date field [yesterday]"),
        (json!({ "term": { "level": ["a"] } }), "[term] query does not support array of values"),
        (json!({ "terms": { "level": "error" } }), "[terms] query does not support [level]"),
        (json!({ "ids": { "value": "a" } }), "[ids] unknown field [value]"),
        (json!({ "range": { "status": { "from": 1 } } }), "[range] query does not support [from]"),
        (json!({ "range": { "ts": { "gte": "now-1x" } } }), "now-1x"),
        (json!({ "range": { "ts": { "gte": 1, "time_zone": "Mars" } } }), "Mars"),
        (json!({ "range": { "_seq_no": { "gte": 1 } } }), "[_seq_no] is not supported yet"),
        (json!({ "exists": { "field": "_seq_no" } }), "[_seq_no] is not supported yet"),
        (json!({ "exists": {} }), "must be provided with a [field]"),
        (json!({ "prefix": { "status": "1" } }), "Can only use prefix queries on"),
        (json!({ "regexp": { "level": "a(" } }), "unexpected end-of-string"),
        (json!({ "regexp": { "level": "a".repeat(1001) } }), "The length of regex [1001]"),
        (json!({ "bool": { "musts": [] } }), "[bool] unknown field [musts]"),
        (json!({ "bool": { "must": [{ "nope": {} }] } }), "[bool] failed to parse field [must]"),
        (json!({ "bool": { "should": [{ "match_all": {} }], "minimum_should_match": "most" } }), "\"most\""),
        (json!({ "bool": { "must_not": { "match_all": {} }, "minimum_should_match": "most" } }), "\"most\""),
        (json!({ "query_string": {} }), "must be provided with a [query]"),
        (json!({ "query_string": { "query": "message:(unclosed" } }), "Failed to parse"),
    ] {
        rejects(dsl, needle);
    }
}

/// What went wrong on a shard in Elasticsearch is wrapped once more.
fn rejects(dsl: Value, needle: &str) {
    match builder().build(&dsl) {
        Err(error @ (Error::InvalidRequest(_) | Error::Problem(_))) => {
            let message = match &error {
                Error::Problem(problem) if problem.kind == "search_phase_execution_exception" => {
                    problem.cause.as_ref().expect("says why").reason.clone()
                }
                other => other.to_string(),
            };
            assert!(message.contains(needle), "expected [{needle}] in [{message}] for {dsl}")
        }
        Err(other) => panic!("expected InvalidRequest for {dsl}, got {other:?}"),
        Ok(_) => panic!("expected {dsl} to be rejected"),
    }
}

/// Whatever is nested or repeated is refused before it costs much.
#[test]
fn sizes_are_bounded() {
    let nested =
        |levels| (0..levels).fold(json!({ "match_all": {} }), |q, _| json!({ "bool": { "must": q } }));
    assert!(builder().build(&nested(20)).is_ok());
    for levels in [30, 100] {
        rejects_with(&nested(levels), "max_nested_depth");
    }
    let wide = |clauses| json!({ "bool": { "should": vec![json!({ "term": { "level": "a" } }); clauses] } });
    assert!(builder().build(&wide(5000)).is_ok());
    rejects_with(&wide(20_000), "too many nested clauses");
    rejects_with(&json!({ "terms": { "level": vec!["a"; 65_537] } }), "The number of terms [65537]");
}

fn rejects_with(dsl: &Value, needle: &str) {
    let mut error = match builder().build(dsl) {
        Err(Error::Problem(problem)) => problem,
        other => panic!("{:?}", other.map(|_| ())),
    };
    while let Some(cause) = error.cause {
        error = cause;
    }
    assert!(error.reason.contains(needle), "{}", error.reason);
}

#[test]
fn time_bounds_from_range_clauses() {
    let ms = |t: i64| t * 1000;
    let now = 1_767_225_600_000_000_000;
    let bounds = |dsl: Value| builder().time_bounds(&dsl, "ts", now);

    assert_eq!(bounds(json!({ "match_all": {} })), (None, None));
    assert_eq!(
        bounds(json!({ "range": { "ts": { "gte": 100, "lte": 200 } } })),
        (Some(ms(100)), Some(ms(200)))
    );
    assert_eq!(bounds(json!({ "range": { "ts": { "gt": 100 } } })), (Some(ms(101)), None));
    assert_eq!(bounds(json!({ "range": { "ts": { "lt": 200 } } })), (None, Some(ms(199))));
    let day = 86_400_000;
    assert_eq!(
        bounds(json!({ "range": { "ts": { "gte": "now-1d/d", "lte": "1970-01-02" } } })),
        (Some(ms(now as i64 / 1_000_000 - day)), Some(ms(2 * day - 1)))
    );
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
        assert_eq!(builder().time_bounds(&dsl, "ts", 0), (None, None), "{dsl}");
    }
    // An unparseable bound is ignored rather than guessed.
    assert_eq!(
        builder().time_bounds(&json!({ "range": { "ts": { "gte": "soon" } } }), "ts", 0),
        (None, None)
    );
}

/// A search reads all postings of a query at once, before it goes through
/// them. For that it has to know the words, however they have to stand.
#[test]
fn every_word_of_a_query_is_known_beforehand() {
    let config = serde_json::from_value(json!({
        "name": "p",
        "format": 3,
        "analysis": {
            "filter": { "pairs": { "type": "shingle" } },
            "analyzer": { "phrases": { "tokenizer": "standard", "filter": ["lowercase", "pairs"] } },
        },
        "mapping": { "properties": { "t": { "type": "text" }, "s": { "type": "text", "analyzer": "phrases" } } },
    }));
    let b = QueryBuilder::new(DocMapper::new(&config.unwrap()).unwrap());
    let words = |rule: Value| json!({ "intervals": { "t": rule } });
    for dsl in [
        json!({ "match": { "t": "red boat" } }),
        json!({ "match": { "s": "red boat" } }),
        json!({ "match_phrase": { "t": "red boat" } }),
        json!({ "match_phrase": { "s": "red boat" } }),
        json!({ "match_phrase": { "t": { "query": "red boat", "slop": 2 } } }),
        words(json!({ "match": { "query": "red boat" } })),
        words(
            json!({ "match": { "query": "red", "filter": { "before": { "match": { "query": "boat" } } } } }),
        ),
    ] {
        let query = b.build(&dsl).unwrap();
        let mut seen = std::collections::BTreeSet::new();
        query.query_terms(&mut |term, _| {
            seen.insert(term.value().as_str().unwrap().to_string());
        });
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), ["boat", "red"], "{dsl}");
    }
}

/// A query may come as text in base64, and is as if it stood there.
#[test]
fn queries_may_be_wrapped() {
    use base64::Engine;
    let wrap = |text: &str| {
        let text = base64::engine::general_purpose::STANDARD.encode(text);
        json!({ "wrapper": { "query": text } })
    };
    let b = builder();
    let inner =
        json!({ "bool": { "must": [{ "term": { "status": 500 } }, { "match": { "message": "a b" } }] } });
    let plain = format!("{:?}", b.build(&inner).unwrap());
    // What follows it is of no interest.
    for text in [inner.to_string(), format!("{inner} x"), wrap(&inner.to_string()).to_string()] {
        assert_eq!(format!("{:?}", b.build(&wrap(&text)).unwrap()), plain, "{text}");
    }
    let mut deep = json!({ "match_all": {} });
    for _ in 0..30 {
        deep = wrap(&deep.to_string());
    }
    rejects_with(&deep, "nested depth");
    rejects_with(&wrap("{\"foo\": {}}"), "unknown field [foo]");
    rejects_with(&wrap("{\"term\":"), "cannot read [query]");
    for (body, why) in [
        (json!({}), "[wrapper] query malformed"),
        (json!({ "query": "" }), "query source text cannot be null or empty"),
        (json!({ "query": "zz" }), "cannot read [query]"),
        (json!({ "query": 1 }), "cannot read [query]"),
        (json!({ "q": "" }), "expected `query` but was q"),
        (json!({ "query": "e30=", "boost": 2 }), "expected [END_OBJECT] but found [FIELD_NAME]"),
    ] {
        rejects_with(&json!({ "wrapper": body }), why);
    }
    // What is said inside counts for how long an answer may be kept.
    let recent = json!({ "range": { "@timestamp": { "gte": "now-1d" } } }).to_string();
    assert!(ruskdb_search::changes_with_time(&json!({ "query": wrap(&recent) })));
    assert!(!ruskdb_search::changes_with_time(&json!({ "query": wrap(&inner.to_string()) })));
}
