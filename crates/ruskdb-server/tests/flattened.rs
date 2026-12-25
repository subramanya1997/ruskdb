//! Objects held as the texts in them. The answers are those of
//! Elasticsearch 9.6.

mod common;

use common::Api;
use serde_json::{Value, json};

async fn filled() -> Api {
    let api = Api::new();
    let flat = |options: Value| {
        let mut field = json!({ "type": "flattened" });
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        field
    };
    let fields = json!({
        "l": flat(json!({})), "s": flat(json!({ "ignore_above": 5, "depth_limit": 3 })),
        "n": flat(json!({ "null_value": "none" })), "ni": flat(json!({ "index": false })),
        "nd": flat(json!({ "doc_values": false })), "w": flat(json!({ "split_queries_on_whitespace": true })),
        "p": flat(json!({ "properties": { "c": { "type": "long" }, "h.n": { "type": "keyword" } } })),
    });
    api.ok("PUT", "/f", json!({ "mappings": { "properties": fields } })).await;
    for (id, document) in [
        json!({
            "l": { "a": "x", "b": { "c": [1, 2.5, true, null, "y"], "d.e": "z" }, "b.c": "w", "e": "" },
            "s": { "p": "short", "q": "longer one" }, "n": { "a": null, "b": "v" }, "ni": { "a": "x" },
            "nd": { "a": "x" }, "w": { "a": "red", "b": "blue" },
            "p": { "c": [200, 5], "h": { "n": "serv" }, "z": "rest" },
        }),
        json!({ "l": [{ "a": "b" }, { "a": "c", "n": 10 }] }),
        json!({ "l": {} }),
        json!({ "l.a": "Dot", "l.b.c": 9 }),
        json!({ "l": { "": "empty", "a..b": "dots" } }),
    ]
    .into_iter()
    .enumerate()
    {
        api.ok("PUT", &format!("/f/_doc/{}?refresh", id + 1), document).await;
    }
    api
}

async fn found(api: &Api, index: &str, query: Value) -> Vec<String> {
    let body = json!({ "query": query, "sort": ["_doc"], "size": 100 });
    let answer = api.ok("POST", &format!("/{index}/_search"), body).await;
    let hits = answer["hits"]["hits"].as_array().unwrap();
    let mut ids: Vec<_> = hits.iter().map(|hit| hit["_id"].as_str().unwrap().to_string()).collect();
    ids.sort_unstable();
    ids
}

