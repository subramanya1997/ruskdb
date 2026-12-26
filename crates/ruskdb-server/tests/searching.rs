//! What a search may ask for, through the REST API: over several splits and
//! indexes, page after page. And what else there is to ask about queries.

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

    /// Creates an index of so many documents in one split.
    async fn index(&self, index: &str, properties: Value, documents: &[Value]) {
        self.create(index, mapping(properties)).await;
        self.fill(index, &[documents.to_vec()]).await;
    }

    /// Calls what has to succeed.
    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method.parse().unwrap(), path, text_of(body)).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    /// The status and reason of an error.
    async fn refusal(&self, method: &str, path: &str, body: Value) -> (u16, String) {
        let (status, answer) = self.call(method.parse().unwrap(), path, text_of(body)).await;
        assert!(status >= 400, "{method} {path}: {status} {answer}");
        (status, answer["error"]["reason"].as_str().unwrap_or_default().to_string())
    }
}

/// A body as it is sent: nothing, lines or JSON.
fn text_of(body: Value) -> String {
    match body {
        Value::Null => String::new(),
        Value::String(lines) => lines,
        body => body.to_string(),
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
async fn numbers_are_sorted_with_dates() {
    let api = Api::new();
    let fields = [
        ("dates", "date", vec![json!(1_700_000_000_000u64), json!(4)]),
        ("longs", "long", vec![json!(3), json!(7)]),
        ("doubles", "double", vec![json!(1.5), json!(6.9)]),
        ("large", "unsigned_long", vec![json!(u64::MAX), json!(5), json!(u64::MAX - 2)]),
    ];
    for (name, kind, values) in fields {
        api.create(name, json!({ "mappings": { "properties": { "v": { "type": kind } } } })).await;
        api.fill(name, &[values.into_iter().map(|v| json!({ "v": v })).collect()]).await;
    }
    let sorted = async |indexes: &str, numeric_type: &str| {
        let sort = json!([{ "v": { "order": "asc", "numeric_type": numeric_type } }]);
        let answer = api.search(&format!("/{indexes}/_search"), json!({ "sort": sort })).await;
        json!(hits(&answer).iter().map(|hit| hit["sort"][0].clone()).collect::<Vec<_>>())
    };
    assert_eq!(sorted("longs,dates", "date").await, json!([3, 4, 7, 1_700_000_000_000u64]));
    assert_eq!(sorted("doubles,longs,dates", "date").await, json!([1, 3, 4, 6, 7, 1_700_000_000_000u64]));
    for numeric_type in ["long", "date"] {
        assert_eq!(sorted("large", numeric_type).await, json!([5, u64::MAX - 2, u64::MAX]));
    }
    let nanos = json!({ "sort": [{ "v": { "numeric_type": "date_nanos" } }] });
    assert_eq!(api.refused("/longs/_search", nanos).await.0, 400);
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
    // What is kept of a split for aggregations goes by the scores, too.
    for (boost, best) in [(1.0, "one"), (5.0, "two"), (1.0, "one"), (7.0, "two")] {
        let aggs = json!({ "best": { "top_hits": { "size": 1 } } });
        let body = json!({ "size": 0, "indices_boost": [{ "two": boost }], "aggs": aggs });
        let answer = api.search("/one,two/_search", body).await;
        let hit = &answer["aggregations"]["best"]["hits"]["hits"][0];
        assert_eq!((&hit["_index"], &hit["_score"]), (&json!(best), &json!(boost)));
    }
    let body = json!({ "indices_boost": [{ "nix": 5 }] });
    assert_eq!(api.refused("/one/_search", body.clone()).await.0, 404);
    api.search("/one/_search?ignore_unavailable=true", body).await;
    let body = json!({ "indices_boost": [{ "nix": 5 }, { "far:one": 2 }] });
    let (status, reason) = api.refusal("POST", "/one/_search?ignore_unavailable=true", body).await;
    assert!(status == 400 && reason.contains("remote indices were requested: [far:one]"), "{reason}");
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
        "rescore": { "window_size": 7, "query": {
            "rescore_query": { "range": { "n": { "gte": 5 } } },
            "query_weight": 0.5, "rescore_query_weight": 3,
        } },
        "explain": true,
    });
    let answer = api.search("/e/_search", body).await;
    assert_eq!(hits(&answer).len(), 10);
    for hit in hits(&answer) {
        let n: usize = hit["_id"].as_str().unwrap().parse().unwrap();
        // As a hash table of Java has them.
        let names = [("small", n < 4), ("x", n > 0), ("word", true)];
        let names: Vec<&str> = names.into_iter().filter(|(_, fits)| *fits).map(|(name, _)| name).collect();
        assert_eq!(hit["matched_queries"], json!(names), "{n}");
        let (score, told) = (hit["_score"].as_f64().unwrap(), hit["_explanation"]["value"].as_f64().unwrap());
        assert!((score - told).abs() < 1e-5, "{n}: {score} {told}");
    }
    // Only as many as the window has room for got the bonus, after the four
    // that the query itself puts first.
    let raised = scores(&answer).into_iter().filter(|score| *score >= 3.0).count();
    assert!((2..=3).contains(&raised), "{raised}");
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

#[tokio::test]
async fn pages_in_the_order_of_documents_span_indexes() {
    let api = Api::new();
    for name in ["one", "two"] {
        api.create(name, json!({})).await;
        api.fill(name, &[(0..4).map(|n| json!({ "n": n })).collect(), vec![json!({ "n": 4 })]]).await;
    }
    for size in [1, 2, 3, 10] {
        let found = api.paged("/one,two/_search", json!({ "sort": ["_shard_doc"] }), size).await;
        assert_eq!(found, ["0", "1", "2", "3", "4", "0", "1", "2", "3", "4"], "{size}");
    }
}

#[tokio::test]
async fn searches_end_after_so_many_matches_of_an_index() {
    let api = Api::new();
    for name in ["one", "two"] {
        api.create(name, mapping(json!({ "n": { "type": "long" } }))).await;
        let split = |from: i64| (from..from + 3).map(|n| json!({ "n": n })).collect();
        api.fill(name, &[split(0), split(3), split(6)]).await;
    }
    let few = json!({ "query": { "range": { "n": { "gte": 1 } } }, "sort": ["n"], "aggs": { "n": { "max": { "field": "n" } } } });
    for (first, last) in [(1, 1), (2, 2), (4, 4), (7, 7)] {
        let answer = api.search(&format!("/one/_search?terminate_after={first}"), few.clone()).await;
        assert_eq!(hits(&answer).len(), first);
        assert_eq!(answer["hits"]["total"]["value"], first);
        assert_eq!(answer["aggregations"]["n"]["value"], f64::from(last));
        assert_eq!(answer["terminated_early"], true);
        let body = json!({ "query": few["query"] });
        let answer = api.search(&format!("/one,two/_count?terminate_after={first}"), body).await;
        assert_eq!(answer["count"], 2 * first);
    }
    let answer = api.search("/one/_search?terminate_after=8", few).await;
    assert_eq!((hits(&answer).len(), &answer["terminated_early"]), (8, &json!(false)));
    // How many there are in all is known without looking.
    let answer = api.search("/one/_search?terminate_after=4", json!({})).await;
    assert_eq!((hits(&answer).len(), &answer["hits"]["total"]["value"]), (4, &json!(9)));
}

#[tokio::test]
async fn small_things_are_as_in_elasticsearch() {
    let api = Api::new();
    let fields = json!({
        "d": { "type": "double" }, "k": { "type": "keyword" }, "t": { "type": "text" },
        "date": { "type": "date" },
    });
    api.create("s", mapping(fields)).await;
    let documents = [
        json!({ "d": 0.0, "k": "a", "t": "x y", "date": "2024-03-05" }),
        json!({ "d": -0.0, "k": "a", "t": "x" }),
        json!({ "d": 1.0, "k": "b", "t": "y" }),
    ];
    api.fill("s", &documents.map(|document| vec![document])).await;
    let sorted = api.search("/s/_search", json!({ "sort": ["d"] })).await;
    assert_eq!(ids(&sorted), ["1", "0", "2"]);

    let body = json!({
        "query": { "term": { "date": "2024-03-05" } },
        "fields": [{ "field": "date", "format": "MM" }],
        "docvalue_fields": [{ "field": "date", "format": "yyyy" }, "k"],
    });
    let answer = api.search("/s/_search", body).await;
    assert_eq!(hits(&answer)[0]["fields"], json!({ "date": ["03"], "k": ["a"] }));

    let named = |word: &str| json!({ "match": { "t": { "query": word, "_name": "q" } } });
    let body = json!({ "query": { "bool": { "should": [named("x"), named("y")] } }, "sort": ["_doc"] });
    let answer = api.search("/s/_search", body).await;
    let matched: Vec<bool> = hits(&answer).iter().map(|hit| hit["matched_queries"].is_array()).collect();
    assert_eq!(matched, [true, false, true]);

    // Groups are shown with what scores less than hits have to.
    let same = |filter: Value, boost: f64| json!({ "constant_score": { "filter": filter, "boost": boost } });
    let clauses = [same(json!({ "match_all": {} }), 0.25), same(json!({ "term": { "t": "y" } }), 1.0)];
    let body = json!({
        "query": { "bool": { "should": clauses } },
        "min_score": 0.5,
        "collapse": { "field": "k", "inner_hits": { "name": "all" } },
    });
    let answer = api.search("/s/_search", body).await;
    assert_eq!(ids(&answer), ["0", "2"]);
    assert_eq!(ids(&hits(&answer)[0]["inner_hits"]["all"]), ["0", "1"]);
}

#[tokio::test]
async fn scrolls_and_points_in_time() {
    let api = Api::new();
    let numbers: Vec<Value> = (0..5).map(|n| json!({ "n": 10 - n })).collect();
    api.index("a", json!({ "n": { "type": "long" } }), &numbers).await;

    let first = api.ok("POST", "/a/_search?scroll=1m&size=2&sort=n&rest_total_hits_as_int", json!({})).await;
    assert_eq!(ids(&first), ["4", "3"]);
    assert_eq!(&first["hits"]["total"], &json!(5));
    assert_eq!(first["hits"]["hits"][0]["sort"], json!([6]));
    let body = json!({ "scroll": "1m", "scroll_id": first["_scroll_id"] });
    let second = api.ok("POST", "/_search/scroll", body).await;
    assert_eq!(ids(&second), ["2", "1"]);
    assert_eq!(&second["hits"]["total"]["value"], &json!(5));
    let id = second["_scroll_id"].as_str().unwrap();
    let third = api
        .ok("GET", &format!("/_search/scroll/{id}?scroll=1m&rest_total_hits_as_int=true"), Value::Null)
        .await;
    assert_eq!(ids(&third), ["0"]);
    assert_eq!(&third["hits"]["total"], &json!(5));
    // Each page is a search of the index.
    let stats = api.ok("GET", "/a/_stats", Value::Null).await;
    assert_eq!(stats["indices"]["a"]["total"]["search"]["query_total"], 3);
    // An id that somebody has changed is none.
    let changed = id.replace(&id[id.len() - 9..], &"A".repeat(9));
    let body = json!({ "scroll": "1m", "scroll_id": changed });
    assert_eq!(api.refusal("POST", "/_search/scroll", body).await.0, 400);
    let cleared = json!({ "scroll_id": [third["_scroll_id"]] });
    let answer = api.ok("DELETE", "/_search/scroll", cleared.clone()).await;
    assert_eq!(answer, json!({ "succeeded": true, "num_freed": 1 }));
    assert_eq!(api.call(Method::DELETE, "/_search/scroll", text_of(cleared)).await.0, 404);
    assert_eq!(
        api.call(Method::GET, &format!("/_search/scroll?scroll_id={id}"), text_of(Value::Null)).await.0,
        404
    );
    api.ok("POST", "/a/_search?scroll=1m", json!({})).await;
    let answer = api.ok("DELETE", "/_search/scroll/_all", Value::Null).await;
    assert_eq!(answer["num_freed"], 1);

    let pit = api.ok("POST", "/a/_pit?keep_alive=1m", Value::Null).await["id"].clone();
    let body = json!({ "pit": { "id": pit }, "sort": "n", "size": 1 });
    let one = api.ok("POST", "/_search", body.clone()).await;
    assert_eq!(ids(&one), ["4"]);
    assert_eq!(&one["hits"]["hits"][0]["sort"], &json!([6, 4]));
    // A point in time has indexes of its own.
    let (status, reason) = api.refusal("POST", "/a/_search?routing=x", body.clone()).await;
    assert!(status == 400 && reason.contains("[indices]") && reason.contains("[routing]"), "{reason}");
    let lines = |second: Value| Value::String(format!("{{}}\n{body}\n{second}\n{body}\n"));
    let answers = api.ok("POST", "/_msearch", lines(json!({}))).await;
    assert_eq!(ids(&answers["responses"][1]), ["4"]);
    let (status, reason) = api.refusal("POST", "/_msearch", lines(json!({ "index": "a" }))).await;
    assert!(status == 400 && reason.contains("[indices]"), "{reason}");
    assert_eq!(api.ok("DELETE", "/_pit", json!({ "id": pit })).await["num_freed"], 1);
    assert_eq!(api.refusal("POST", "/_search", body).await.0, 404);

    // Indexes that can have nothing for a filter are left out.
    api.index("b", json!({ "at": { "type": "date" } }), &[json!({ "at": "2020" })]).await;
    api.index("c", json!({ "at": { "type": "date" } }), &[json!({ "at": "2010" })]).await;
    let filter = json!({ "index_filter": { "range": { "at": { "gte": "2015" } } } });
    let opened = api.ok("POST", "/a,b,c/_pit?keep_alive=1m", filter).await;
    assert_eq!(opened["_shards"]["total"], 1);

    for (method, path, body, reason) in [
        ("POST", "/a/_search?scroll=1m", json!({ "size": 0 }), "[size] cannot be [0] in a scroll context"),
        ("POST", "/a/_search?scroll=1m", json!({ "from": 1 }), "using [from] is not allowed"),
        ("POST", "/a/_search?scroll=25h", json!({}), "all shards failed"),
        ("POST", "/_search/scroll", json!({}), "scrollId is missing"),
        ("POST", "/_search/scroll", json!({ "scroll_id": "x" }), "Cannot parse scroll id"),
        ("POST", "/_search/scroll", json!({ "id": "x" }), "Unknown parameter [id]"),
        ("DELETE", "/_search/scroll", json!({}), "no scroll ids specified"),
        ("POST", "/a/_pit", Value::Null, "[keep_alive] is not specified"),
        ("POST", "/_pit?keep_alive=1m", Value::Null, "[index] is not specified"),
        ("DELETE", "/_pit", json!({ "id": "x" }), "Cannot parse point in time id"),
        ("POST", "/_search", json!({ "slice": { "id": 0, "max": 2 } }), "[slice]"),
    ] {
        let (status, found) = api.refusal(method, path, body).await;
        assert!(status == 400 && found.contains(reason), "{method} {path}: {found}");
    }
}

#[tokio::test]
async fn queries_are_looked_at_without_running_them() {
    let api = Api::new();
    let properties = json!({ "t": { "type": "text" }, "n": { "type": "long" } });
    api.index("a", properties, &[json!({ "t": "quick fox", "n": 1 }), json!({ "t": "dog" })]).await;
    let query = |query: Value| json!({ "query": query });

    let sound = query(json!({ "match": { "t": "quick fox" } }));
    let answer = api.ok("POST", "/a/_validate/query", sound.clone()).await;
    assert_eq!(answer["valid"], true);
    assert_eq!(answer.get("explanations"), None);
    let answer = api.ok("GET", "/a/_validate/query?explain=true", sound).await;
    assert_eq!(
        answer["explanations"],
        json!([{ "index": "a", "valid": true, "explanation": "t:quick t:fox" }])
    );
    let answer = api.ok("GET", "/_validate/query?q=n:1&rewrite=true", Value::Null).await;
    assert_eq!(answer["explanations"][0]["valid"], true);
    // What is wrong with the query itself, and what is wrong for an index.
    let answer = api.ok("POST", "/a/_validate/query?explain=true", query(json!({ "no": {} }))).await;
    assert_eq!((&answer["valid"], answer.get("_shards")), (&json!(false), None));
    assert!(answer["error"].as_str().unwrap().contains("unknown query [no]"));
    let wrong = query(json!({ "range": { "n": { "gte": "abc" } } }));
    let answer = api.ok("POST", "/a/_validate/query?explain=true", wrong.clone()).await;
    assert_eq!((&answer["valid"], &answer["_shards"]["total"]), (&json!(false), &json!(1)));
    assert!(answer["explanations"][0]["error"].as_str().unwrap().contains("abc"));
    assert_eq!(api.refusal("POST", "/a/_validate/query", json!({})).await.0, 400);
    assert_eq!(api.refusal("POST", "/none/_validate/query", wrong.clone()).await.0, 404);

    let fox = query(json!({ "match": { "t": "fox" } }));
    let answer = api.ok("POST", "/a/_explain/0", fox.clone()).await;
    let score = api.ok("POST", "/a/_search", fox.clone()).await["hits"]["max_score"].as_f64().unwrap();
    let explained = answer["explanation"]["value"].as_f64().unwrap();
    assert!(answer["matched"] == true && (explained - score).abs() < 1e-6, "{answer}");
    assert!(answer["explanation"]["description"].as_str().unwrap().contains("t:fox"), "{answer}");
    for (share, expected) in [(1.0, "sum of:"), (0.0, "max of:"), (0.5, "max plus a share of the others of:")]
    {
        let clauses = json!([{ "match": { "t": "fox" } }, { "match": { "t": "quick" } }]);
        let best = query(json!({ "dis_max": { "queries": clauses, "tie_breaker": share } }));
        let told = api.ok("POST", "/a/_explain/0", best).await;
        assert_eq!(told["explanation"]["description"], expected);
    }
    // The score is told to be what its parts make, in the words clients know.
    for (boost, times) in [(1.0, 2.2), (2.0, 4.4)] {
        let boosted = query(json!({ "match": { "t": { "query": "fox", "boost": boost } } }));
        let told = api.ok("POST", "/a/_explain/0", boosted).await["explanation"].clone();
        assert_eq!(told["description"], "weight(t:fox in 0) [PerFieldSimilarity], result of:");
        let made = &told["details"][0];
        assert_eq!(made["description"], "score(freq=1.0), computed as boost * idf * tf from:");
        let [boost, idf, tf] = [0, 1, 2].map(|at| made["details"][at]["value"].as_f64().unwrap());
        assert_eq!(boost, times);
        assert!((boost * idf * tf - told["value"].as_f64().unwrap()).abs() < 1e-6, "{told}");
    }
    assert_eq!(answer.get("get"), None);
    let answer = api.ok("GET", "/a/_explain/0?q=fox&df=t&_source=n", Value::Null).await;
    assert_eq!(answer["get"]["_source"], json!({ "n": 1 }));
    let answer = api.ok("POST", "/a/_explain/1", fox.clone()).await;
    assert_eq!((&answer["matched"], &answer["explanation"]["value"]), (&json!(false), &json!(0.0)));
    let (status, answer) = api.call(Method::POST, "/a/_explain/2", text_of(fox.clone())).await;
    assert_eq!((status, answer), (404, json!({ "_index": "a", "_id": "2", "matched": false })));
    assert_eq!(api.refusal("POST", "/a/_explain/0", json!({})).await.0, 400);
    assert_eq!(api.refusal("POST", "/a*/_explain/0", fox).await.0, 404);
    let (status, answer) = api.call(Method::POST, "/a/_explain/0", text_of(wrong)).await;
    assert_eq!((status, &answer["error"]["type"]), (400, &json!("query_shard_exception")));
}

#[tokio::test]
async fn fields_found_by_a_pattern_and_those_without_a_mapping() {
    let api = Api::new();
    let properties = json!({ "word": { "type": "keyword" }, "off": { "type": "object", "enabled": false } });
    api.create("a", mapping(properties)).await;
    api.fill("a", &[vec![json!({ "word": "x", "off": ["one", { "in": "two" }, [3, 4]] })]]).await;
    // Of a list without a mapping, what is in lists within it comes first.
    let every = json!({ "fields": [{ "field": "*", "include_unmapped": true }] });
    let answer = api.search("/a/_search", every).await;
    let expected = json!({ "word": ["x"], "off": [3, 4, "one"], "off.in": ["two"] });
    assert_eq!(answer["hits"]["hits"][0]["fields"], expected);
    for (field, reason) in [
        (json!({ "field": "wo*", "format": "yyyy" }), "error fetching [word] which matched [wo*]: "),
        (json!({ "field": "word", "format": "yyyy" }), "error fetching [word]: "),
        (json!("_nested_path"), "error fetching [_nested_path]: Cannot fetch values for internal field"),
    ] {
        let (status, answer) = api.refused("/a/_search", json!({ "fields": [field] })).await;
        let cause = answer["error"]["root_cause"][0]["reason"].as_str().unwrap();
        assert!(status == 400 && cause.starts_with(reason), "{answer}");
    }
}

/// Documents list more about a field than its name: that it has a text and no
/// word, and how many shingles are missing between its values.
#[tokio::test]
async fn what_documents_list_about_their_fields_stays_hidden() {
    let api = Api::new();
    let analysis = json!({
        "filter": { "pairs": { "type": "shingle", "output_unigrams": false } },
        "analyzer": { "pairs": { "tokenizer": "standard", "filter": ["pairs"] } },
    });
    let bare = json!({ "type": "text", "analyzer": "pairs", "norms": false });
    let properties = json!({
        "t": { "type": "text", "analyzer": "pairs", "fields": { "bare": bare } },
        "none": { "type": "text" },
    });
    api.create(
        "a",
        json!({ "settings": { "analysis": analysis }, "mappings": { "properties": properties } }),
    )
    .await;
    let documents = [
        json!({ "t": ["red boat", "blue sea", "sun"], "none": "?" }),
        json!({ "t": "sun", "none": "!" }),
        json!({ "t": ["a b c d e f", "g"], "none": [] }),
    ];
    api.fill("a", &documents.map(|document| vec![document])).await;
    for step in ["written", "merged"] {
        let caps = "/a/_field_caps?fields=*&include_empty_fields=false&filters=-metadata";
        let caps = api.ok("GET", caps, Value::Null).await;
        let names: Vec<&String> = caps["fields"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["none", "t", "t.bare"], "{step}");
        let count = async |query: Value| {
            let answer = api.ok("POST", "/a/_search", json!({ "query": query, "size": 0 })).await;
            answer["hits"]["total"]["value"].clone()
        };
        let exists = |field: &str| json!({ "exists": { "field": field } });
        for (field, documents) in [("t", 3), ("t.bare", 3), ("t*", 3), ("none", 2), ("none*", 2)] {
            assert_eq!(count(exists(field)).await, documents, "{field} {step}");
        }
        for name in ["t\u{2}2\u{2}1", "t\u{2}2\u{2}none", "t.bare\u{2}2\u{2}2", "none\u{1}"] {
            assert_eq!(count(exists(name)).await, 0, "{name:?} {step}");
            assert_eq!(count(json!({ "term": { "_field_names": name } })).await, 0, "{name:?} {step}");
        }
        let every = json!({ "query_string": { "query": "_field_names:*" } });
        assert_eq!(count(every).await, 0, "{step}");
        let hits = json!({ "query": { "match_all": {} }, "fields": ["*"], "_source": false });
        for hit in api.ok("POST", "/a/_search", hits).await["hits"]["hits"].as_array().unwrap() {
            let mut names = hit["fields"].as_object().unwrap().keys();
            assert!(names.all(|name| ["t", "t.bare", "none"].contains(&&name[..])), "{hit}");
        }
        api.ok("POST", "/a/_forcemerge", Value::Null).await;
    }
}

#[tokio::test]
async fn fields_and_what_can_be_done_with_them() {
    let api = Api::new();
    let properties = json!({
        "t": { "type": "text", "fields": { "raw": { "type": "keyword", "ignore_above": 3 } } },
        "o": { "properties": { "n": { "type": "date" }, "none": { "type": "date" } } },
        "s": { "type": "keyword", "index": false, "doc_values": false, "store": true },
        "v": { "type": "dense_vector", "dims": 1 },
    });
    api.index("a", properties, &[json!({ "t": "quick" }), json!({ "o": { "n": 5 } })]).await;
    api.index("b", json!({ "t": { "type": "keyword" } }), &[json!({ "t": "x" })]).await;
    let names =
        |answer: &Value| -> Vec<String> { answer["fields"].as_object().unwrap().keys().cloned().collect() };

    let answer = api.ok("GET", "/_field_caps?fields=t", Value::Null).await;
    assert_eq!(answer["indices"], json!(["a", "b"]));
    assert_eq!(answer["fields"]["t"]["text"]["aggregatable"], false);
    assert_eq!(answer["fields"]["t"]["keyword"]["indices"], json!(["b"]));
    let answer = api.ok("POST", "/a/_field_caps?filters=-metadata", json!({ "fields": "*" })).await;
    assert_eq!(names(&answer), ["o", "o.n", "o.none", "s", "t", "t.raw", "v"]);
    let filled = async |filters: &str| {
        let path = format!("/a/_field_caps?fields=*&include_empty_fields=false&filters={filters}");
        names(&api.ok("GET", &path, Value::Null).await)
    };
    assert_eq!(filled("-metadata").await, ["o", "o.n", "t"]);
    // The word that is too long for `t.raw` was left out of it.
    let of_all = ["_id", "_ignored", "_index", "_index_mode", "_seq_no", "_source", "_version"];
    assert_eq!(filled("%2Bmetadata").await, of_all);
    assert!(filled("-metadata,%2Bmetadata").await.is_empty());
    // Of what an index has besides its fields, only what is there.
    api.create("empty", json!({})).await;
    let own = async |index: &str| {
        let path = format!("/{index}/_field_caps?fields=_*&include_empty_fields=false");
        names(&api.ok("GET", &path, Value::Null).await).join(" ")
    };
    assert_eq!(own("empty").await, "_index _index_mode");
    assert_eq!(own("b").await, "_id _index _index_mode _seq_no _source _version");
    let waiting = json!({ "c": { "type": "constant_keyword" }, "k": { "type": "keyword" } });
    api.create("waits", json!({ "mappings": { "properties": waiting } })).await;
    let path = "/waits/_field_caps?fields=*&include_empty_fields=false&filters=-metadata";
    assert_eq!(names(&api.ok("GET", path, Value::Null).await), ["c"]);
    let filter = |from: Value| json!({ "index_filter": { "range": { "o.n": { "gte": from } } } });
    let of = |from: Value| api.ok("POST", "/a,b/_field_caps?fields=t", filter(from));
    assert_eq!(of(json!(5)).await["indices"], json!(["a"]));
    assert_eq!(of(json!(6)).await, json!({ "indices": [], "fields": {} }));
    let listed = json!({ "terms": { "t": { "index": "b", "id": "0", "path": "t" } } });
    let listed =
        json!({ "index_filter": { "bool": { "should": [listed, { "exists": { "field": "o" } }] } } });
    let of_listed = api.ok("POST", "/a,b/_field_caps?fields=t", listed).await;
    assert_eq!(of_listed["indices"], json!(["a", "b"]));
    let made = json!({ "runtime_mappings": { "r": { "type": "long" } } });
    let made = api.ok("POST", "/a/_field_caps?fields=r", made).await;
    assert_eq!(made["fields"]["r"]["long"]["aggregatable"], true);
    let made = json!({ "runtime_mappings": { "r": { "type": "long" }, "r.x": { "type": "ip" }, "q.x": { "type": "ip" } } });
    for (options, expected) in [
        ("", vec!["q", "q.x", "r", "r.x"]),
        ("&types=ip", vec!["q", "q.x", "r.x"]),
        ("&filters=-parent", vec!["q.x", "r", "r.x"]),
        ("&filters=%2Bmetadata", vec![]),
    ] {
        let path = format!("/a/_field_caps?fields=r*,q*{options}");
        let answer = api.ok("POST", &path, made.clone()).await;
        assert_eq!(names(&answer), expected, "{options}");
        assert!(options.contains('=') || answer["fields"]["r"]["long"].is_object(), "{answer}");
    }

    // A text without words is a value, and a field of features is one that
    // may have none.
    let properties = json!({
        "text": { "type": "text", "fields": { "again": { "type": "text" } } }, "typed": { "type": "search_as_you_type" },
        "stop": { "type": "text", "analyzer": "stop" }, "none": { "type": "text" }, "sv": { "type": "sparse_vector" },
        "rf": { "type": "rank_feature" }, "rs": { "type": "rank_features" },
    });
    api.index("w", properties, &[json!({ "text": "", "typed": "", "stop": "the", "rs": { "a": 1 } })]).await;
    let path = "/w/_field_caps?fields=*&include_empty_fields=false&filters=-metadata";
    let answer = api.ok("GET", path, Value::Null).await;
    let typed = ["typed", "typed._2gram", "typed._3gram", "typed._index_prefix"];
    assert_eq!(names(&answer), [&["rs", "stop", "text", "text.again"][..], &typed].concat());
    for (path, body) in [
        ("/a/_field_caps", Value::Null),
        ("/a/_field_caps?fields=t", json!({ "fields": ["t"] })),
        ("/a/_field_caps?fields=t&filters=other", Value::Null),
        ("/a/_field_caps?fields=t", json!({ "index_filter": { "none": {} } })),
        ("/a/_field_caps?fields=t", json!({ "index_filter": "t" })),
        ("/a/_field_caps?fields=t", json!({ "runtime_mappings": { "r": { "type": "text" } } })),
    ] {
        assert_eq!(api.refusal("POST", path, body).await.0, 400, "{path}");
    }
    let more = json!({ "s": "x", "v": [1.0], "t": "long", "_doc_count": 2 });
    api.ok("PUT", "/a/_doc/more?refresh=true", more).await;
    assert_eq!(filled("-metadata").await, ["o", "o.n", "s", "t", "v"]);
    assert_eq!(filled("%2Bmetadata").await, [&["_doc_count"], &of_all[..]].concat());
}

/// The answers are those of Elasticsearch 9.6.
#[tokio::test]
async fn a_query_in_the_url_is_for_requests_without_a_body() {
    let api = Api::new();
    api.index("a", json!({ "k": { "type": "keyword" } }), &[json!({ "k": "x" })]).await;
    let all = || json!({ "query": { "match_all": {} } });
    for path in ["/a/_count", "/a/_validate/query"] {
        for body in [all(), json!({})] {
            let (status, why) = api.refusal("POST", &format!("{path}?q=k:y&df=k"), body).await;
            assert_eq!(status, 400);
            assert_eq!(why, format!("request [{path}] contains unrecognized parameters: [df], [q]"));
        }
    }
    assert_eq!(api.ok("GET", "/a/_count?q=k:y", Value::Null).await["count"], 0);
    let path = "/a/_explain/0?q=k:y";
    assert_eq!(api.ok("POST", path, all()).await["matched"], true);
    assert_eq!(api.ok("GET", path, Value::Null).await["matched"], false);
    assert!(api.refusal("POST", path, json!({})).await.1.contains("query is missing"));
    // For a search it is the other way round.
    assert_eq!(hits(&api.search("/a/_search?q=k:y", all()).await).len(), 0);
}

/// The answers are those of Elasticsearch 9.6.
#[tokio::test]
async fn numbers_from_columns_have_the_format_asked_for() {
    let api = Api::new();
    let properties = json!({
        "n": { "type": "long" }, "u": { "type": "unsigned_long" }, "d": { "type": "double" },
    });
    let doc = json!({ "n": -9_007_199_254_740_993_i64, "u": u64::MAX, "d": -1234.5 });
    api.index("a", properties, &[doc]).await;
    let formatted = ["n", "u", "d"].map(|field| json!({ "field": field, "format": "$#,##0.00" }));
    let found = api.search("/a/_search", json!({ "docvalue_fields": formatted })).await;
    let expected = json!({ "n": ["-$9,007,199,254,740,993.00"], "u": [u64::MAX], "d": ["-$1,234.50"] });
    assert_eq!(hits(&found)[0]["fields"], expected);
}

/// Expected is what Elasticsearch 9.6 answers.
#[tokio::test]
async fn the_words_of_texts_are_read_by_document_if_the_mapping_asks_for_it() {
    let api = Api::new();
    let properties = json!({
        "t": { "type": "text", "fielddata": true }, "u": { "type": "text" }, "n": { "type": "integer" },
        "whole": { "type": "text", "fielddata": true, "doc_values": true },
        "often": { "type": "text", "fielddata": true,
            "fielddata_frequency_filter": { "min": 2, "min_segment_size": 3 } },
        "k": { "type": "keyword", "fields": { "words": { "type": "text", "fielddata": true } } }
    });
    let texts = [json!("The quick brown fox the fox"), json!("lazy dog Fox"), json!(["a b", "b c"])];
    let texts = texts.into_iter().map(Some).chain([None, Some(json!("")), Some(json!("zebra"))]);
    let doc = |(n, text): (usize, Option<Value>)| match text {
        Some(text) => json!({ "t": text, "often": text, "k": text, "whole": text, "n": n }),
        None => json!({ "n": n }),
    };
    let docs: Vec<Value> = texts.enumerate().map(doc).collect();
    api.create("a", json!({ "mappings": { "properties": properties } })).await;
    api.fill("a", &[docs[..4].to_vec(), docs[4..].to_vec()]).await;

    let statistics = async || {
        let (status, answer) = api.call(Method::GET, "/a/_stats?fielddata_fields=*", String::new()).await;
        assert_eq!(status, 200, "{answer}");
        answer["indices"]["a"]["primaries"]["fielddata"].clone()
    };
    assert_eq!(statistics().await, json!({ "memory_size_in_bytes": 0, "evictions": 0, "fields": {} }));

    let terms = async |field: &str| -> String {
        let aggs = json!({ "a": { "terms": { "field": field, "size": 20 } } });
        let answer = api.search("/a/_search", json!({ "size": 0, "aggs": aggs })).await;
        let buckets = answer["aggregations"]["a"]["buckets"].as_array().unwrap().iter();
        buckets.map(|b| format!("{}{} ", b["key"].as_str().unwrap(), b["doc_count"])).collect()
    };
    let all = "fox2 a1 b1 brown1 c1 dog1 lazy1 quick1 the1 zebra1 ";
    assert_eq!(terms("t").await, all);
    assert_eq!(terms("k.words").await, all);
    // A column of whole texts is preferred.
    assert_eq!(terms("whole").await, "1 The quick brown fox the fox1 a b1 b c1 lazy dog Fox1 zebra1 ");
    // The second split is too small to leave anything out.
    assert_eq!(terms("often").await, "fox2 zebra1 ");

    let sorted = async |by: Value| -> String {
        let answer = api.search("/a/_search", json!({ "sort": [by, "n"] })).await;
        let hits = hits(&answer).iter();
        hits.map(|hit| format!("{}{} ", hit["_id"].as_str().unwrap(), hit["sort"][0])).collect()
    };
    let up = r#"2"a" 0"brown" 1"dog" 5"zebra" 3null 4null "#;
    assert_eq!(sorted(json!("t")).await, up);
    assert_eq!(sorted(json!({ "t": "desc" })).await, r#"5"zebra" 0"the" 1"lazy" 2"c" 3null 4null "#);
    let stand_in = json!({ "t": { "order": "asc", "missing": "dd" } });
    assert_eq!(sorted(stand_in).await, r#"2"a" 0"brown" 3"dd" 4"dd" 1"dog" 5"zebra" "#);

    let body = json!({ "sort": "n", "size": 3, "docvalue_fields": ["t"],
        "script_fields": { "s": { "script": "doc['t'].size() + doc['t'].value" } } });
    let found = api.search("/a/_search", body).await;
    let expected = [
        json!({ "t": ["brown", "fox", "quick", "the"], "s": ["4brown"] }),
        json!({ "t": ["dog", "fox", "lazy"], "s": ["3dog"] }),
        json!({ "t": ["a", "b", "c"], "s": ["3a"] }),
    ];
    assert_eq!(hits(&found).iter().map(|hit| hit["fields"].clone()).collect::<Vec<_>>(), expected);

    let (_, caps) = api.call(Method::GET, "/a/_field_caps?fields=t,u", String::new()).await;
    let can = |field: &str| caps["fields"][field]["text"]["aggregatable"].clone();
    assert_eq!([can("t"), can("u")], [json!(true), json!(false)]);
    for body in [json!({ "sort": ["u"] }), json!({ "aggs": { "a": { "terms": { "field": "u" } } } })] {
        let (status, answer) = api.refused("/a/_search", body).await;
        assert_eq!(status, 400, "{answer}");
        assert!(answer.to_string().contains("Fielddata is disabled on [u] in [a]"), "{answer}");
    }

    // A document that is gone has no words any more, though they are held.
    let held = statistics().await;
    let size = |held: &Value, field: &str| held["fields"][field]["memory_size_in_bytes"].as_u64();
    assert!(["t", "often", "k.words"].iter().all(|field| size(&held, field).unwrap() > 0), "{held}");
    assert_eq!(size(&held, "u"), None);
    let (status, _) = api.call(Method::DELETE, "/a/_doc/1?refresh=true", String::new()).await;
    assert_eq!(status, 200);
    assert_eq!(terms("t").await, "a1 b1 brown1 c1 fox1 quick1 the1 zebra1 ");
    assert_eq!(size(&statistics().await, "t"), size(&held, "t"));

    let (status, _) = api.call(Method::POST, "/a/_cache/clear?fielddata=true&fields=t", String::new()).await;
    assert_eq!(status, 200);
    let left = statistics().await;
    assert_eq!((size(&left, "t"), size(&left, "often")), (Some(0), size(&held, "often")));
    assert_eq!(terms("t").await, "a1 b1 brown1 c1 fox1 quick1 the1 zebra1 ");
}

/// Their words are held for segments that the documents do not have.
#[tokio::test]
async fn the_words_of_nested_texts_are_held_and_cleared_as_well() {
    let api = Api::new();
    let text = json!({ "type": "text", "fielddata": true });
    let properties = json!({ "n": { "type": "nested", "properties": { "t": text } } });
    api.create("a", json!({ "mappings": { "properties": properties } })).await;
    let docs =
        [json!({ "n": [{ "t": "red fox" }, { "t": "blue" }] }), json!({ "n": { "t": "red" } }), json!({})];
    api.fill("a", &[docs.to_vec()]).await;
    let held = async || {
        let (_, answer) = api.call(Method::GET, "/a/_stats?fielddata_fields=*", String::new()).await;
        answer["indices"]["a"]["primaries"]["fielddata"]["fields"]["n.t"]["memory_size_in_bytes"].as_u64()
    };
    assert_eq!(held().await, None);
    let terms = json!({ "terms": { "field": "n.t" } });
    let aggs = json!({ "o": { "nested": { "path": "n" }, "aggs": { "t": terms } } });
    let by_word = json!({ "n.t": { "order": "desc", "mode": "min", "nested": { "path": "n" } } });
    for _ in 0..2 {
        let answer = api.search("/a/_search", json!({ "aggs": aggs, "sort": [by_word] })).await;
        let keys: Vec<_> = hits(&answer).iter().map(|hit| hit["sort"][0].clone()).collect();
        assert_eq!(keys, [json!("red"), json!("blue"), Value::Null], "{answer}");
        let buckets = answer["aggregations"]["o"]["t"]["buckets"].as_array().unwrap().iter();
        let found: String =
            buckets.map(|b| format!("{}{} ", b["key"].as_str().unwrap(), b["doc_count"])).collect();
        assert_eq!(found, "red2 blue1 fox1 ");
        assert!(held().await.unwrap() > 0);
        let (status, _) = api.call(Method::POST, "/a/_cache/clear?fields=n.t&fielddata", String::new()).await;
        assert_eq!(status, 200);
        assert_eq!(held().await, Some(0));
    }
}

/// Expected is what Elasticsearch 9.6 answers. An index has only the words that
/// such analyzers start from.
#[tokio::test]
async fn words_that_an_index_leaves_out_are_read_by_document_too() {
    let api = Api::new();
    let filters = json!({
        "begun": { "type": "edge_ngram", "min_gram": 1, "max_gram": 2 },
        "rows": { "type": "shingle" },
        "triples": { "type": "shingle", "min_shingle_size": 3, "max_shingle_size": 3, "output_unigrams": false },
        "same": { "type": "synonym", "synonyms": ["cat, feline"] }
    });
    let analyzer = |filters: &[&str]| {
        let filters: Vec<&str> = ["lowercase"].iter().chain(filters).copied().collect();
        json!({ "type": "custom", "tokenizer": "standard", "filter": filters })
    };
    let analyzers = json!({
        "begun": analyzer(&["begun"]), "rows": analyzer(&["rows"]), "triples": analyzer(&["triples"]),
        "fewer": analyzer(&["stop", "rows"]), "same": analyzer(&["same"]), "both": analyzer(&["same", "begun"])
    });
    let text = |analyzer: &str| json!({ "type": "text", "fielddata": true, "analyzer": analyzer });
    let with = |mut text: Value, option: &str, value: Value| {
        text[option] = value;
        text
    };
    let often = with(text("begun"), "fielddata_frequency_filter", json!({ "min": 2 }));
    let properties = json!({
        "begun": text("begun"), "rows": text("rows"), "triples": text("triples"), "often": often,
        "fewer": text("fewer"), "same": text("same"), "both": text("both"),
        "placeless": with(text("rows"), "index_options", json!("freqs")),
        "close": with(text("rows"), "position_increment_gap", json!(0)),
        "typed": { "type": "search_as_you_type" }
    });
    let names: Vec<String> = properties.as_object().unwrap().keys().cloned().collect();
    let settings = json!({ "analysis": { "analyzer": analyzers, "filter": filters } });
    api.create("a", json!({ "settings": settings, "mappings": { "properties": properties } })).await;
    let texts = [json!("Big Cat"), json!(["Big red Cat", "a cat"]), Value::Null, json!("x")];
    let doc = |text: &Value| names.iter().map(|name| (name.clone(), text.clone())).collect::<Value>();
    api.fill("a", &[texts.iter().map(doc).collect()]).await;

    let cases = [
        ("begun", "a1 b2 bi2 c2 ca2 r1 re1 x1 ", "x1 re7 ca4 null0 "),
        ("rows", "a1 a cat1 big2 big cat1 big red1 cat2 red1 red cat1 x1 ", "x1 red cat7 cat3 null0 "),
        ("triples", "big red cat1 ", "big red cat1 null0 null0 null0 "),
        ("often", "b2 bi2 c2 ca2 ", "ca4 ca4 null0 null0 "),
    ];
    for (field, words, sorted) in cases {
        let by_word = json!({ "field": field, "size": 50, "order": { "_key": "asc" } });
        let body = json!({
            "sort": [{ field: "desc" }], "docvalue_fields": [field],
            "script_fields": { "size": { "script": format!("doc['{field}'].size()") } },
            "aggs": { "a": { "terms": by_word } }
        });
        let answer = api.search("/a/_search", body).await;
        let buckets = answer["aggregations"]["a"]["buckets"].as_array().unwrap().iter();
        let found: String =
            buckets.map(|b| format!("{}{} ", b["key"].as_str().unwrap(), b["doc_count"])).collect();
        assert_eq!(found, words, "{field}");
        let of_hit = |hit: &Value| {
            let count = hit["fields"][field].as_array().map_or(0, Vec::len);
            assert_eq!(hit["fields"]["size"], json!([count]), "{field}");
            format!("{}{count} ", hit["sort"][0].as_str().unwrap_or("null"))
        };
        assert_eq!(hits(&answer).iter().map(of_hit).collect::<String>(), sorted, "{field}");
    }

    for field in ["fewer", "same", "both", "placeless", "close"] {
        let script = json!({ "s": { "script": format!("doc['{field}'].size()") } });
        for body in [
            json!({ "sort": [field] }),
            json!({ "aggs": { "a": { "terms": { "field": field } } } }),
            json!({ "docvalue_fields": [field] }),
            json!({ "script_fields": script }),
        ] {
            let (status, answer) = api.refused("/a/_search", body).await;
            let why = format!("fielddata of [{field}] is not supported yet: its analyzer ");
            assert!(status == 400 && answer.to_string().contains(&why), "{answer}");
        }
    }
    for field in ["begun", "rows", "same", "typed._2gram", "typed._index_prefix"] {
        let body = json!({ "aggs": { "a": { "significant_text": { "field": field } } } });
        let (status, answer) = api.refused("/a/_search", body).await;
        assert!(status == 400 && answer.to_string().contains("not supported yet"), "{answer}");
        let (status, answer) =
            api.call(Method::GET, &format!("/a/_termvectors/0?fields={field}"), String::new()).await;
        assert!(status == 400 && answer.to_string().contains("not supported yet"), "{answer}");
    }
}

#[tokio::test]
async fn what_fielddata_leaves_out_has_to_make_sense() {
    let api = Api::new();
    let create = async |filter: Value| {
        let field = json!({ "type": "text", "fielddata": true, "fielddata_frequency_filter": filter });
        let body = json!({ "mappings": { "properties": { "t": field } } });
        api.call(Method::PUT, "/a", body.to_string()).await
    };
    for wrong in [json!({ "min": "x" }), json!({ "foo": 1 }), json!(3)] {
        let (status, answer) = create(wrong).await;
        assert_eq!((status, &answer["error"]["type"]), (400, &json!("mapper_parsing_exception")), "{answer}");
    }
    let properties = json!({ "t": { "type": "text", "fielddata": true, "index": false } });
    let body = json!({ "mappings": { "properties": properties } }).to_string();
    let (status, answer) = api.call(Method::PUT, "/a", body).await;
    assert_eq!(status, 400);
    assert!(answer.to_string().contains("text] field that is not indexed: [t]"), "{answer}");
    assert_eq!(create(json!({ "min": "0.5" })).await.0, 200);
    let (_, mapping) = api.call(Method::GET, "/a/_mapping", String::new()).await;
    let shown = &mapping["a"]["mappings"]["properties"]["t"]["fielddata_frequency_filter"];
    assert_eq!(shown, &json!({ "min": 0.5, "max": 2147483647.0, "min_segment_size": 0 }));
}

/// Wherever something is highlighted, and nothing else calls the script.
#[tokio::test]
async fn a_query_to_highlight_may_call_a_stored_script() {
    let api = Api::new();
    let script = json!({ "lang": "painless", "source": "doc['n'].value > params.n" });
    api.ok("PUT", "/_scripts/more", json!({ "script": script })).await;
    let docs = [json!({ "t": "a fox", "n": 1 }), json!({ "t": "the fox", "n": 2 })];
    api.index("a", json!({ "t": { "type": "text" }, "n": { "type": "long" } }), &docs).await;
    let more = json!({ "script": { "script": { "id": "more", "params": { "n": 1 } } } });
    let own = json!({ "bool": { "must": { "match": { "t": "fox" } }, "filter": more } });
    let marked = |hit: &Value| hit["highlight"]["t"][0].clone();
    let highlight = json!({ "fields": { "t": { "highlight_query": own } } });
    let sort = json!(["n"]);
    let found = api.search("/a/_search", json!({ "sort": sort, "highlight": highlight })).await;
    let all: Vec<Value> = hits(&found).iter().map(marked).collect();
    assert_eq!(all, [Value::Null, json!("the <em>fox</em>")]);
    let inner = json!({ "name": "i", "highlight": highlight });
    let collapse = json!({ "field": "n", "inner_hits": inner });
    let found = api.search("/a/_search", json!({ "sort": sort, "collapse": collapse })).await;
    assert_eq!(marked(&hits(&hits(&found)[1]["inner_hits"]["i"])[0]), all[1]);
    let top = json!({ "top_hits": { "sort": sort, "highlight": highlight } });
    let found = api.search("/a/_search", json!({ "size": 0, "aggs": { "a": top } })).await;
    assert_eq!(marked(&hits(&found["aggregations"]["a"])[1]), all[1]);
}

/// What is suggested for each word or phrase of a section.
fn suggested(answer: &Value, section: &str) -> Vec<Vec<String>> {
    let entries = answer["suggest"][section].as_array().unwrap_or_else(|| panic!("{answer}"));
    let options = |entry: &Value| {
        let options = entry["options"].as_array().unwrap().iter();
        options.map(|option| option["text"].as_str().unwrap().to_string()).collect()
    };
    entries.iter().map(options).collect()
}

async fn with_phrases() -> Api {
    let api = Api::new();
    let analysis = json!({
        "analyzer": {
            "pairs": { "tokenizer": "standard", "filter": ["lowercase", "pairs"] },
            "only_pairs": { "tokenizer": "standard", "filter": ["lowercase", "only_pairs"] },
        },
        "filter": {
            "pairs": { "type": "shingle", "min_shingle_size": 2, "max_shingle_size": 2 },
            "only_pairs": { "type": "shingle", "output_unigrams": false },
        },
    });
    let joined = |analyzer: &str| json!({ "type": "text", "analyzer": analyzer });
    let fields = json!({ "pairs": joined("pairs"), "only_pairs": joined("only_pairs") });
    let body = json!({ "type": "text", "fields": fields });
    let settings = json!({
        "settings": { "analysis": analysis },
        "mappings": { "properties": { "body": body, "kind": { "type": "keyword" } } },
    });
    api.create("castle", settings).await;
    let of = |bodies: &[&str]| bodies.iter().map(|body| json!({ "body": body, "kind": "tale" })).collect();
    let first = of(&["the brave knight", "the brave knight of the night", "a brace of birds"]);
    api.fill("castle", &[first, of(&["one knight", "a good night"])]).await;
    api
}

#[tokio::test]
async fn words_are_suggested_from_all_splits() {
    let api = with_phrases().await;
    let term = |text: &str| json!({ "suggest": { "s": { "text": text, "term": { "field": "body" } } } });

    let answer = api.search("/castle/_search", term("Brav knigth night")).await;
    assert_eq!(answer["hits"]["total"]["value"], 0);
    let entries = &answer["suggest"]["s"];
    assert_eq!(
        (&entries[1]["text"], &entries[1]["offset"], &entries[1]["length"]),
        (&json!("knigth"), &json!(5), &json!(6))
    );
    assert_eq!(entries[1]["options"][0]["freq"], 3);
    let found = suggested(&answer, "s");
    assert_eq!(found[0], ["brave", "brace"]);
    assert_eq!(found[1], ["knight"]);
    // What is known is not corrected.
    assert!(found[2].is_empty());

    // Beside a search, as part of several, and with the kind in the name.
    let mut both = term("knigth");
    both["query"] = json!({ "match": { "body": "good" } });
    let answer = api.search("/castle/_search?typed_keys=true", both.clone()).await;
    assert_eq!(ids(&answer), ["4"]);
    assert_eq!(suggested(&answer, "term#s"), [["knight"]]);
    let several = format!("{{}}\n{both}\n{{}}\n{}\n", term("brvae"));
    let answer = api.ok("POST", "/castle/_msearch", several.into()).await;
    assert_eq!(suggested(&answer["responses"][0], "s"), [["knight"]]);
    assert_eq!(suggested(&answer["responses"][1], "s"), [["brave", "brace"]]);
}

#[tokio::test]
async fn phrases_are_corrected_by_what_words_stand_together() {
    let api = with_phrases().await;
    let phrase = |more: Value| {
        let mut options = json!({ "field": "body.pairs", "highlight": { "pre_tag": "<", "post_tag": ">" } });
        options.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "suggest": { "text": "the brav knigth", "s": { "phrase": options } } })
    };
    // Half of the words may be wrong, unless told otherwise.
    for more in [json!({}), json!({ "max_errors": 2 })] {
        let answer = api.search("/castle/_search", phrase(more)).await;
        let best = &answer["suggest"]["s"][0]["options"][0];
        assert_eq!(
            (&best["text"], &best["highlighted"]),
            (&json!("the brave knight"), &json!("the <brave knight>"))
        );
    }
    // With one error at most, one of the words stays wrong.
    let answer = api.search("/castle/_search", phrase(json!({ "max_errors": 1 }))).await;
    let found = suggested(&answer, "s").remove(0);
    assert!(found.iter().all(|text| text.contains("brav ") || text.contains("knigth")), "{found:?}");
    // A field without single words takes them from where the similar ones
    // come from.
    let from = json!([{ "field": "body", "suggest_mode": "always", "min_word_length": 3 }]);
    let only = json!({
        "field": "body.only_pairs", "analyzer": "standard", "gram_size": 2, "direct_generator": from,
    });
    let answer = api.search("/castle/_search", phrase(only)).await;
    assert_eq!(suggested(&answer, "s"), [["the brave knight", "the brave knigth"]]);
    let refused = api.refusal("POST", "/castle/_search", phrase(json!({ "collate": {} }))).await;
    assert_eq!(refused, (400, "[collate] of phrase suggestions is not supported yet".to_string()));
}

#[tokio::test]
async fn suggestions_that_cannot_be_right_are_refused() {
    let api = with_phrases().await;
    let filter = json!({ "term": { "kind": "tale" } });
    let actions =
        json!({ "actions": [{ "add": { "index": "castle", "alias": "tales", "filter": filter } }] });
    api.ok("POST", "/_aliases", actions).await;
    let term =
        |field: &str, text: &str| json!({ "suggest": { "s": { "text": text, "term": { "field": field } } } });
    for (path, body, reason) in [
        ("/tales/_search", term("body", "x"), "which suggestions cannot respect"),
        ("/castle/_search", term("body", &"word ".repeat(251)), "at most 250 words"),
    ] {
        let (status, answer) = api.refused(path, body).await;
        assert_eq!(status, 400);
        assert!(answer.to_string().contains(reason), "{answer}");
    }
    let (status, answer) = api.refused("/castle/_search", term("other", "x")).await;
    let cause = &answer["error"]["root_cause"][0]["reason"];
    assert_eq!((status, cause), (400, &json!("no mapping found for field [other]")));
}

/// What the search itself finds is tested where it is done. This is about
/// everything around it.
#[tokio::test]
async fn texts_are_completed_until_their_document_is_gone() {
    let api = Api::new();
    let place = json!({ "name": "place", "type": "category", "path": "place" });
    let mapping = json!({ "mappings": { "properties": {
        "name": { "type": "text", "fields": { "typed": { "type": "completion" } } },
        "menu": { "type": "completion", "contexts": [place] },
        "place": { "type": "keyword" }, "unused": { "type": "completion" }
    } } });
    api.create("tea", mapping).await;
    api.create("none", json!({ "mappings": { "properties": { "name": { "type": "text" } } } })).await;
    let of = |name: &str, place: &str, weight: u64| {
        let menu = json!({ "input": [name, format!("Hot {name}")], "weight": weight });
        json!({ "name": name, "place": place, "menu": menu })
    };
    let docs = [of("Green tea", "home", 2), of("Green apple", "shop", 5), of("Black tea", "shop", 1)];
    api.fill("tea", &docs.clone().map(|doc| vec![doc])).await;
    let typed = |text: &str| {
        json!({ "suggest": {
            "text": text,
            "names": { "completion": { "field": "name.typed" } },
            "here": { "completion": { "field": "menu", "contexts": { "place": ["shop"] } } }
        } })
    };
    let texts = |answer: &Value| ["names", "here"].map(|section| suggested(answer, section).concat());

    let answer = api.search("/tea/_search", typed("gre")).await;
    assert_eq!(texts(&answer), [vec!["Green apple", "Green tea"], vec!["Green apple"]]);
    let option = &answer["suggest"]["here"][0]["options"][0];
    let expected = json!({ "text": "Green apple", "_index": "tea", "_id": "1", "_score": 5.0,
        "_source": docs[1], "contexts": { "place": ["shop"] } });
    assert_eq!(option, &expected);
    let answer = api.search("/tea/_search", typed("hot")).await;
    assert_eq!(texts(&answer), [vec![], vec!["Hot Green apple", "Hot Black tea"]]);

    // A document that is replaced or deleted has no say any more.
    let grey = json!({ "name": "Grey" }).to_string();
    let (status, _) = api.call(Method::PUT, "/tea/_doc/1?refresh=true", grey).await;
    assert_eq!(status, 200);
    let answer = api.search("/tea/_search", typed("gre")).await;
    assert_eq!(texts(&answer), [vec!["Green tea", "Grey"], vec![]]);
    let (status, _) = api.call(Method::DELETE, "/tea/_doc/0?refresh=true", String::new()).await;
    assert_eq!(status, 200);
    let answer = api.search("/tea/_search", typed("gre")).await;
    assert_eq!(texts(&answer), [vec!["Grey"], vec![]]);

    // How much space they take, of which there is none without documents.
    let sizes = async |path: &str| {
        let (status, answer) = api.call(Method::GET, path, String::new()).await;
        assert_eq!(status, 200, "{answer}");
        answer["_all"]["total"]["completion"].clone()
    };
    let all = sizes("/tea/_stats/completion?fields=*").await;
    let of = |field: &str| all["fields"][field]["size_in_bytes"].as_u64().unwrap();
    assert!(of("menu") > 0 && of("name.typed") > 0, "{all}");
    assert_eq!(all["size_in_bytes"], of("menu") + of("name.typed"));
    assert_eq!(all["fields"].as_object().unwrap().len(), 2);
    let some = sizes("/tea/_stats/completion?fields=menu&completion_fields=na*,x").await;
    assert_eq!(some["fields"], json!({ "name.typed": all["fields"]["name.typed"] }));
    assert_eq!(sizes("/none/_stats?fields=*").await, json!({ "size_in_bytes": 0, "fields": {} }));
    assert_eq!(sizes("/tea/_stats?fields=").await, json!({ "size_in_bytes": all["size_in_bytes"] }));

    let filled = json!({ "query": { "exists": { "field": "menu" } } });
    let answer = api.search("/tea/_search", filled).await;
    assert_eq!(
        (&answer["hits"]["hits"][0]["_id"], &answer["hits"]["total"]["value"]),
        (&json!("2"), &json!(1))
    );
    let path = "/tea/_field_caps?fields=menu,unused&include_empty_fields=false";
    let (_, answer) = api.call(Method::GET, path, String::new()).await;
    let kind = &answer["fields"]["menu"]["completion"];
    assert_eq!((&kind["searchable"], &kind["aggregatable"]), (&json!(true), &json!(false)), "{answer}");
    assert!(answer["fields"].get("unused").is_none(), "{answer}");

    // They are returned as they were given, and sub-fields have the texts.
    let sub_fields = json!({ "words": { "type": "text", "store": true }, "whole": { "type": "keyword" } });
    let mapping = json!({ "mappings": { "properties": {
        "drink": { "type": "completion", "fields": sub_fields }, "any": { "type": "alias", "path": "drink" }
    } } });
    api.create("menu", mapping).await;
    let drinks = json!([{ "input": ["Mint tea", "Tea"], "weight": 3 }, "Cocoa"]);
    api.fill("menu", &[vec![json!({ "drink": drinks })]]).await;
    let body = json!({
        "_source": false, "fields": ["drink*", "any"], "query": { "match": { "drink.words": "tea" } },
        "highlight": { "fields": { "drink.words": {} } }
    });
    let answer = api.search("/menu/_search", body).await;
    let (hit, inputs) = (&answer["hits"]["hits"][0], ["Mint tea", "Tea", "Cocoa"]);
    let expected = json!({ "drink": drinks, "any": drinks, "drink.words": inputs, "drink.whole": inputs });
    assert_eq!(hit["fields"], expected);
    assert_eq!(hit["highlight"]["drink.words"], json!(["Mint <em>tea</em>", "<em>Tea</em>"]));
    let answer = api.search("/menu/_search", json!({ "stored_fields": ["drink.words"] })).await;
    assert_eq!(answer["hits"]["hits"][0]["fields"], json!({ "drink.words": inputs }));

    // They are for nothing else.
    let no_column = "Fielddata is not supported on field [menu] of type [completion]";
    for (body, why) in [
        (json!({ "sort": ["menu"] }), no_column),
        (json!({ "docvalue_fields": ["menu"] }), no_column),
        (json!({ "docvalue_fields": ["men*"] }), no_column),
        (
            json!({ "fields": [{ "field": "menu", "format": "x" }] }),
            "error fetching [menu]: Field [menu] of type [completion] doesn't support formats.",
        ),
        (json!({ "aggs": { "a": { "terms": { "field": "menu" } } } }), no_column),
        (json!({ "query": { "prefix": { "menu": "a" } } }), "Can only use prefix queries on"),
        (json!({ "query": { "range": { "menu": { "gte": "a" } } } }), "does not support range queries"),
        (json!({ "query": { "match": { "menu": "tea" } } }), "searching for words in the field [menu]"),
        (json!({ "query": { "term": { "menu": "tea" } } }), "searching for words in the field [menu]"),
    ] {
        let (status, answer) = api.refused("/tea/_search", body).await;
        assert_eq!(status, 400, "{answer}");
        assert!(answer["error"]["root_cause"][0]["reason"].as_str().unwrap().contains(why), "{answer}");
    }
    // An index without the field fails, and the other does not.
    let answer = api.search("/tea,none/_search", typed("gre")).await;
    assert_eq!((&texts(&answer)[0], &answer["_shards"]["failed"]), (&vec!["Grey".to_string()], &json!(1)));
}

#[tokio::test]
async fn a_profile_tells_what_took_how_long() {
    let api = Api::new();
    let properties = json!({ "t": { "type": "text" }, "k": { "type": "keyword" }, "n": { "type": "long" } });
    for index in ["a", "b"] {
        api.create(index, mapping(properties.clone())).await;
        let of = |n: i64| json!({ "t": "some word", "k": index, "n": n });
        api.fill(index, &[vec![of(0), of(1)], vec![of(2)]]).await;
    }
    let body = json!({
        "profile": true, "size": 4, "_source": ["n"], "docvalue_fields": ["n"], "explain": true,
        "query": { "bool": { "must": [{ "match": { "t": "word" } }], "filter": [{ "term": { "k": "a" } }] } },
        "rescore": { "window_size": 2, "query": { "rescore_query": { "match": { "t": "some" } } } },
        "aggs": { "most": { "max": { "field": "n" } } },
    });
    let answer = api.search("/a,b/_search", body.clone()).await;
    let shards = answer["profile"]["shards"].as_array().unwrap();
    assert_eq!(shards.len(), 2, "{answer}");
    let shard = shards.iter().find(|shard| shard["index"] == "a").unwrap();
    let node = shard["node_id"].as_str().unwrap();
    assert_eq!(shard["id"], format!("[{node}][a][0]"));
    let nodes = api.ok("GET", "/_nodes", Value::Null).await;
    assert!(nodes["nodes"][node].is_object(), "{node}: {nodes}");

    let took = |part: &Value| part["time_in_nanos"].as_u64().unwrap_or_else(|| panic!("{part}"));
    let query = &shard["searches"][0]["query"];
    assert_eq!(query[0]["description"], "+t:word #k:a");
    assert_eq!(query[0]["breakdown"]["next_doc_count"], 3);
    assert_eq!((&query[1]["description"], &query[1]["debug"]["rescorer"]), (&json!("t:some"), &json!(0)));
    let fetch = &shard["fetch"];
    let steps = fetch["children"].as_array().unwrap();
    let names: Vec<&str> = steps.iter().map(|step| step["type"].as_str().unwrap()).collect();
    assert_eq!(names, ["ExplainPhase", "FetchDocValuesPhase", "FetchSourcePhase"]);
    let collectors = &shard["searches"][0]["collector"];
    for part in [&query[0], &query[1], &collectors[0], &collectors[1], &shard["rescore"][0], fetch] {
        assert!(took(part) > 0, "{shard}");
    }
    assert!(steps.iter().map(took).sum::<u64>() < took(fetch), "{fetch}");
    // Nothing of the other index is on the page.
    assert!(shards.iter().any(|shard| shard["index"] == "b" && shard.get("fetch").is_none()), "{answer}");

    // The rest of the answer is the same without it.
    let mut plain = body;
    plain.as_object_mut().unwrap().remove("profile");
    let plain = api.search("/a,b/_search", plain).await;
    assert_eq!((&plain["hits"], &plain["aggregations"]), (&answer["hits"], &answer["aggregations"]));
    assert!(plain.get("profile").is_none());
}

#[tokio::test]
async fn the_words_of_a_document_are_told_with_where_they_are() {
    let api = Api::new();
    let properties = json!({
        "t": { "type": "text", "term_vector": "with_positions_offsets",
               "fields": { "k": { "type": "keyword" }, "e": { "type": "text", "analyzer": "english" } } },
        "u": { "type": "text" },
        "n": { "type": "integer" },
        "p": { "type": "text", "analyzer": "pairs" },
    });
    let mut body = mapping(properties);
    body["settings"]["analysis"] = json!({
        "filter": { "pairs": { "type": "shingle" } },
        "analyzer": { "pairs": { "tokenizer": "standard", "filter": ["pairs"] } },
    });
    api.create("v", body).await;
    let first = json!({ "t": ["The 🦊 fox", "fox foxes"], "u": "something else", "n": 5, "p": "a b" });
    api.fill("v", &[vec![first], vec![json!({ "t": "a fox" }), json!({ "t": "a a dog" })]]).await;

    let answer = api.ok("GET", "/v/_termvectors/0?term_statistics=true", Value::Null).await;
    assert_eq!(
        (&answer["found"], &answer["_version"], &answer["_id"]),
        (&json!(true), &json!(1), &json!("0"))
    );
    // Offsets count as Java does, and there is room between two values.
    let fox = json!({
        "doc_freq": 2, "ttf": 3, "term_freq": 2,
        "tokens": [
            { "position": 2, "start_offset": 7, "end_offset": 10 },
            { "position": 103, "start_offset": 11, "end_offset": 14 },
        ],
    });
    let fields = answer["term_vectors"].as_object().unwrap();
    assert_eq!(fields.keys().collect::<Vec<_>>(), ["t"]);
    assert_eq!(fields["t"]["terms"]["fox"], fox, "{answer}");
    let statistics = json!({ "doc_count": 3, "sum_doc_freq": 8, "sum_ttf": 10 });
    assert_eq!(fields["t"]["field_statistics"], statistics, "{answer}");

    // Others are taken apart when they are asked for.
    let body = json!({
        "fields": ["t.*", "u", "n", "nothing"], "offsets": false, "field_statistics": false,
        "per_field_analyzer": { "u": "keyword" },
    });
    let answer = api.ok("POST", "/v/_termvectors/0", body).await;
    let wanted = json!({
        "t.e": { "terms": {
            "🦊": { "term_freq": 1, "tokens": [{ "position": 1 }] },
            "fox": { "term_freq": 3, "tokens": [{ "position": 2 }, { "position": 103 }, { "position": 104 }] },
        } },
        "t.k": { "terms": {
            "The 🦊 fox": { "term_freq": 1, "tokens": [{ "position": 0 }] },
            "fox foxes": { "term_freq": 1, "tokens": [{ "position": 1 }] },
        } },
        "u": { "terms": { "something else": { "term_freq": 1, "tokens": [{ "position": 0 }] } } },
    });
    assert_eq!(answer["term_vectors"], wanted, "{answer}");

    // The words that tell most of a document that is not in the index.
    let body = json!({
        "doc": { "t": "a dog dog fox wolf" }, "fields": ["t"], "offsets": false, "positions": false,
        "filter": { "max_num_terms": 2 },
    });
    let answer = api.ok("POST", "/v/_termvectors", body).await;
    assert!(answer.get("_id").is_none() && answer["found"] == true, "{answer}");
    let terms = answer["term_vectors"]["t"]["terms"].as_object().unwrap();
    assert_eq!(terms.keys().collect::<Vec<_>>(), ["a", "dog"]);
    let score = 2.0 * (1.0 + (4.0f64 / 2.0).ln());
    assert!((terms["dog"]["score"].as_f64().unwrap() - score).abs() < 1e-5, "{answer}");

    let body = json!({
        "docs": [{ "_id": "1" }, { "_id": "9" }, { "_index": "none", "_id": "1" }, { "_id": "1", "version": 7 }],
        "parameters": { "positions": false, "offsets": false, "field_statistics": false },
    });
    let answer = api.ok("POST", "/v/_mtermvectors", body).await;
    let words = json!({ "t": { "terms": { "a": { "term_freq": 1 }, "fox": { "term_freq": 1 } } } });
    assert_eq!(answer["docs"][0]["term_vectors"], words, "{answer}");
    assert_eq!(answer["docs"][1]["found"], false);
    assert_eq!(answer["docs"][2]["error"]["type"], "index_not_found_exception");
    assert_eq!(answer["docs"][3]["error"]["type"], "version_conflict_engine_exception");

    for (path, body, reason) in [
        ("/v/_termvectors", json!({}), "id or doc is missing"),
        ("/v/_termvectors/0", json!({ "doc": {} }), "but not both"),
        ("/v/_termvectors/0", json!({ "filter": 3 }), "[filter] must be an object"),
        ("/v/_termvectors/0", json!({ "filter": { "foo": 3 } }), "[foo] is not valid for filter"),
        ("/v/_termvectors/0", json!({ "foo": 3 }), "unknown field [foo]"),
        ("/v/_termvectors/0", json!({ "fields": ["p"] }), "[p] are not supported yet"),
        ("/v/_termvectors/0?foo=1", json!({}), "unrecognized parameter: [foo]"),
        ("/_mtermvectors", json!({ "ids": ["1"] }), "index is missing"),
        ("/v/_mtermvectors", json!({}), "no documents requested"),
    ] {
        let (status, why) = api.refusal("POST", path, body.clone()).await;
        assert!(status == 400 && why.contains(reason), "{path} {body}: {status} {why}");
    }

    // Without the source they are those of values that are stored by
    // themselves.
    let kept = |more: Value| {
        let mut field = json!({ "type": "text" });
        field.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        field
    };
    let vector = json!({ "term_vector": "yes" });
    let sub = json!({ "store": true, "fields": { "k": kept(json!({})), "v": kept(vector.clone()) } });
    let fields = json!({ "a": kept(vector), "b": kept(json!({})), "s": kept(sub) });
    let document = json!({ "a": "red", "b": "red fox", "s": "blue fox" });
    for (index, source) in [("none", json!({ "enabled": false })), ("part", json!({ "excludes": ["*"] }))] {
        api.create(index, json!({ "mappings": { "_source": source, "properties": fields } })).await;
        api.fill(index, &[vec![document.clone()]]).await;
        let path = format!("/{index}/_termvectors/0?fields=");
        for (named, wanted) in [("b,s", ["s"]), ("s.*", ["s.v"])] {
            let answer = api.ok("GET", &format!("{path}{named}"), Value::Null).await;
            let vectors = answer["term_vectors"].as_object().unwrap();
            assert!(answer["found"] == true && vectors.keys().eq(&wanted), "{named}: {answer}");
            assert!(vectors.values().all(|field| field["terms"]["blue"]["term_freq"] == 1), "{answer}");
        }
        let (status, why) = api.refusal("GET", &format!("{path}a"), Value::Null).await;
        assert!(status == 400 && why.contains("term vectors of [a]"), "{why}");
    }
}

#[tokio::test]
async fn rankings_are_judged_by_ratings() {
    let api = Api::new();
    let of = |n: i64| json!({ "n": n, "t": if n < 3 { "low" } else { "high" } });
    let documents: Vec<Value> = (0..5).map(of).collect();
    api.index("r", json!({ "n": { "type": "long" }, "t": { "type": "text" } }), &documents).await;
    api.ok("PUT", "/r/_alias/other", Value::Null).await;
    let rating = |id: &str, rating: i64| json!({ "_index": "r", "_id": id, "rating": rating });
    let ratings = json!([rating("0", 1), rating("2", 3), rating("4", 2)]);
    let body = json!({
        "requests": [
            { "id": "all", "ratings": ratings, "summary_fields": ["n"],
              "request": { "sort": ["n"], "size": 1 } },
            { "id": "some", "ratings": ratings, "template_id": "word", "params": { "w": "high" } },
            { "id": "broken", "ratings": [], "request": { "sort": ["nothing"] } },
        ],
        "templates": [{ "id": "word", "template": { "source": { "query": { "match": { "t": "{{w}}" } } } } }],
        "metric": { "precision": { "k": 4 } },
    });
    for path in ["/r/_rank_eval", "/other/_rank_eval", "/_rank_eval?search_type=query_then_fetch"] {
        let answer = api.ok("POST", path, body.clone()).await;
        // As many hits as the metric looks at, and what they are rated.
        let all = &answer["details"]["all"];
        let ids = |list: &Value, id: &dyn Fn(&Value) -> Value| -> Value {
            list.as_array().unwrap().iter().map(id).collect()
        };
        let hits = ids(&all["hits"], &|hit| json!([hit["hit"]["_id"], hit["rating"], hit["hit"]["_source"]]));
        let wanted = json!([["0", 1, { "n": 0 }], ["1", null, { "n": 1 }], ["2", 3, { "n": 2 }], ["3", null, { "n": 3 }]]);
        assert_eq!(hits, wanted, "{answer}");
        assert_eq!(
            all["unrated_docs"],
            json!([{ "_index": "r", "_id": "1" }, { "_index": "r", "_id": "3" }])
        );
        let details = json!({ "precision": { "docs_retrieved": 4, "relevant_docs_retrieved": 2 } });
        assert_eq!((&all["metric_score"], &all["metric_details"]), (&json!(0.5), &details));
        assert!(answer["details"]["some"]["hits"][0]["hit"].get("_source").is_none(), "{answer}");
        assert_eq!(answer["metric_score"], 0.5);
        // What fails does so by itself.
        let reasons = answer["failures"]["broken"]["error"]["root_cause"].to_string();
        assert!(reasons.contains("No mapping found for [nothing]"), "{answer}");
    }
    let refused = |requests: Value, metric: Value| json!({ "requests": requests, "metric": metric });
    let one = |request: Value| json!([{ "id": "q", "request": request, "ratings": [] }]);
    for (body, reason) in [
        (refused(json!([]), json!({ "dcg": {} })), "at least one search"),
        (refused(one(json!({ "aggs": {} })), json!({ "dcg": {} })), "should not contain aggregations"),
        (refused(one(json!({ "explain": true })), json!({ "dcg": {} })), "should not use explain"),
        (refused(one(json!({})), json!({ "foo": {} })), "unknown field [foo]"),
        (refused(json!([{ "id": "q", "ratings": [] }]), json!({ "dcg": {} })), "[template_id]"),
        (json!({ "requests": one(json!({})) }), "Required [metric]"),
    ] {
        let (status, answer) = api.refused("/r/_rank_eval", body.clone()).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{body}: {answer}");
    }
}

#[tokio::test]
async fn searches_are_filled_in_from_templates() {
    let api = Api::new();
    let documents: Vec<Value> = ["one", "two", "say \"two\""].map(|t| json!({ "t": t })).to_vec();
    api.index("s", json!({ "t": { "type": "text" } }), &documents).await;
    let template =
        json!({ "query": { "match": { "t": "{{word}}" } }, "size": "{{size}}{{^size}}5{{/size}}" });
    let filled = |params: Value| json!({ "source": template, "params": params });
    let answer = api.ok("POST", "/_render/template", filled(json!({ "word": "a \"b\"" }))).await;
    assert_eq!(answer["template_output"], json!({ "query": { "match": { "t": "a \"b\"" } }, "size": "5" }));

    let mut body = filled(json!({ "word": "two", "size": 1 }));
    let answer = api.search("/s/_search/template", body.clone()).await;
    assert_eq!((&answer["hits"]["total"]["value"], hits(&answer).len()), (&json!(2), 1), "{answer}");
    // The same request with other parameters is another one, also for the
    // cache, and options may stand next to the template.
    body["params"]["word"] = "one".into();
    body["explain"] = true.into();
    let answer = api.search("/_search/template", body.clone()).await;
    assert_eq!(ids(&answer), ["0"]);
    assert!(hits(&answer)[0]["_explanation"].is_object());
    let answer = api.search("/_search/template?explain=false", body.clone()).await;
    assert!(hits(&answer)[0].get("_explanation").is_none());

    let broken = json!({ "source": "{\"query\": {", "params": {} });
    let unclosed = json!({ "source": "{\"a\": \"{{{word}}\"}" });
    let stored = json!({ "id": "nothing" });
    let lines: String =
        [&body, &broken, &unclosed, &stored].iter().map(|body| format!("{{}}\n{body}\n")).collect();
    let answer = api.ok("POST", "/s/_msearch/template", lines.into()).await;
    let of = |n: usize| &answer["responses"][n];
    assert_eq!(ids(of(0)), ["0"], "{answer}");
    let causes: Vec<_> =
        (1..4).map(|n| (&of(n)["status"], &of(n)["error"]["root_cause"][0]["type"])).collect();
    let wanted = [
        (&json!(400), &json!("x_content_e_o_f_exception")),
        (&json!(400), &json!("script_exception")),
        (&json!(404), &json!("resource_not_found_exception")),
    ];
    assert_eq!(causes, wanted, "{answer}");
    assert_eq!(of(1)["error"]["reason"], "[1:12] Unexpected end of file");

    for (path, body, reason) in [
        ("/s/_search/template", json!({ "source": "" }), "template is missing"),
        ("/s/_msearch/template", json!("{}\n{\"params\": {}}\n"), "template is missing"),
        ("/s/_search/template?size=3", body, "unrecognized parameter: [size]"),
        ("/s/_search/template", json!({ "source": "{{x}}" }), "must become an object"),
        ("/_render/template", json!({ "source": "{}", "foo": 1 }), "unknown field [foo]"),
        ("/_render/template", Value::Null, "request body or source parameter is required"),
    ] {
        let (status, why) = api.refusal("POST", path, body).await;
        assert!(status == 400 && why.contains(reason), "{path}: {status} {why}");
    }
}

#[tokio::test]
async fn searches_keep_the_order_they_are_written_in() {
    let api = Api::new();
    let documents = [("b", 1), ("a", 1), ("b", 2), ("a", 2)].map(|(t, n)| json!({ "t": t, "n": n }));
    api.index("o", json!({ "t": { "type": "keyword" }, "n": { "type": "long" } }), &documents).await;
    let by = |sort: &str| format!(r#"{{"sort":{sort},"size":4}}"#);
    let (tag_first, number_first) = (by(r#"{"t":"asc","n":"desc"}"#), by(r#"{"n":"desc","t":"asc"}"#));
    for (body, expected) in [(&tag_first, ["3", "1", "2", "0"]), (&number_first, ["3", "2", "1", "0"])] {
        let read = async |path: &str, body: String| {
            let (status, answer) = api.call(Method::POST, path, body).await;
            assert_eq!(status, 200, "{path}: {answer}");
            answer
        };
        assert_eq!(ids(&read("/o/_search", body.clone()).await), expected);
        let answer = read("/o/_msearch", format!("{{}}\n{body}\n")).await;
        assert_eq!(ids(&answer["responses"][0]), expected);
        // Templates are text, or objects that become the text of these.
        for source in [body.clone(), Value::from(body.as_str()).to_string()] {
            let request = format!(r#"{{"source":{source},"explain":false}}"#);
            assert_eq!(ids(&read("/o/_search/template", request.clone()).await), expected);
            let answer = read("/_render/template", format!(r#"{{"source":{source}}}"#)).await;
            assert_eq!(answer["template_output"], serde_json::from_str::<Value>(body).unwrap());
            let answer = read("/o/_msearch/template", format!("{{}}\n{request}\n")).await;
            assert_eq!(ids(&answer["responses"][0]), expected);
        }
        // The next pages go on in the same order.
        let page = read("/o/_search?scroll=1m", body.replace(r#""size":4"#, r#""size":2"#)).await;
        assert_eq!(ids(&page), expected[..2]);
        let next = json!({ "scroll": "1m", "scroll_id": page["_scroll_id"] });
        assert_eq!(ids(&read("/_search/scroll", next.to_string()).await), expected[2..]);
    }
}

#[tokio::test]
async fn templates_are_called_by_name() {
    let api = Api::new();
    let documents: Vec<Value> = ["one", "two"].map(|t| json!({ "t": t })).to_vec();
    api.index("s", json!({ "t": { "type": "text" } }), &documents).await;
    let template = |source: Value| json!({ "script": { "lang": "mustache", "source": source } });
    let by_word = json!({ "query": { "match": { "t": "{{word}}" } } });
    api.ok("PUT", "/_scripts/by-word", template(by_word.clone())).await;
    api.ok("PUT", "/_scripts/sum", json!({ "script": { "lang": "painless", "source": "1 + 1" } })).await;

    let word = |word: &str| json!({ "word": word });
    let filled = |word: &str| json!({ "query": { "match": { "t": word } } });
    let body = json!({ "id": "by-word", "params": word("two") });
    assert_eq!(ids(&api.search("/s/_search/template", body.clone()).await), ["1"]);
    assert_eq!(api.ok("POST", "/_render/template", body.clone()).await["template_output"], filled("two"));
    // The name in the URL goes before anything in the body, and there a
    // template goes before a name.
    let both = json!({ "id": "nothing", "source": { "size": 1 }, "params": word("one") });
    let answer = api.ok("POST", "/_render/template/by-word", both.clone()).await;
    assert_eq!(answer["template_output"], filled("one"));
    assert_eq!(api.ok("POST", "/_render/template", both).await["template_output"], json!({ "size": 1 }));

    let bodies = [
        body,
        json!({ "id": "nothing" }),
        json!({ "id": "by-word", "params": word("one") }),
        json!({ "id": "sum" }),
    ];
    let lines: String = bodies.iter().map(|body| format!("{{}}\n{body}\n")).collect();
    let answer = api.ok("POST", "/s/_msearch/template", lines.into()).await;
    let of = |n: usize| &answer["responses"][n];
    assert_eq!([ids(of(0)), ids(of(2))], [["1"], ["0"]], "{answer}");
    assert_eq!((&of(1)["status"], &of(3)["status"]), (&json!(404), &json!(400)), "{answer}");
    assert_eq!(of(1)["error"]["reason"], "unable to find script [nothing] in cluster state");

    let ranking = |id: &str| {
        json!({
            "requests": [{ "id": "q", "template_id": "t", "params": word("two"),
                           "ratings": [{ "_index": "s", "_id": "1", "rating": 1 }] }],
            "templates": [{ "id": "t", "template": { "id": id } }],
            "metric": { "precision": {} },
        })
    };
    assert_eq!(api.ok("POST", "/s/_rank_eval", ranking("by-word")).await["metric_score"], 1.0);
    assert_eq!(api.refused("/s/_rank_eval", ranking("nothing")).await.0, 404);

    // A template that has been replaced or removed is not used any more.
    api.ok("PUT", "/_scripts/by-word", template(json!({ "size": 0 }))).await;
    let call = json!({ "id": "by-word", "params": word("two") });
    let answer = api.search("/s/_search/template", call.clone()).await;
    assert_eq!((&answer["hits"]["total"]["value"], hits(&answer).len()), (&json!(2), 0));
    api.ok("DELETE", "/_scripts/by-word", Value::Null).await;
    assert_eq!(api.refused("/s/_search/template", call).await.0, 404);
}

/// A document with two values and an index beside it whose field has no
/// offsets. The first holds texts up to `limit` for short enough.
async fn with_marks(limit: usize) -> Api {
    let api = Api::new();
    let vectors = json!({ "type": "text", "term_vector": "with_positions_offsets" });
    let mut body = vectors.clone();
    body["fields"] = json!({ "spaced": vectors });
    body["fields"]["spaced"]["analyzer"] = "whitespace".into();
    let fields = json!({ "title": { "type": "text" }, "tag": { "type": "keyword" }, "body": body });
    let settings = json!({ "highlight": { "max_analyzed_offset": limit, "max_number_of_fragments": 20 } });
    api.create("a", json!({ "settings": { "index": settings }, "mappings": { "properties": fields } })).await;
    let texts = [
        "Quick brown foxes. They jump over the lazy dog. A quick dog sleeps.",
        "The dog is brown, and quick.",
    ];
    api.fill("a", &[vec![json!({ "title": "A <ball> valve", "tag": "ball valve", "body": texts })]]).await;
    api.create("b", mapping(json!({ "body": { "type": "text" } }))).await;
    api.fill("b", &[vec![json!({ "body": format!("A dog. {}", "No more. ".repeat(10)) })]]).await;
    api
}

/// The answers are those of Elasticsearch 9.6.
#[tokio::test]
async fn next_to_vectors_every_word_is_marked_for_itself() {
    let api = Api::new();
    let vector = json!({ "type": "dense_vector", "dims": 2, "similarity": "l2_norm" });
    api.create("a", mapping(json!({ "t": { "type": "text" }, "v": vector }))).await;
    let texts = ["The quick brown fox is brown.", "A quick red cat."].iter().zip([[1, 2], [1, 1]]);
    let docs: Vec<Value> = texts.map(|(text, vector)| json!({ "t": text, "v": vector })).collect();
    api.fill("a", &[docs]).await;
    let phrase = json!({ "match_phrase": { "t": "quick brown fox" } });
    let near = json!({ "field": "v", "query_vector": [1, 2], "k": 2, "num_candidates": 10 });
    let clause = json!({ "knn": near });
    let mut filtered = near.clone();
    filtered["filter"] = phrase.clone();
    let single = json!("The <em>quick</em> <em>brown</em> <em>fox</em> is brown.");
    let whole = json!("The <em>quick brown fox</em> is brown.");
    let plain = json!({ "fields": { "t": {} } });
    let own = |query: Value| json!({ "fields": { "t": { "highlight_query": query } } });
    let either = json!({ "bool": { "should": [phrase, clause] } });
    let without = json!({ "bool": { "must": [phrase], "must_not": [{ "knn": {
        "field": "v", "query_vector": [1, 0], "k": 1, "num_candidates": 10,
    } }] } });
    let cases = [
        (json!({ "query": phrase, "highlight": plain }), &whole),
        (json!({ "query": phrase, "knn": near, "highlight": plain }), &single),
        (json!({ "query": either, "highlight": plain }), &single),
        (json!({ "query": without, "highlight": plain }), &single),
        (json!({ "query": phrase, "highlight": own(either.clone()) }), &single),
        // What is marked by its own query is not about vectors.
        (json!({ "knn": near, "highlight": own(phrase.clone()) }), &whole),
        // The filter of a clause is nothing to mark.
        (json!({ "query": { "knn": filtered }, "highlight": plain }), &Value::Null),
    ];
    for (body, expected) in cases {
        let found = api.search("/a/_search", body.clone()).await;
        assert_eq!(found["hits"]["hits"][0]["highlight"]["t"][0], *expected, "{body}");
    }
}

/// The answers are those of Elasticsearch 9.6.
#[tokio::test]
async fn what_a_query_string_finds_is_marked_in_the_fields_it_names() {
    let api = Api::new();
    api.create("a", mapping(json!({ "t": { "type": "text" }, "b": { "type": "text" } }))).await;
    let doc = json!({ "t": "The quick fox and a t, a quick dog.", "b": "A lazy dog, and b." });
    api.fill("a", &[vec![doc]]).await;
    let text = |query: &str| json!({ "query_string": { "query": query } });
    let simple = json!({ "simple_query_string": { "query": "foz~1 + la*", "fields": ["t", "b"] } });
    let quick = "The <em>quick</em> fox and a t, a <em>quick</em> dog.";
    let dog = "The quick fox and a t, a quick <em>dog</em>.";
    let lazy = "A <em>lazy</em> dog, and b.";
    let weighed = json!({ "filter": { "match": { "t": "quick" } }, "weight": 2 });
    let cases = [
        (text("t:quick b:dog"), json!({ "t": [quick], "b": ["A lazy <em>dog</em>, and b."] })),
        (text("(t:qui* OR b:lazy) AND NOT b:cat"), json!({ "t": [quick], "b": [lazy] })),
        (
            text("\"quick dog\" lazy"),
            json!({ "t": ["The quick fox and a t, a <em>quick dog</em>."], "b": [lazy] }),
        ),
        (simple, json!({ "t": ["The quick <em>fox</em> and a t, a quick dog."], "b": [lazy] })),
        // Having a field is about no word in it, also not about its name.
        (text("t:*"), Value::Null),
        (text("_exists_:t dog"), json!({ "t": [dog], "b": ["A lazy <em>dog</em>, and b."] })),
        // What only decides on a score is not what was looked for.
        (
            json!({ "function_score": { "query": { "match": { "t": "dog" } }, "functions": [weighed] } }),
            json!({ "t": [dog] }),
        ),
    ];
    for (query, expected) in cases {
        let body = json!({ "query": query, "highlight": { "fields": { "t": {}, "b": {} } } });
        let found = api.search("/a/_search", body).await;
        assert_eq!(found["hits"]["hits"][0]["highlight"], expected, "{query}");
    }
}

/// The answers are those of Elasticsearch 9.6.
#[tokio::test]
async fn what_matches_is_marked() {
    let api = with_marks(100).await;
    let body = |text: &str| json!({ "match": { "body": text } });
    let both = body("quick dog");
    let phrase = json!({ "match_phrase": { "body": "quick dog" } });
    let nested = json!({ "bool": { "must": [body("brown"), { "match": { "title": "absent" } }] } });
    let nested = json!({ "bool": { "should": [nested, body("sleeps")] } });
    let of = |options: Value| json!({ "fields": { "body": options } });
    let cases = [
        // Whole sentences, as many as fit.
        (
            &both,
            of(json!({})),
            json!({ "body": [
                "<em>Quick</em> brown foxes. They jump over the lazy <em>dog</em>. A <em>quick</em> <em>dog</em> sleeps.",
                "The <em>dog</em> is brown, and <em>quick</em>.",
            ] }),
        ),
        (
            &both,
            json!({ "order": "score", "number_of_fragments": 2, "fields": { "body": { "fragment_size": 20 } } }),
            json!({ "body": ["A <em>quick</em> <em>dog</em> sleeps.", "<em>quick</em>."] }),
        ),
        (
            &both,
            of(json!({ "boundary_scanner": "word", "fragment_size": 12, "number_of_fragments": 2 })),
            json!({ "body": ["<em>Quick</em>", "<em>dog</em>"] }),
        ),
        // A phrase is one thing, unless every word counts as itself.
        (&phrase, of(json!({})), json!({ "body": ["A <em>quick dog</em> sleeps."] })),
        (
            &phrase,
            of(json!({ "type": "plain", "fragment_size": 20 })),
            json!({ "body": [" lazy dog. A <em>quick</em> <em>dog</em> sleeps."] }),
        ),
        (
            &phrase,
            of(json!({ "type": "fvh", "fragment_size": 20 })),
            json!({ "body": ["dog. A <em>quick dog</em> sleeps"] }),
        ),
        // Of a clause that does not match as a whole, nothing is marked.
        (&nested, of(json!({})), json!({ "body": ["A quick dog <em>sleeps</em>."] })),
        (
            &nested,
            of(json!({ "type": "plain", "fragment_size": 30 })),
            json!({ "body": [
                "Quick <em>brown</em> foxes. They jump",
                " over the lazy dog. A quick dog <em>sleeps</em>.", "The dog is <em>brown</em>, and quick.",
            ] }),
        ),
        (
            &both,
            json!({ "encoder": "html", "require_field_match": false, "number_of_fragments": 1, "fields": {
                "title": { "highlight_query": { "match": { "body": "valve" } } }, "tag": {},
                "body": { "fragment_size": 10, "highlight_query": { "match": { "title": "lazy" } } },
            } }),
            json!({ "title": ["A &lt;ball&gt; <em>valve</em>"], "body": ["over the <em>lazy</em>"] }),
        ),
        (
            &both,
            json!({ "fields": {
                "title": { "no_match_size": 8 },
                "body": { "no_match_size": 25, "highlight_query": body("absent") },
            } }),
            json!({ "title": ["A <ball>"], "body": ["Quick brown foxes. They jump"] }),
        ),
        (
            &json!({ "bool": { "should": [{ "match": { "body.spaced": "dog." } }, body("brown")] } }),
            json!({ "pre_tags": ["["], "post_tags": ["]"], "fields": { "body": { "matched_fields": ["body.spaced"] } } }),
            json!({ "body": [
                "Quick [brown] foxes. They jump over the lazy [dog.] A quick dog sleeps.",
                "The dog is [brown], and quick.",
            ] }),
        ),
        (
            &both,
            json!({ "tags_schema": "styled", "fields": {
                "body": { "type": "fvh", "number_of_fragments": 1, "fragment_size": 18, "order": "score" },
            } }),
            json!({ "body": ["lazy <em class=\"hlt2\">dog</em>. A <em class=\"hlt1\">quick</em> dog"] }),
        ),
        (
            &json!({ "prefix": { "tag": "ball" } }),
            json!({ "fields": { "t*": {} } }),
            json!({ "tag": ["<em>ball valve</em>"] }),
        ),
    ];
    for (query, options, expected) in cases {
        let answer = api.search("/a/_search", json!({ "query": query, "highlight": options })).await;
        assert_eq!(hits(&answer)[0]["highlight"], expected, "{query} {options}");
    }
}

/// Expected is what Elasticsearch 9.6 answers.
#[tokio::test]
async fn what_all_documents_have_is_shown_only_where_nothing_matches() {
    let api = Api::new();
    let constant = |value: &str| json!({ "type": "constant_keyword", "value": value });
    let mapping = json!({ "mappings": { "properties": {
        "c": constant("red fox. A dog & cat"), "other": { "type": "alias", "path": "c" },
        "t": { "type": "text", "fields": { "c": constant("the same") } },
        "k": { "type": "keyword" }, "later": { "type": "constant_keyword" }
    } } });
    api.create("a", mapping).await;
    api.fill("a", &[vec![json!({ "k": "x" })]]).await;
    let shown = async |query: Value, kind: &str, options: Value| {
        let fields =
            json!({ "c": options, "other": options, "t.c": options, "later": options, "o*": options });
        let highlight = json!({ "type": kind, "fields": fields });
        let answer = api.search("/a/_search", json!({ "query": query, "highlight": highlight })).await;
        answer["hits"]["hits"][0].get("highlight").cloned().unwrap_or_default()
    };
    let all = json!({ "match_all": {} });
    let least = json!({ "no_match_size": 7 });
    let begun = json!({ "c": ["red fox."], "other": ["red fox."], "t.c": ["the same"] });
    assert_eq!(shown(all.clone(), "unified", least.clone()).await, begun);
    // This one shows whole words or nothing.
    assert_eq!(shown(all.clone(), "plain", least).await, Value::Null);
    let whole =
        json!({ "c": ["red fox. A dog & cat"], "other": ["red fox. A dog & cat"], "t.c": ["the same"] });
    assert_eq!(shown(all, "plain", json!({ "no_match_size": 20 })).await, whole);
    // It is not looked for, so it is not marked.
    let own = json!({ "match": { "c": "red fox. A dog & cat" } });
    assert_eq!(shown(own, "unified", json!({})).await, Value::Null);
    let body = json!({ "highlight": { "type": "fvh", "fields": { "other": {} } } });
    let (status, answer) = api.refused("/a/_search", body).await;
    let why = answer["error"]["root_cause"][0]["reason"].as_str().unwrap();
    assert!(status == 400 && why.starts_with("the field [c] should be indexed with term vector"), "{answer}");
}

/// A clause that excludes documents counts for what is marked, unless it is
/// about a field whose words are only looked for, not looked up.
#[tokio::test]
async fn nothing_is_marked_in_what_a_query_excludes() {
    let api = Api::new();
    let properties = json!({
        "t": { "type": "text" }, "v": { "type": "text", "term_vector": "with_positions_offsets" },
        "k": { "type": "keyword" }, "n": { "type": "integer" }
    });
    api.create("a", mapping(properties)).await;
    let doc = |k: &str, n: i32| json!({ "t": "red fox", "v": "red fox", "k": k, "n": n });
    api.fill("a", &[vec![doc("yes", 0), doc("no", 1)]]).await;
    let marked = async |field: &str, excluded: Value| {
        let fox = json!({ "match": { field: "fox" } });
        let query = json!({ "bool": { "must": fox, "must_not": excluded } });
        let highlight = json!({ "fields": { field: { "highlight_query": query } } });
        let body = json!({ "highlight": highlight, "sort": "n" });
        let answer = api.search("/a/_search", body).await;
        hits(&answer).iter().map(|hit| hit.get("highlight").is_some()).collect::<Vec<_>>()
    };
    for field in ["t", "v"] {
        for excluded in [
            json!({ "term": { "k": "yes" } }),
            json!({ "range": { "n": { "lt": 1 } } }),
            json!({ "bool": { "must": [{ "prefix": { "k": "y" } }, { "exists": { "field": "t" } }] } }),
        ] {
            assert_eq!(marked(field, excluded.clone()).await, [false, true], "{field}: {excluded}");
        }
        assert_eq!(marked(field, json!({ "match_all": {} })).await, [false, false], "{field}");
        let red = json!({ "match": { field: "red" } });
        let either = json!({ "bool": { "should": [red, { "term": { "k": "yes" } }] } });
        assert_eq!(marked(field, either).await, [false, field == "t"], "{field}");
        let not = json!({ "bool": { "must_not": red } });
        assert_eq!(marked(field, not).await, [field == "v"; 2], "{field}");
        let own = [red, json!({ "prefix": { field: "re" } })];
        for excluded in own {
            assert_eq!(marked(field, excluded.clone()).await, [field == "t"; 2], "{field}: {excluded}");
        }
    }
}

#[tokio::test]
async fn what_is_left_out_of_a_source_is_nowhere_to_be_seen() {
    let api = Api::new();
    let objects = json!({ "n": { "type": "nested", "properties": { "m": { "type": "nested" } } } });
    api.create("all", mapping(objects.clone())).await;
    let kept = json!({ "_source": { "excludes": ["*.password"] }, "properties": objects });
    api.create("part", json!({ "mappings": kept })).await;
    let document = json!({
        "user": { "password.hash": "y", "name": "z" }, "user.password.hash": "x",
        "logins": [{ "password.old": [1], "at": 1 }, { "password.old": 2 }, { "password": { "a": 1 } }],
        "n": [{ "k": "a", "o": { "k": "z", "l": 1 }, "m": [{ "k": "b", "l": 1 }], "password.x": 1 }]
    });
    let shown = json!({
        "user": { "name": "z" }, "logins": [{ "at": 1 }],
        "n": [{ "k": "a", "o": { "k": "z", "l": 1 }, "m": [{ "k": "b", "l": 1 }] }]
    });
    for index in ["all", "part"] {
        api.fill(index, &[vec![document.clone()]]).await;
    }
    assert_eq!(api.ok("GET", "/part/_source/0", json!({})).await, shown);

    let hide = "_source_excludes=*.password";
    let filter = json!({ "excludes": ["*.password"] });
    let answer = api.ok("GET", &format!("/all/_source/0?{hide}"), json!({})).await;
    assert_eq!(answer, shown);
    let answer = api.ok("GET", &format!("/all/_doc/0?{hide}"), json!({})).await;
    assert_eq!(answer["_source"], shown);
    let answer = api.ok("POST", "/all/_mget", json!({ "docs": [{ "_id": "0", "_source": filter }] })).await;
    assert_eq!(answer["docs"][0]["_source"], shown);
    let all = json!({ "query": { "match_all": {} } });
    let answer = api.ok("POST", &format!("/all/_explain/0?{hide}"), all.clone()).await;
    assert_eq!(answer["get"]["_source"], shown);
    let answer = api.search(&format!("/all/_search?{hide}"), all).await;
    assert_eq!(hits(&answer)[0]["_source"], shown);
    let top = json!({ "top_hits": { "_source": filter } });
    let answer = api.search("/all/_search", json!({ "_source": filter, "aggs": { "top": top } })).await;
    assert_eq!(hits(&answer)[0]["_source"], shown);
    assert_eq!(answer["aggregations"]["top"]["hits"]["hits"][0]["_source"], shown);
    let copy = json!({ "source": { "index": "all", "_source": filter }, "dest": { "index": "copy" } });
    api.ok("POST", "/_reindex?refresh=true", copy).await;
    assert_eq!(api.ok("GET", "/copy/_source/0", json!({})).await, shown);
    let answer = api.ok("POST", &format!("/all/_update/0?{hide}"), json!({ "doc": { "user.b": 1 } })).await;
    assert_eq!(answer["get"]["_source"]["logins"], shown["logins"], "{answer}");
    assert_eq!(answer["get"]["_source"]["user"], shown["user"], "{answer}");

    // Of objects in a list, and of what an update returns, a star stands
    // for any part of a path.
    let nested = |path: &str| {
        let inner = json!({ "_source": ["*.k"] });
        json!({ "query": { "nested": { "path": path, "query": { "match_all": {} }, "inner_hits": inner } } })
    };
    let whole = json!({ "k": "a", "o": { "k": "z" }, "m": [{ "k": "b" }] });
    for (path, expected) in [("n", &whole), ("n.m", &json!({ "k": "b" }))] {
        let answer = api.search("/all/_search", nested(path)).await;
        assert_eq!(&hits(&answer)[0]["inner_hits"][path]["hits"]["hits"][0]["_source"], expected);
    }
    let top = json!({ "top": { "top_hits": { "_source": ["*.k"] } } });
    let aggs = json!({ "n": { "nested": { "path": "n" }, "aggs": top } });
    let answer = api.search("/all/_search", json!({ "size": 0, "aggs": aggs })).await;
    assert_eq!(answer["aggregations"]["n"]["top"]["hits"]["hits"][0]["_source"], whole);
    let change = json!({ "doc": { "c": 1 } });
    let answer = api.ok("POST", "/all/_update/0?_source_includes=*.k", change).await;
    assert_eq!(answer["get"]["_source"], json!({ "n": [whole] }));
    let answer = api.search("/all/_search", json!({ "_source": ["*.k"] })).await;
    assert_eq!(hits(&answer)[0]["_source"], json!({ "n": [{ "k": "a" }] }));
    let answer = api.search("/all/_search", json!({ "_source": ["*.k"], "fields": ["user.name"] })).await;
    assert_eq!(hits(&answer)[0]["_source"], json!({ "n": [whole] }));
}

#[tokio::test]
async fn objects_have_their_stored_values_without_a_source() {
    let api = Api::new();
    let stored = json!({ "type": "text", "store": true });
    let doc = json!({ "n": [
        { "t": ["quick fox", "red fox"], "u": "a fox", "m": [{ "w": ["b", "a", "b"] }, { "w": "fox" }] },
        { "t": "no animal", "m": { "w": "c" } },
    ]});
    let shown = json!({
        "stored_fields": ["n.t", "n.m.w"], "highlight": { "require_field_match": false, "fields": { "n.*": {} } },
    });
    let marks = json!({ "n.t": ["quick <em>fox</em>", "red <em>fox</em>"] });
    for (at, source) in
        [json!({ "enabled": false }), json!({ "excludes": ["n.t", "n.m", "n.u"] })].iter().enumerate()
    {
        for (included, name) in [(false, format!("a{at}")), (true, format!("b{at}"))] {
            let within = json!({ "type": "nested", "include_in_parent": included });
            let (mut n, mut m) = (within.clone(), within);
            m["properties"] = json!({ "w": { "type": "keyword", "store": true } });
            n["properties"] = json!({ "t": stored, "u": { "type": "text" }, "m": m });
            let mapping = json!({ "mappings": { "_source": source, "properties": { "n": n } } });
            api.create(&name, mapping).await;
            // Objects are found by their places after a merge as well.
            api.fill(&name, &[vec![json!({}), doc.clone()], vec![json!({ "n": { "t": "other" } })]]).await;
            api.ok("POST", &format!("/{name}/_forcemerge?max_num_segments=1"), Value::Null).await;
            let mut body = shown.clone();
            let fox = json!({ "match": { "n.t": "fox" } });
            body["query"] = json!({ "nested": { "path": "n", "query": fox, "inner_hits": shown } });
            let answer = api.search(&format!("/{name}/_search"), body).await;
            let [hit] = &hits(&answer)[..] else { panic!("{answer}") };
            let [object] = &hits(&hit["inner_hits"]["n"])[..] else { panic!("{answer}") };
            let mut fields = json!({ "n.t": ["quick fox", "red fox"] });
            let mut marks = marks.clone();
            if included {
                fields["n.m.w"] = json!(["b", "a", "b", "fox"]);
                marks["n.m.w"] = json!(["<em>fox</em>"]);
            }
            assert_eq!((&object["fields"], &object["highlight"]), (&fields, &marks), "{answer}");
            // The document only has the values of objects that are part of it.
            let all =
                json!({ "n.t": ["quick fox", "red fox", "no animal"], "n.m.w": ["b", "a", "b", "fox", "c"] });
            let all = if included { (all, marks) } else { (Value::Null, Value::Null) };
            assert_eq!((&hit["fields"], &hit["highlight"]), (&all.0, &all.1), "{answer}");
        }
    }
}

#[tokio::test]
async fn an_index_that_cannot_be_highlighted_fails_alone() {
    let api = with_marks(60).await;
    let of = |options: Value| json!({ "query": { "match": { "body": "dog" } }, "highlight": { "fields": { "body": options } } });
    for (options, expected) in [
        (json!({ "type": "fvh" }), "should be indexed with term vector"),
        (json!({ "type": "nope" }), "unknown highlighter type [nope] for the field [body]"),
        (json!({ "boundary_scanner": "chars" }), "Invalid boundary scanner type: chars"),
        (json!({ "number_of_fragments": 10_001 }), "The number of fragments requested"),
    ] {
        let (status, answer) = api.refused("/b/_search", of(options)).await;
        let error = &answer["error"];
        assert_eq!((status, &error["type"]), (400, &json!("search_phase_execution_exception")));
        let cause = &error["root_cause"][0];
        assert_eq!(cause["type"], "illegal_argument_exception");
        assert!(cause["reason"].as_str().unwrap().contains(expected), "{answer}");
    }

    let answer = api.search("/a,b/_search", of(json!({ "type": "fvh" }))).await;
    assert_eq!((ids(&answer), &answer["_shards"]["failed"]), (vec!["0".to_string()], &json!(1)), "{answer}");
    assert_eq!(answer["_shards"]["failures"][0]["index"], "b");

    // A text beyond the limit of its index is refused, unless its offsets
    // are known or only its beginning is asked for.
    let plain = json!({ "type": "plain" });
    let (status, answer) = api.refused("/a/_search", of(plain.clone())).await;
    let reason = answer["error"]["root_cause"][0]["reason"].as_str().unwrap().to_string();
    assert!(status == 400 && reason.contains("[index.highlight.max_analyzed_offset] limit [60]"), "{answer}");
    let mut begun = plain;
    begun["max_analyzed_offset"] = 50.into();
    for options in [json!({}), begun] {
        let answer = api.search("/a/_search", of(options)).await;
        let first = hits(&answer)[0]["highlight"]["body"][0].as_str().unwrap().to_string();
        assert!(first.contains("lazy <em>dog</em>"), "{answer}");
    }
}
