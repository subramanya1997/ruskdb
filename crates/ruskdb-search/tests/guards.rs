//! Clauses that keep documents away from the scripts of other clauses. All
//! scripts here fail on a document without a number.

use ruskdb_common::IndexConfig;
use ruskdb_search::SearchResponse;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

/// Documents of which every fourth has no number.
async fn cluster(docs: u32) -> TestCluster {
    let cluster = TestCluster::new();
    let config = json!({ "name": "guarded", "format": 3, "mapping": {
        "properties": {
            "n": { "type": "long" }, "k": { "type": "keyword" }, "t": { "type": "text" },
        },
        "runtime": {
            "made": { "type": "long", "script": { "source": "emit(doc['n'].value)" } },
            "day": { "type": "date", "script": { "source": "if (doc['n'].value == 2) emit(0)" } },
        },
    } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let docs = (0..docs).map(|n| {
        let mut doc = json!({
            "_id": n.to_string(),
            "k": (["a", "b", "c"][n as usize % 3]),
            "t": if n % 5 == 0 { "far away" } else { "away far" },
        });
        if n % 4 != 1 {
            doc["n"] = (1 + n % 3).into();
        }
        doc
    });
    cluster.ingest_docs("guarded", &docs.collect::<Vec<_>>()).await.unwrap();
    cluster
}

/// Clauses that run a script, each with one that finds the same without.
fn clauses() -> Vec<(Value, Value)> {
    let two = json!({ "term": { "n": 2 } });
    let more = json!({ "range": { "n": { "gte": 2 } } });
    let script = json!({ "script": { "script": "doc['n'].value == 2" } });
    let scored = json!({ "source": "doc['n'].value" });
    let none = json!({ "term": { "k": "none" } });
    vec![
        (script.clone(), two.clone()),
        (json!({ "term": { "made": 2 } }), two.clone()),
        (json!({ "constant_score": { "filter": script } }), two.clone()),
        (json!({ "dis_max": { "queries": [none, script] } }), two.clone()),
        (json!({ "bool": { "should": [script, none] } }), two.clone()),
        (json!({ "boosting": { "positive": script, "negative": none, "negative_boost": 0.5 } }), two.clone()),
        (json!({ "distance_feature": { "field": "day", "origin": 0, "pivot": "1d" } }), two),
        (
            json!({ "script_score": { "query": { "match_all": {} }, "script": scored, "min_score": 2 } }),
            more.clone(),
        ),
        (json!({ "function_score": { "script_score": { "script": scored }, "min_score": 2 } }), more.clone()),
        (
            json!({ "function_score": { "field_value_factor": { "field": "made" }, "min_score": 2 } }),
            more.clone(),
        ),
        (
            json!({ "terms_set": { "k": {
                "terms": ["a", "b", "c"],
                "minimum_should_match_script": { "source": "doc['n'].value == 1 ? 2 : 1" },
            } } }),
            more,
        ),
    ]
}

/// Ways to say which documents a clause is about.
fn guards(clause: &Value) -> Vec<Value> {
    let has = json!({ "exists": { "field": "n" } });
    let (b, text) = (json!({ "term": { "k": "b" } }), json!({ "match_phrase": { "t": "away far" } }));
    let hidden = json!({ "bool": { "must_not": { "bool": { "must_not": has } } } });
    let few = json!({ "ids": { "values": ["1", "2", "4", "7", "9", "11"] } });
    let of = |bool: Value| json!({ "bool": bool });
    vec![
        of(json!({ "filter": [has, clause] })),
        of(json!({ "filter": [clause, has] })),
        of(json!({ "filter": [has, b, clause] })),
        of(json!({ "must": [clause, text, has] })),
        of(json!({ "filter": [has, few, clause] })),
        of(json!({ "filter": [hidden, clause] })),
        of(json!({ "filter": clause, "must_not": of(json!({ "must_not": has })) })),
        of(json!({ "filter": has, "must_not": clause })),
        of(json!({ "must": b, "filter": has, "should": clause })),
        of(json!({ "filter": has, "should": [clause, b], "minimum_should_match": 1 })),
        of(json!({ "filter": has, "should": [clause, b, text], "minimum_should_match": 2 })),
        of(json!({ "should": [has, clause], "minimum_should_match": 2 })),
        of(json!({ "filter": [has, of(json!({ "filter": [b, of(json!({ "must": clause }))] }))] })),
        of(json!({ "filter": [has, of(json!({ "should": [clause, b] }))] })),
        of(json!({ "filter": [has, json!({ "dis_max": { "queries": [clause, b] } })] })),
        json!({ "script_score": {
            "query": of(json!({ "filter": [has, clause] })), "script": { "source": "doc['n'].value" },
        } }),
    ]
}

async fn search(cluster: &TestCluster, body: Value) -> SearchResponse {
    cluster.search("guarded", body.clone()).await.unwrap_or_else(|error| panic!("{body}: {error}"))
}

async fn found(cluster: &TestCluster, query: &Value) -> Vec<String> {
    let all = search(cluster, json!({ "query": query, "size": 200 })).await;
    let mut ids: Vec<String> = all.hits.iter().map(|hit| hit.id.clone()).collect();
    ids.sort();
    ids
}

/// Uses a query in several other ways, all of which have to find as many.
async fn check_elsewhere(cluster: &TestCluster, query: &Value, count: u64) {
    let search = |body| search(cluster, body);
    let has = json!({ "exists": { "field": "n" } });
    let counted = cluster.search.count("guarded", Some(query.clone())).await.unwrap();
    assert_eq!(counted, count, "counted for {query}");
    let in_order = search(json!({ "query": query, "size": 200, "sort": "_doc" })).await;
    assert_eq!(in_order.hits.len() as u64, count, "in order for {query}");
    let filters = json!({ "size": 0, "query": has, "aggs": {
        "one": { "filter": query },
        "each": { "filters": { "filters": { "it": query, "other": { "term": { "k": "a" } } } } },
    } });
    let aggs = serde_json::to_value(search(filters).await.aggregations).unwrap();
    assert_eq!(aggs["one"]["doc_count"], count, "a filter that is {query}");
    assert_eq!(aggs["each"]["buckets"]["it"]["doc_count"], count, "one of the filters is {query}");
    let named = json!({ "bool": { "must": query, "_name": "it" } });
    let body =
        json!({ "size": 200, "query": { "bool": { "filter": has, "should": named } }, "post_filter": query });
    let after = search(body).await;
    assert_eq!(after.hits.len() as u64, count, "afterwards for {query}");
    assert!(after.hits.iter().all(|hit| hit.matched_queries == Some(json!(["it"]))), "{query}");
    let again = json!({ "window_size": 200, "query": { "rescore_query": query } });
    let again = search(json!({ "size": 200, "query": has, "rescore": again })).await;
    let better = again.hits.iter().filter(|hit| hit.score.unwrap() > 1.0).count();
    assert!(better as u64 <= count, "again for {query}");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_see_only_what_other_clauses_let_through() {
    for docs in [3, 125] {
        let cluster = cluster(docs).await;
        for (script, plain) in clauses() {
            for (guarded, wanted) in guards(&script).into_iter().zip(guards(&plain)) {
                let ids = found(&cluster, &guarded).await;
                assert_eq!(ids, found(&cluster, &wanted).await, "{guarded}");
                check_elsewhere(&cluster, &guarded, ids.len() as u64).await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn functions_and_demotions_ask_about_matches_only() {
    let cluster = cluster(125).await;
    let has = json!({ "exists": { "field": "n" } });
    let script = json!({ "script": { "script": "doc['n'].value == 2" } });
    let weighed =
        json!({ "function_score": { "query": has, "functions": [{ "filter": script, "weight": 3 }] } });
    let demoted = json!({ "boosting": { "positive": has, "negative": script, "negative_boost": 0.5 } });
    for (query, twos) in [(weighed, 3.0), (demoted, 0.5)] {
        let found = cluster.search("guarded", json!({ "query": query, "size": 200 })).await.unwrap();
        assert_eq!(found.hits.len(), 94);
        for hit in found.hits {
            let is_two = hit.id.parse::<u32>().unwrap() % 3 == 1;
            assert_eq!(hit.score, Some(if is_two { twos } else { 1.0 }), "{}", hit.id);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_without_a_guard_fails() {
    let cluster = cluster(3).await;
    for (script, _) in clauses() {
        assert!(cluster.search("guarded", json!({ "query": script })).await.is_err(), "{script}");
    }
}

/// Documents with objects. Every fourth has none with a number.
async fn with_objects() -> TestCluster {
    let cluster = TestCluster::new();
    let config = json!({ "name": "guarded", "format": 3, "mapping": { "properties": {
        "whole": { "type": "boolean" },
        "o": { "type": "nested", "properties": {
            "n": { "type": "long" }, "k": { "type": "keyword" },
            "p": { "type": "nested", "properties": { "m": { "type": "long" } } },
        } },
    } } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let docs = (0..60).map(|i| {
        let object = |j: u32| match i % 4 {
            1 => json!({ "k": "a", "p": [{}, {}] }),
            _ => json!({ "n": (i + j) % 4, "k": "b", "p": [{ "m": (i + j) % 5 }, { "m": (i + j + 1) % 5 }] }),
        };
        let objects: Vec<Value> = (0..1 + i % 3).map(object).collect();
        json!({ "_id": i.to_string(), "whole": i % 4 != 1, "o": objects })
    });
    cluster.ingest_docs("guarded", &docs.collect::<Vec<_>>()).await.unwrap();
    cluster
}

/// What a script is asked about objects, with a query that finds the same.
fn about_objects() -> Vec<(Value, Value)> {
    let nested = |path: &str, mode: &str, query: &Value| {
        let query = json!({ "constant_score": { "filter": query } });
        json!({ "nested": { "path": path, "score_mode": mode, "query": query } })
    };
    let script = |source: &str| json!({ "script": { "script": source } });
    let (two, is_two) = (json!({ "term": { "o.n": 2 } }), script("doc['o.n'].value == 2"));
    let (one, is_one) = (json!({ "term": { "o.p.m": 1 } }), script("doc['o.p.m'].value == 1"));
    let more = json!({ "range": { "o.n": { "gte": 2 } } });
    let source = json!({ "source": "doc['o.n'].value" });
    let scored = json!({ "function_score": { "script_score": { "script": source }, "min_score": 2 } });
    let mut pairs = vec![(nested("o", "max", &scored), nested("o", "max", &more))];
    for mode in ["none", "sum", "avg"] {
        pairs.push((nested("o", mode, &is_two), nested("o", mode, &two)));
        pairs.push((nested("o.p", mode, &is_one), nested("o.p", mode, &one)));
        let deep = |query: &Value| nested("o", mode, &nested("o.p", mode, query));
        pairs.push((deep(&is_one), deep(&one)));
    }
    pairs
}

#[tokio::test]
async fn scripts_see_no_objects_of_documents_that_are_left_out() {
    let cluster = with_objects().await;
    let whole = json!({ "term": { "whole": true } });
    for (asking, plain) in about_objects() {
        let ways = |clause: &Value| {
            [
                json!({ "filter": [whole, clause] }),
                json!({ "must": [clause, whole] }),
                json!({ "filter": whole, "must_not": clause }),
                json!({ "filter": whole, "should": clause }),
            ]
        };
        for (asking, plain) in ways(&asking).into_iter().zip(ways(&plain)) {
            let hits = async |query: Value| {
                let body = json!({ "query": { "bool": query }, "size": 60, "sort": ["_score", "_doc"] });
                let found = search(&cluster, body).await;
                found.hits.iter().map(|hit| (hit.id.clone(), hit.score)).collect::<Vec<_>>()
            };
            let what = asking.to_string();
            let found = hits(asking).await;
            assert!(!found.is_empty() && found == hits(plain).await, "{what}: {found:?}");
        }
        // Without the guard they are seen, and the script says so.
        let body = json!({ "query": asking });
        assert!(cluster.search("guarded", body).await.is_err(), "{asking}");
    }
}

#[tokio::test]
async fn shown_objects_are_those_of_hits() {
    let cluster = with_objects().await;
    let whole = json!({ "term": { "whole": true } });
    for sort in [json!(["_score"]), json!([{ "o.n": "asc" }])] {
        let shown = |query: Value| {
            let inner = json!({ "sort": sort, "size": 9 });
            let nested = json!({ "nested": { "path": "o", "query": query, "inner_hits": inner } });
            let query = json!({ "bool": { "filter": [whole, nested] } });
            let body = json!({ "query": query, "size": 60, "sort": ["_doc"] });
            let cluster = &cluster;
            async move {
                let found = search(cluster, body).await;
                found.hits.iter().map(|hit| format!("{:?}", hit.inner)).collect::<Vec<_>>()
            }
        };
        let asked = shown(json!({ "script": { "script": "doc['o.n'].value == 2" } })).await;
        let plain = shown(json!({ "constant_score": { "filter": { "term": { "o.n": 2 } } } })).await;
        assert!(!asked.is_empty());
        assert_eq!(asked, plain);
    }
}
