//! What a search may ask for, through the REST API: over several splits and
//! indexes, page after page.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request};
use ruskdb_server::{Node, NodeConfig, api};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Api {
    router: Router,
    _scratch: tempfile::TempDir,
}

impl Api {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::in_memory(scratch.path());
        config.ingest.commit_interval = Duration::from_millis(2);
        config.ingest.writer_threads = 1;
        config.ingest.writer_memory_bytes = 32 << 20;
        config.ingest.compaction = None;
        config.search.manifest_staleness = Duration::ZERO;
        Self { router: api::router(Node::open(config).unwrap()), _scratch: scratch }
    }

    async fn call(&self, method: Method, path: &str, body: String) -> (u16, Value) {
        let request = Request::builder().method(method).uri(path).body(Body::from(body)).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn create(&self, index: &str, body: Value) {
        let (status, answer) = self.call(Method::PUT, &format!("/{index}"), body.to_string()).await;
        assert_eq!(status, 200, "{answer}");
    }

    /// Writes documents with their place in the list for an id, those of
    /// each list into a split of their own.
    async fn fill(&self, index: &str, splits: &[Vec<Value>]) {
        let mut id = 0;
        for documents in splits {
            let mut lines = String::new();
            for document in documents {
                lines.push_str(&format!("{}\n{document}\n", json!({ "index": { "_id": id.to_string() } })));
                id += 1;
            }
            let (_, answer) = self.call(Method::POST, &format!("/{index}/_bulk"), lines).await;
            assert_eq!(answer["errors"], false, "{answer}");
        }
    }

    async fn refused(&self, path: &str, body: Value) -> (u16, Value) {
        let (status, answer) = self.call(Method::POST, path, body.to_string()).await;
        assert_ne!(status, 200, "{answer}");
        (status, answer)
    }

    async fn search(&self, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(Method::POST, path, body.to_string()).await;
        assert_eq!(status, 200, "{body}: {answer}");
        answer
    }

    /// The ids of every hit, taking pages of `size` with `search_after`.
    async fn paged(&self, path: &str, mut body: Value, size: usize) -> Vec<String> {
        let mut out = Vec::new();
        body["size"] = size.into();
        for _ in 0..100 {
            let answer = self.search(path, body.clone()).await;
            let Some(last) = hits(&answer).last() else { return out };
            body["search_after"] = last["sort"].clone();
            out.extend(ids(&answer));
        }
        panic!("the pages never end: {body}")
    }
}

fn hits(answer: &Value) -> &Vec<Value> {
    answer["hits"]["hits"].as_array().unwrap()
}

fn ids(answer: &Value) -> Vec<String> {
    hits(answer).iter().map(|hit| hit["_id"].as_str().unwrap().to_string()).collect()
}

fn scores(answer: &Value) -> Vec<f64> {
    hits(answer).iter().map(|hit| hit["_score"].as_f64().unwrap()).collect()
}

fn mapping(properties: Value) -> Value {
    json!({ "mappings": { "properties": properties } })
}

#[tokio::test]
async fn everything_keeps_its_score_next_to_a_filter() {
    let api = Api::new();
    api.create("a", mapping(json!({ "n": { "type": "long" }, "t": { "type": "text" } }))).await;
    api.fill("a", &[(0..6).map(|n| json!({ "n": n, "t": "word" })).collect()]).await;
    let filter = json!({ "range": { "n": { "gte": 2 } } });
    let all = json!({ "match_all": {} });
    for (body, score) in [
        (json!({ "post_filter": filter }), 1.0),
        (json!({ "query": all, "post_filter": filter }), 1.0),
        (json!({ "query": { "bool": { "must": [all], "filter": [filter] } } }), 1.0),
        (json!({ "query": { "bool": { "must": [all, all], "filter": [filter] } } }), 2.0),
        (json!({ "query": { "bool": { "must": [all, { "constant_score": { "filter": filter } }] } } }), 2.0),
        (json!({ "query": { "bool": { "must": [filter], "should": [all] } } }), 2.0),
        (json!({ "query": { "bool": { "filter": [filter], "must_not": [{ "term": { "n": 9 } }] } } }), 0.0),
    ] {
        let answer = api.search("/a/_search", body.clone()).await;
        assert_eq!(scores(&answer), [score; 4], "{body}");
        assert_eq!(answer["hits"]["max_score"], score, "{body}");
        let mut enough = body;
        enough["min_score"] = json!(0.5);
        assert_eq!(hits(&api.search("/a/_search", enough).await).len(), if score > 0.5 { 4 } else { 0 });
    }
}