async fn refused(api: &Api, body: Value) -> String {
    let (status, answer) = api.call("POST", "/f/_search", body.clone()).await;
    assert_eq!(status, 400, "{body}: {answer}");
    answer["error"]["root_cause"][0]["reason"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn values_are_found_as_a_whole_and_by_their_keys() {
    let api = filled().await;
    for (query, ids) in [
        (json!({ "term": { "l": "x" } }), vec!["1"]),
        (json!({ "term": { "l": 2.5 } }), vec!["1"]),
        (json!({ "term": { "l": "9" } }), vec!["4"]),
        (json!({ "term": { "l.a": "x" } }), vec!["1"]),
        (json!({ "term": { "l.b": "y" } }), vec![]),
        (json!({ "terms": { "l.b.c": [1, "w", 9] } }), vec!["1", "4"]),
        (json!({ "term": { "l.b.d.e": "z" } }), vec!["1"]),
        (json!({ "term": { "l.": "empty" } }), vec!["5"]),
        (json!({ "term": { "l.a..b": "dots" } }), vec!["5"]),
        (json!({ "term": { "l.nowhere": "x" } }), vec![]),
        (json!({ "term": { "l.a": { "value": "dOT", "case_insensitive": true } } }), vec!["4"]),
        (json!({ "term": { "l.A": { "value": "dOT", "case_insensitive": true } } }), vec![]),
        (json!({ "match": { "l.a": "x y" } }), vec![]),
        (json!({ "match": { "w.a": "red blue" } }), vec!["1"]),
        (json!({ "multi_match": { "query": "x", "fields": ["l.a", "l.e"] } }), vec!["1"]),
        (json!({ "prefix": { "l.a": "Do" } }), vec!["4"]),
        (json!({ "prefix": { "l.a": { "value": "do", "case_insensitive": true } } }), vec!["4"]),
        (json!({ "wildcard": { "l": "D*t" } }), vec!["4"]),
        // Texts, whatever they look like.
        (json!({ "range": { "l.a": { "gte": "c" } } }), vec!["1", "2"]),
        (json!({ "range": { "l.a": { "lt": "c" } } }), vec!["2", "4"]),
        (json!({ "range": { "l.n": { "gte": 9 } } }), vec![]),
        (json!({ "exists": { "field": "l" } }), vec!["1", "2", "4", "5"]),
        (json!({ "exists": { "field": "l.a" } }), vec!["1", "2", "4"]),
        (json!({ "exists": { "field": "l.b" } }), vec![]),
        (json!({ "exists": { "field": "s.q" } }), vec![]),
        (json!({ "query_string": { "query": "l.a:*" } }), vec!["1", "2", "4"]),
        (json!({ "query_string": { "query": "l.a:(x OR Do*)" } }), vec!["1", "4"]),
        (json!({ "query_string": { "query": "l.a:>=c -l.b.c:w" } }), vec!["2"]),
        (json!({ "query_string": { "query": "l.a:D*t" } }), vec![]),
        (json!({ "query_string": { "query": "Dot" } }), vec!["4"]),
        (json!({ "simple_query_string": { "query": "x", "fields": ["l.a", "l.e"] } }), vec!["1"]),
        (json!({ "term": { "n.a": "none" } }), vec!["1"]),
        (json!({ "exists": { "field": "ni.a" } }), vec!["1"]),
        (json!({ "term": { "nd.a": "x" } }), vec!["1"]),
        (json!({ "range": { "p.c": { "gte": 100 } } }), vec!["1"]),
        (json!({ "term": { "p.h.n": "serv" } }), vec!["1"]),
        (json!({ "term": { "p.z": "rest" } }), vec!["1"]),
    ] {
        assert_eq!(found(&api, "f", query.clone()).await, ids, "{query}");
    }
    for (query, reason) in [
        (json!({ "wildcard": { "l.a": "D*" } }), "[wildcard] queries are not currently supported on keyed"),
        (json!({ "regexp": { "l.a": "D.*" } }), "[regexp] queries are not currently supported on keyed"),
        (json!({ "match": { "l.a": { "query": "Dat", "fuzziness": 1 } } }), "[fuzzy] queries are not"),
        (json!({ "match_phrase_prefix": { "l.a": "Do" } }), "not on [l._keyed] which is of type [flattened]"),
    ] {
        let why = refused(&api, json!({ "query": query })).await;
        assert!(why.contains(reason), "{query}: {why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn values_are_shown_as_they_were_given() {
    let api = filled().await;
    let body = json!({
        "_source": false, "query": { "ids": { "values": ["1", "3"] } }, "sort": ["_doc"],
        "fields": ["l", "l.b", "l.a", "l.nowhere", "l.*", "s", "s.q", "n", "p.c"],
        "docvalue_fields": ["l.b.c", "nowhere", "ni"],
    });
    let answer = api.ok("POST", "/f/_search", body).await;
    let inner = json!({ "c": [1, 2.5, true, null, "y"], "d.e": "z" });
    let fields = json!({
        "l": [{ "a": "x", "b": inner, "b.c": "w", "e": "" }], "l.b": [inner], "l.a": ["x"],
        "l.b.c": ["1", "2.5", "true", "w", "y"],
        "s": [{ "p": "short" }], "s.q": ["longer one"], "n": [{ "b": "v" }], "p.c": [200, 5], "ni": ["x"],
    });
    assert_eq!(answer["hits"]["hits"][0]["fields"], fields);
    assert_eq!(answer["hits"]["hits"][1]["ignored_field_values"], json!({ "l": [{}] }));
    for (body, reason) in [
        (json!({ "docvalue_fields": ["nd.a"] }), "Can't load fielddata on [nd._keyed]"),
        (json!({ "sort": ["nd.a"] }), "Can't load fielddata on [nd._keyed]"),
        (json!({ "collapse": { "field": "l.a" } }), "[l._keyed] of the type [flattened]"),
        (
            json!({ "fields": [{ "field": "l.a", "format": "x" }] }),
            "[l.a] of type [flattened] doesn't support",
        ),
    ] {
        let why = refused(&api, body.clone()).await;
        assert!(why.contains(reason), "{body}: {why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_that_do_not_fit_are_refused() {
    let api = filled().await;
    for (document, reason) in [
        (json!({ "l": "text" }), "failed to parse field [l] of type [flattened]"),
        (json!({ "l": [{ "a": 1 }, 5] }), "failed to parse field [l] of type [flattened]"),
        (json!({ "s": { "a": { "b": { "c": { "d": 1 } } } } }), "failed to parse"),
        (json!({ "l": { "a\0b": "x" } }), "failed to parse"),
    ] {
        let (status, _, why) = api.refused("PUT", "/f/_doc/9", document.clone()).await;
        assert!(status == 400 && why.contains(reason), "{document}: {why}");
    }
    let given = json!({ "s": { "a": { "b": { "c": 1 } } } });
    api.ok("PUT", "/f/_doc/9?refresh", given).await;
    assert_eq!(found(&api, "f", json!({ "term": { "s.a.b.c": "1" } })).await, ["9"]);
}

/// Whatever is asked of a key has the same answer as of a keyword with the
/// same values, no matter what other keys there are.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_like_a_keyword() {
    let api = Api::new();
    let fields = json!({ "k": { "type": "keyword" }, "l": { "type": "flattened" } });
    api.ok("PUT", "/w", json!({ "mappings": { "properties": fields } })).await;
    let words = ["", "a", "a0", "b", "ba", "Ba", "é", "zz"];
    let mut state = 7u32;
    let mut next = |below: usize| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (state >> 16) as usize % below
    };
    // One of the splits has no values of the key, and one has all others too.
    for (split, most) in [(0, 3), (1, 0), (2, 2), (3, 1)] {
        let mut lines = String::new();
        for doc in 0..20 {
            let mut some = |most: usize| -> Vec<&str> {
                (0..next(most + 1)).map(|_| words[next(words.len())]).collect()
            };
            let mine = some(most);
            let document = json!({
                "k": mine, "l": { "a": mine, "a ": some(2), "Z": some(1), "b": { "a": some(2) } },
            });
            lines += &format!("{{\"index\":{{\"_id\":\"{split}-{doc}\"}}}}\n{document}\n");
        }
        let (status, answer) = api.text("POST", "/w/_bulk?refresh", lines).await;
        assert!(status == 200 && answer.contains("\"errors\":false"), "{answer}");
    }
    let mut bodies: Vec<Value> = [
        json!({ "term": { "FIELD": "a" } }),
        json!({ "terms": { "FIELD": ["a", "zz", "none"] } }),
        json!({ "prefix": { "FIELD": "b" } }),
        json!({ "prefix": { "FIELD": { "value": "B", "case_insensitive": true } } }),
        json!({ "range": { "FIELD": { "gt": "a", "lte": "b" } } }),
        json!({ "range": { "FIELD": { "lt": "a" } } }),
        json!({ "range": { "FIELD": { "gt": "b" } } }),
        json!({ "exists": { "field": "FIELD" } }),
        json!({ "bool": { "must_not": { "exists": { "field": "FIELD" } } } }),
    ]
    .into_iter()
    .map(|query| json!({ "query": { "constant_score": { "filter": query } }, "size": 100 }))
    .collect();
    for agg in [
        json!({ "terms": { "field": "FIELD", "size": 3 } }),
        json!({ "terms": { "field": "FIELD", "order": { "_key": "desc" }, "min_doc_count": 0 } }),
        json!({ "terms": { "field": "FIELD", "include": "b.*", "exclude": ["ba"] } }),
        json!({ "terms": { "field": "FIELD", "include": { "partition": 1, "num_partitions": 3 } } }),
        json!({ "terms": { "field": "FIELD", "missing": "a5" } }),
        json!({ "terms": { "field": "FIELD", "missing": "b" } }),
        json!({ "terms": { "field": "FIELD" }, "aggs": { "n": { "cardinality": { "field": "l.b.a" } } } }),
        json!({ "value_count": { "field": "FIELD" } }),
        json!({ "cardinality": { "field": "FIELD" } }),
        json!({ "cardinality": { "field": "FIELD", "missing": "a5" } }),
        json!({ "missing": { "field": "FIELD" } }),
        json!({ "string_stats": { "field": "FIELD" } }),
        json!({ "rare_terms": { "field": "FIELD", "max_doc_count": 5 } }),
        json!({ "multi_terms": { "terms": [{ "field": "FIELD" }, { "field": "l.b.a" }] } }),
        json!({ "composite": { "size": 4, "sources": [{ "x": { "terms": { "field": "FIELD" } } }] } }),
    ] {
        bodies.push(json!({ "size": 0, "aggs": { "it": agg } }));
        bodies.push(json!({ "size": 0, "query": { "term": { "FIELD": "a" } }, "aggs": { "it": agg } }));
    }
    for sort in [
        json!({ "FIELD": "asc" }),
        json!({ "FIELD": "desc" }),
        json!({ "FIELD": { "order": "asc", "mode": "max", "missing": "_first" } }),
        json!({ "FIELD": { "order": "desc", "mode": "min", "missing": "a5" } }),
    ] {
        let order = json!([sort, { "_doc": "asc" }]);
        bodies.push(json!({ "size": 100, "sort": order, "docvalue_fields": ["FIELD"], "fields": ["FIELD"] }));
        bodies.push(json!({ "size": 9, "sort": [sort], "search_after": ["a5"], "track_total_hits": false }));
    }
    bodies.push(json!({ "size": 100, "sort": ["_doc"], "script_fields": {
        "s": { "script": "String all = ''; for (def one : doc['FIELD']) { all += one + '|' } return all" },
    }}));
    for body in bodies {
        let body = body.to_string();
        let mut answers = Vec::new();
        for field in ["k", "l.a"] {
            let asked = serde_json::from_str(&body.replace("FIELD", field)).unwrap();
            let mut answer = api.ok("POST", "/w/_search?_source=false", asked).await;
            answer.as_object_mut().unwrap().remove("took");
            answer.as_object_mut().unwrap().retain(|key, _| !key.starts_with('_'));
            answers.push(answer.to_string().replace("\"l.a\"", "\"k\""));
        }
        assert!(answers[0].len() > 100, "{body}: {}", answers[0]);
        assert_eq!(answers[0], answers[1], "{body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn values_are_copied_to_keys() {
    let api = Api::new();
    for dynamic in ["true", "false", "strict"] {
        let properties = json!({
            "f": { "type": "flattened" }, "k": { "type": "keyword", "copy_to": ["f.a", "f.b.c"] },
        });
        let index = format!("/c-{dynamic}");
        api.ok("PUT", &index, json!({ "mappings": { "dynamic": dynamic, "properties": properties } })).await;
        api.ok("PUT", &format!("{index}/_doc/1?refresh"), json!({ "k": "x" })).await;
        api.ok("PUT", &format!("{index}/_doc/2?refresh"), json!({ "k": ["y", "z"], "f": { "a": "o" } }))
            .await;
    }
    for (query, ids) in [
        (json!({ "term": { "f.a": "x" } }), &["1"][..]),
        (json!({ "term": { "f.b.c": "z" } }), &["2"]),
        (json!({ "term": { "f": "y" } }), &["2"]),
        (json!({ "exists": { "field": "f.a" } }), &["1", "2"]),
    ] {
        for index in ["c-true", "c-false", "c-strict"] {
            assert_eq!(found(&api, index, query.clone()).await, ids, "{index}: {query}");
        }
    }
    // As in the source, which has no copies.
    let body = json!({ "fields": ["f.a", "f.b.c"], "sort": ["k"] });
    let answer = api.ok("POST", "/c-true/_search", body).await;
    let hits = &answer["hits"]["hits"];
    assert_eq!((&hits[0]["fields"], &hits[1]["fields"]), (&Value::Null, &json!({ "f.a": ["o"] })));
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_go_on_where_one_with_a_field_ends() {
    let api = Api::new();
    let properties = json!({ "k": { "type": "long" }, "w": { "type": "keyword" } });
    let fields = json!({ "f": { "type": "flattened", "properties": properties }, "n": { "type": "long" } });
    let settings = json!({ "mapping.source.mode": "synthetic" });
    api.ok("PUT", "/g", json!({ "settings": settings, "mappings": { "properties": fields } })).await;
    let documents = [
        r#"{"f":{"k":{"z":1}}}"#,
        r#"{"f":{"w":["a",{"z":"u"},["b",{"z":["v"]}]]}}"#,
        r#"{"f.k":{"z":3},"f":{"k":7}}"#,
        r#"{"f":{"w":"web","w.app/name":"web","w.app/version":1.50,"k":[1,{"z":1.5}]}}"#,
    ];
    for (id, document) in documents.iter().enumerate() {
        let (status, answer) = api.text("PUT", &format!("/g/_doc/{}?refresh", id + 1), *document).await;
        assert_eq!(status, 201, "{answer}");
    }
    // What is written again from its source is still all there.
    api.ok("POST", "/g/_update/4?refresh", json!({ "doc": { "n": 1 } })).await;
    for _ in 0..2 {
        for (query, ids) in [
            (json!({ "term": { "f.k.z": 1 } }), &["1"][..]),
            (json!({ "term": { "f.k.z": "1.5" } }), &["4"]),
            (json!({ "range": { "f.k": { "gte": 1 } } }), &["3", "4"]),
            (json!({ "terms": { "f.w": ["a", "b"] } }), &["2"]),
            (json!({ "exists": { "field": "f.w.z" } }), &["2"]),
            (json!({ "term": { "f.w.app/name": "web" } }), &["4"]),
            (json!({ "term": { "f.w.app/version": "1.50" } }), &["4"]),
        ] {
            assert_eq!(found(&api, "g", query.clone()).await, ids, "{query}");
        }
        let expected = json!({
            "f": { "k": 1, "k.z": "1.5", "w": "web", "w.app/name": "web", "w.app/version": "1.50" }, "n": 1,
        });
        assert_eq!(api.get("/g/_doc/4").await["_source"], expected);
        api.ok("POST", "/g/_update_by_query?refresh", Value::Null).await;
    }
}