#[tokio::test]
async fn pages_go_on_where_the_last_one_ended() {
    let api = Api::new();
    let fields = json!({
        "f": { "type": "float" }, "h": { "type": "half_float" }, "d": { "type": "double" },
        "n": { "type": "long" }, "ts": { "type": "date" },
    });
    let mut index = mapping(fields);
    index["settings"] = json!({ "timestamp_field": "ts" });
    api.create("p", index).await;
    let document = |n: u64| {
        let value = 1.1 + (n / 2) as f64 / 10.0;
        let mut document = json!({ "f": value, "h": value, "d": value, "n": n });
        if n % 3 != 2 {
            document["ts"] = json!(1_700_000_000_000 + n * 1000);
        }
        document
    };
    api.fill(
        "p",
        &[(0..4).map(document).collect(), (4..8).map(document).collect(), (8..12).map(document).collect()],
    )
    .await;
    for field in ["f", "h", "d", "ts"] {
        for order in ["asc", "desc"] {
            let sort = json!({ "sort": [{ field: order }, { "n": "asc" }] });
            let mut whole = sort.clone();
            whole["size"] = json!(20);
            let whole = ids(&api.search("/p/_search", whole).await);
            assert_eq!(whole.len(), 12);
            for size in [1, 2, 5] {
                assert_eq!(
                    api.paged("/p/_search", sort.clone(), size).await,
                    whole,
                    "{field} {order} {size}"
                );
            }
        }
    }
}

#[tokio::test]
async fn whole_numbers_and_others_have_one_order() {
    let api = Api::new();
    let near = 1i64 << 60;
    for n in 0..8 {
        let name = format!("mixed-{n}");
        let kind = if n % 2 == 0 { "long" } else { "double" };
        api.create(&name, mapping(json!({ "v": { "type": kind } }))).await;
        api.fill(&name, &[(0..40).map(|i| json!({ "v": near + (i * 37 + n * 11) % 300 })).collect()]).await;
    }
    for size in [10, 200, 320] {
        let answer = api.search("/mixed-*/_search", json!({ "size": size, "sort": ["v"] })).await;
        assert_eq!(hits(&answer).len(), size);
    }
}

#[tokio::test]
async fn totals_are_told_as_asked() {
    let api = Api::new();
    api.create("t", mapping(json!({ "k": { "type": "keyword" } }))).await;
    api.fill("t", &[(0..10).map(|n| json!({ "k": format!("k{}", n % 3) })).collect()]).await;
    let body = json!({ "size": 0, "aggs": { "k": { "terms": { "field": "k" } } } });
    let total = |answer: Value| answer["hits"].get("total").cloned();
    assert_eq!(total(api.search("/t/_search", body.clone()).await).unwrap()["value"], 10);
    let as_int = api.search("/t/_search?rest_total_hits_as_int=true", body.clone()).await;
    assert_eq!(total(as_int).unwrap(), 10);
    assert_eq!(total(api.search("/t/_search?track_total_hits=false", body.clone()).await), None);
    let some = total(api.search("/t/_search?track_total_hits=5", body).await).unwrap();
    assert_eq!(some, json!({ "value": 5, "relation": "gte" }));
}

#[tokio::test]
async fn a_small_window_does_not_concern_documents_by_id() {
    let api = Api::new();
    api.create("w", json!({ "settings": { "index.max_result_window": 3 } })).await;
    api.fill("w", &[(0..6).map(|n| json!({ "n": n })).collect()]).await;
    let found = api.search("/w/_mget", json!({ "ids": ["0", "1", "2", "3", "4", "5"] })).await;
    assert!(found["docs"].as_array().unwrap().iter().all(|doc| doc["found"] == true), "{found}");
    api.refused("/w/_search", json!({ "size": 4 })).await;
    // A page far larger than the index needs no room for what is not there.
    api.create("wide", json!({ "settings": { "index.max_result_window": i32::MAX } })).await;
    api.fill("wide", &[(0..6).map(|n| json!({ "n": n })).collect()]).await;
    for sort in [json!(["_score"]), json!(["n"]), json!([{ "n": "desc" }, "_doc"])] {
        let answer = api.search("/wide/_search", json!({ "size": 2_000_000_000, "sort": sort })).await;
        assert_eq!(hits(&answer).len(), 6);
    }
    assert_eq!(hits(&api.search("/wide/_search", json!({ "size": 2_000_000_000 })).await).len(), 6);
}

#[tokio::test]
async fn aliases_and_patterns_can_be_boosted() {
    let api = Api::new();
    for name in ["one", "two", "three"] {
        api.create(name, json!({ "aliases": { format!("the-{name}"): {} } })).await;
        api.fill(name, &[vec![json!({ "n": 1 })]]).await;
    }
    let body = json!({ "indices_boost": [{ "the-one": 5 }, { "t*": 2 }, { "two": 9 }] });
    let answer = api.search("/one,two,three/_search", body).await;
    let found =
        |index: &str| hits(&answer).iter().find(|hit| hit["_index"] == index).unwrap()["_score"].clone();
    assert_eq!((found("one"), found("two"), found("three")), (json!(5.0), json!(2.0), json!(2.0)));
    let body = json!({ "indices_boost": [{ "nix": 5 }] });
    assert_eq!(api.refused("/one/_search", body.clone()).await.0, 404);
    api.search("/one/_search?ignore_unavailable=true", body).await;
}

#[tokio::test]
async fn a_search_that_must_be_whole_says_if_it_is_not() {
    let api = Api::new();
    api.create("l", mapping(json!({ "k": { "type": "keyword" }, "n": { "type": "long" } }))).await;
    api.create("m", mapping(json!({ "k": { "type": "keyword" } }))).await;
    api.fill("l", &[(0..3).map(|n| json!({ "k": "a", "n": n })).collect()]).await;
    api.fill("m", &[vec![json!({ "k": "a" })]]).await;
    let late = json!({ "timeout": "1nanos", "query": { "term": { "k": "a" } } });
    assert_eq!(api.search("/l/_search", late.clone()).await["timed_out"], true);
    let (status, answer) = api.refused("/l/_search?allow_partial_search_results=false", late).await;
    assert_eq!(
        (status, &answer["error"]["root_cause"][0]["type"]),
        (429, &json!("search_timeout_exception"))
    );
    let groups = json!({
        "collapse": { "field": "k", "inner_hits": { "name": "more", "sort": [{ "n": "asc" }] } },
    });
    api.search("/l,m/_search", groups.clone()).await;
    assert_eq!(api.refused("/l,m/_search?allow_partial_search_results=false", groups).await.0, 400);
}

#[tokio::test]
async fn hits_tell_how_they_came_about() {
    let api = Api::new();
    api.create("e", mapping(json!({ "t": { "type": "text" }, "n": { "type": "long" } }))).await;
    let document =
        |n: usize| json!({ "t": format!("word{} {}", " word".repeat(n % 4), "x ".repeat(n)), "n": n });
    api.fill("e", &[(0..5).map(document).collect(), (5..10).map(document).collect()]).await;
    let body = json!({
        "query": { "bool": {
            "must": [{ "match": { "t": { "query": "word", "_name": "word" } } }],
            "should": [
                { "range": { "n": { "lt": 4, "_name": "small" } } },
                { "wildcard": { "t": { "value": "x*", "_name": "x" } } },
            ],
        } },
        "rescore": { "window_size": 4, "query": {
            "rescore_query": { "range": { "n": { "gte": 5 } } },
            "query_weight": 0.5, "rescore_query_weight": 3,
        } },
        "explain": true,
    });
    let answer = api.search("/e/_search", body).await;
    assert_eq!(hits(&answer).len(), 10);
    for hit in hits(&answer) {
        let n: usize = hit["_id"].as_str().unwrap().parse().unwrap();
        let mut names = Vec::from_iter((n < 4).then_some("small"));
        names.extend(["word", "x"].into_iter().take(if n > 0 { 2 } else { 1 }));
        assert_eq!(hit["matched_queries"], json!(names), "{n}");
        let (score, told) = (hit["_score"].as_f64().unwrap(), hit["_explanation"]["value"].as_f64().unwrap());
        assert!((score - told).abs() < 1e-5, "{n}: {score} {told}");
    }
    // Only as many as the window has room for got the bonus.
    let raised = scores(&answer).into_iter().filter(|score| *score >= 3.0).count();
    assert!((1..=4).contains(&raised), "{raised}");
}

#[tokio::test]
async fn long_lists_of_paths_and_fields_take_no_time() {
    let api = Api::new();
    api.create("c", json!({})).await;
    let wide = |n: usize| {
        Value::Object((0..200).map(|key| (format!("f{key}"), json!({ "a": { "b": n } }))).collect())
    };
    api.fill("c", &[(0..20).map(wide).collect()]).await;
    let began = std::time::Instant::now();
    let path = ["**.a*"; 21].concat().replace("a*", "a*.");
    let paths = vec![format!("hits.{}b", path.trim_end_matches('.')); 100].join(",");
    api.search(&format!("/c/_search?filter_path={paths}"), json!({ "size": 20 })).await;
    let fields: Vec<String> = (0..300).map(|n| format!("*{}", "*".repeat(n % 5))).collect();
    let answer = api.search("/c/_search", json!({ "size": 1, "_source": false, "fields": fields })).await;
    assert_eq!(hits(&answer)[0]["fields"].as_object().unwrap().len(), 200);
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
}

#[tokio::test]
async fn numbers_are_kept_exactly() {
    let api = Api::new();
    api.create("x", mapping(json!({ "d": { "type": "double" } }))).await;
    // Values that a quick way to read numbers gets wrong in the last digit.
    let values =
        [0.1 + 0.2, 5e-324, 1.7976931348623157e308, 123456789.01234567, 7.205759403792794e16, 3.3e-21];
    api.fill("x", &[values.iter().map(|value| json!({ "d": value })).collect()]).await;
    let answer = api.search("/x/_search", json!({ "sort": ["_doc", "d"] })).await;
    let shown: Vec<f64> = hits(&answer).iter().map(|hit| hit["sort"][1].as_f64().unwrap()).collect();
    assert_eq!(shown, values);
}

#[tokio::test]
async fn zeros_and_missing_dates_have_their_place() {
    let api = Api::new();
    api.create("z", mapping(json!({ "d": { "type": "double" }, "at": { "type": "date_nanos" } }))).await;
    let of = |d: f64| json!({ "d": d });
    api.fill(
        "z",
        &[vec![of(0.0), of(-0.0), of(-1.0)], vec![of(-0.0), json!({ "at": "2024-01-01" }), of(0.0)]],
    )
    .await;
    let sort =
        json!({ "sort": [{ "d": "asc" }, "_doc"], "size": 5, "query": { "exists": { "field": "d" } } });
    let order = ids(&api.search("/z/_search", sort).await);
    assert_eq!(order[0], "2");
    assert_eq!(
        std::collections::BTreeSet::from_iter(&order[1..3]),
        ["1".into(), "3".into()].iter().collect()
    );
    let dates = json!({ "sort": [{ "at": { "order": "asc", "missing": "_first" } }], "size": 6 });
    let dates = api.search("/z/_search", dates).await;
    assert_eq!((&hits(&dates)[0]["sort"], ids(&dates)[5].as_str()), (&json!([0]), "4"));
}
