//! The REST API, driven through the router without a network socket.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use ruskdb_server::{Node, NodeConfig, api};
use ruskdb_testkit::LogGenerator;
use serde_json::{Value, json};
use std::time::Duration;
use tower::ServiceExt;

struct Api {
    router: Router,
    node: Node,
    _scratch: tempfile::TempDir,
}

impl Api {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::in_memory(scratch.path());
        config.ingest.commit_interval = Duration::from_millis(20);
        config.ingest.writer_threads = 1;
        config.ingest.writer_memory_bytes = 32 << 20;
        config.ingest.compaction = None;
        config.search.manifest_staleness = Duration::ZERO;
        let node = Node::open(config).unwrap();
        Self { router: api::router(node.clone()), node, _scratch: scratch }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: impl Into<String>,
    ) -> (StatusCode, Value, axum::http::HeaderMap) {
        let request = Request::builder().method(method).uri(path).body(Body::from(body.into())).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() };
        (status, json, headers)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let (status, json, _) = self.call(Method::GET, path, "").await;
        (status, json)
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let (status, json, _) = self.call(Method::POST, path, body.to_string()).await;
        (status, json)
    }

    async fn put(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let (status, json, _) = self.call(Method::PUT, path, body.to_string()).await;
        (status, json)
    }

    async fn create_logs(&self) {
        let (status, _) = self.put("/logs", logs_mapping()).await;
        assert_eq!(status, StatusCode::OK);
    }

    async fn bulk(&self, path: &str, lines: &[String]) -> (StatusCode, Value) {
        let mut body = lines.join("\n");
        body.push('\n');
        let (status, json, _) = self.call(Method::POST, path, body).await;
        (status, json)
    }
}

fn logs_mapping() -> Value {
    json!({
        "mappings": { "properties": {
            "message": { "type": "text" }, "level": { "type": "keyword" }, "service": { "type": "keyword" },
            "status": { "type": "long" }, "latency_ms": { "type": "double" }, "ok": { "type": "boolean" },
            "ts": { "type": "date" },
        } },
        "settings": { "timestamp_field": "ts" },
    })
}

fn bulk_lines(docs: &[String]) -> Vec<String> {
    docs.iter().flat_map(|doc| [r#"{"index":{}}"#.to_string(), doc.clone()]).collect()
}

fn error_type(body: &Value) -> &str {
    body["error"]["type"].as_str().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn root_and_health_look_like_elasticsearch() {
    let api = Api::new();
    let (status, body, headers) = api.call(Method::GET, "/", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "ruskdb");
    assert!(body["version"]["number"].is_string());
    assert!(headers.contains_key("x-request-id"));
    let (status, body) = api.get("/_cluster/health").await;
    assert_eq!((status, body["status"].as_str()), (StatusCode::OK, Some("green")));
}

#[tokio::test(flavor = "multi_thread")]
async fn request_ids_are_unique_per_request() {
    let api = Api::new();
    let (_, _, a) = api.call(Method::GET, "/", "").await;
    let (_, _, b) = api.call(Method::GET, "/missing/_search", "").await;
    assert_ne!(a["x-request-id"], b["x-request-id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn index_lifecycle() {
    let api = Api::new();
    let (status, body) = api.put("/logs", logs_mapping()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((body["acknowledged"].as_bool(), body["index"].as_str()), (Some(true), Some("logs")));

    let (status, body) = api.put("/logs", logs_mapping()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_type(&body), "resource_already_exists_exception");
    assert_eq!(body["status"], 400);

    let (status, body) = api.get("/logs").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["logs"]["mappings"]["properties"]["status"]["type"], "long");
    let settings = &body["logs"]["settings"]["index"];
    assert_eq!((&settings["timestamp_field"], &settings["number_of_shards"]), (&json!("ts"), &json!("1")));

    let (status, body) = api.get("/_cat/indices?format=json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[0]["index"], "logs");
    assert_eq!(body[0]["docs.count"], "0");

    let (status, body, _) = api.call(Method::DELETE, "/logs", "").await;
    assert_eq!((status, body["acknowledged"].as_bool()), (StatusCode::OK, Some(true)));
    assert_eq!(api.get("/logs").await.0, StatusCode::NOT_FOUND);
    assert_eq!(api.call(Method::DELETE, "/logs", "").await.0, StatusCode::NOT_FOUND);
    assert_eq!(api.get("/_cat/indices?format=json").await.1, json!([]));
    // The name is free again.
    assert_eq!(api.put("/logs", json!({})).await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn create_index_validation() {
    let api = Api::new();
    let field = |mapping: Value| json!({ "mappings": { "properties": { "v": mapping } } });
    for (path, body, kind) in [
        ("/Bad_Name", json!({}), "invalid_index_name_exception"),
        ("/_bad", json!({}), "invalid_index_name_exception"),
        ("/logs", field(json!({ "type": "dense_vector", "dims": 0 })), "mapper_parsing_exception"),
        ("/logs", field(json!({ "type": "nope" })), "mapper_parsing_exception"),
        ("/logs", field(json!({ "type": "long", "analyzer": "standard" })), "mapper_parsing_exception"),
        ("/logs", field(json!({ "dynamic": false })), "mapper_parsing_exception"),
        ("/logs", json!({ "settings": { "timestamp_field": "missing" } }), "illegal_argument_exception"),
        ("/logs", json!({ "settings": { "timestamp_field": 5 } }), "illegal_argument_exception"),
        ("/logs", json!({ "settings": { "colour": 5 } }), "illegal_argument_exception"),
        ("/logs", json!({ "mapings": {} }), "parse_exception"),
    ] {
        let (status, response) = api.put(path, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body}");
        assert_eq!(error_type(&response), kind, "{path} {body}: {response}");
    }
    let (status, _, _) = api.call(Method::PUT, "/logs", "{ not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        api.get("/_cat/indices?format=json").await.1,
        json!([]),
        "failed creates leave nothing behind"
    );
    // An empty body creates an index with no mapped fields.
    let (status, _, _) = api.call(Method::PUT, "/empty", "").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_ingest_then_search() {
    let api = Api::new();
    api.create_logs().await;
    let docs = LogGenerator::with_vocabulary(5, 100).docs(200);
    let (status, body) = api.bulk("/logs/_bulk", &bulk_lines(&docs)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["errors"], false);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 200);
    assert!(items.iter().all(|i| i["index"]["status"] == 201 && i["index"]["result"] == "created"));

    // Acknowledged means searchable: no refresh call in between.
    let (status, body) = api.post("/logs/_search", json!({ "size": 3, "sort": [{ "ts": "desc" }] })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["hits"]["total"], json!({ "value": 200, "relation": "eq" }));
    assert_eq!(body["hits"]["hits"].as_array().unwrap().len(), 3);
    assert_eq!(body["hits"]["hits"][0]["_index"], "logs");
    assert_eq!(body["timed_out"], false);
    assert!(body["_ruskdb"]["storage"]["gets"].is_u64());

    let (_, body) = api.get("/logs/_count").await;
    assert_eq!(body["count"], 200);
    let (_, body) = api.post("/logs/_count", json!({ "query": { "term": { "level": "info" } } })).await;
    let infos = docs.iter().filter(|d| d.contains(r#""level":"info""#)).count();
    assert_eq!(body["count"], infos);

    let (_, stats) = api.get("/logs/_stats").await;
    let stats = &stats["_all"]["primaries"];
    assert_eq!((&stats["docs"]["count"], &stats["segments"]["count"]), (&json!(200), &json!(1)));
    assert!(stats["store"]["size_in_bytes"].as_u64().unwrap() > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn several_indexes_and_several_searches_in_one_request() {
    let api = Api::new();
    api.create_logs().await;
    let (status, _) = api.put("/metrics", logs_mapping()).await;
    assert_eq!(status, StatusCode::OK);
    let docs = LogGenerator::with_vocabulary(5, 100).docs(60);
    api.bulk("/logs/_bulk", &bulk_lines(&docs[..40])).await;
    api.bulk("/metrics/_bulk", &bulk_lines(&docs[40..])).await;

    // One search over both, by list, by pattern, and with no index at all.
    for path in ["/logs,metrics/_search", "/*/_search", "/_search", "/_all/_search"] {
        let (status, body) = api.post(path, json!({ "size": 60 })).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body["hits"]["total"]["value"], 60, "{path}");
        let hits = body["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits.iter().filter(|h| h["_index"] == "logs").count(), 40, "{path}");
        assert_eq!(hits.iter().filter(|h| h["_index"] == "metrics").count(), 20, "{path}");
    }
    let (_, body) = api.post("/_count", json!({})).await;
    assert_eq!(body["count"], 60);
    let (status, _) = api.post("/logs,nope/_search", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Several searches at once. Each answers for itself: the header picks
    // the index, and a failure is reported in its place.
    let lines = [
        json!({ "index": "logs" }),
        json!({ "size": 1 }),
        json!({}),
        json!({ "size": 0, "query": { "term": { "level": "info" } } }),
        json!({ "index": ["logs", "metrics"] }),
        json!({ "size": 0 }),
        json!({ "index": "nope" }),
        json!({}),
        json!({ "index": "logs" }),
        json!({ "query": { "bogus": {} } }),
    ];
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    let (status, body, _) = api.call(Method::POST, "/metrics/_msearch", body).await;
    assert_eq!(status, StatusCode::OK);
    let responses = body["responses"].as_array().unwrap();
    assert_eq!(responses.len(), 5);
    assert_eq!((&responses[0]["status"], &responses[0]["hits"]["total"]["value"]), (&json!(200), &json!(40)));
    assert_eq!(responses[0]["hits"]["hits"][0]["_index"], "logs");
    // No index in the header: the one in the path.
    let infos = docs[40..].iter().filter(|d| d.contains(r#""level":"info""#)).count();
    assert_eq!(responses[1]["hits"]["total"]["value"], infos);
    assert_eq!(responses[2]["hits"]["total"]["value"], 60);
    assert_eq!(
        (&responses[3]["status"], error_type(&responses[3])),
        (&json!(404), "index_not_found_exception")
    );
    assert_eq!((&responses[4]["status"], error_type(&responses[4])), (&json!(400), "parsing_exception"));
    assert!(body["took"].is_u64());

    // Without an index in the path, headers must name one, or all are searched.
    let (_, body, _) = api.call(Method::POST, "/_msearch", "{}\n{\"size\":0}\n").await;
    assert_eq!(body["responses"][0]["hits"]["total"]["value"], 60);
    let (status, body, _) = api.call(Method::POST, "/_msearch", "{}\n").await;
    assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "illegal_argument_exception"));
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_searches_are_answered_from_the_result_cache_until_the_index_changes() {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::in_memory(scratch.path());
    config.ingest.commit_interval = Duration::from_millis(20);
    config.ingest.compaction = None;
    config.search.manifest_staleness = Duration::ZERO;
    config.result_cache_bytes = 1 << 20;
    let node = Node::open(config).unwrap();
    let api = Api { router: api::router(node.clone()), node, _scratch: scratch };
    api.create_logs().await;
    let docs = LogGenerator::with_vocabulary(5, 100).docs(30);
    api.bulk("/logs/_bulk", &bulk_lines(&docs[..20])).await;

    let search = |body: &'static str| {
        let api = &api;
        async move {
            let (status, json, headers) = api.call(Method::POST, "/logs/_search", body).await;
            assert_eq!(status, StatusCode::OK);
            (json, headers["x-ruskdb-cache"].to_str().unwrap().to_string())
        }
    };
    let body = r#"{"size":2,"query":{"range":{"status":{"gte":0}}}}"#;
    let (first, cache) = search(body).await;
    assert_eq!((first["hits"]["total"]["value"].as_u64(), cache.as_str()), (Some(20), "miss"));
    let (second, cache) = search(body).await;
    assert_eq!(cache, "hit");
    assert_eq!(second, first);
    // Another request is another entry.
    assert_eq!(search(r#"{"size":3,"query":{"range":{"status":{"gte":0}}}}"#).await.1, "miss");

    // A write publishes a new version of the index: the old answer is
    // never served again.
    api.bulk("/logs/_bulk", &bulk_lines(&docs[20..])).await;
    let (after, cache) = search(body).await;
    assert_eq!((after["hits"]["total"]["value"].as_u64(), cache.as_str()), (Some(30), "miss"));
    assert_eq!(search(body).await.1, "hit");

    // Nor is what depends on the time, said in the request or by an alias.
    let since = json!({ "range": { "timestamp": { "lt": "now" } } });
    let logs = "/logs/_search";
    let dated = json!({ "query": since }).to_string();
    let named = json!({ "query": { "match": { "message": "snow" } } }).to_string();
    for (path, body, second) in
        [(logs, &dated, "miss"), (logs, &named, "hit"), ("/until/_search", &named, "miss")]
    {
        let alias = json!({ "filter": if path == logs { json!({}) } else { since.clone() } });
        api.put("/logs/_alias/until", alias).await;
        let (_, _, headers) = api.call(Method::POST, path, body).await;
        assert_eq!(headers["x-ruskdb-cache"], "miss", "{path} {body}");
        let (_, _, headers) = api.call(Method::POST, path, body).await;
        assert_eq!(headers["x-ruskdb-cache"], second, "{path} {body}");
    }

    // Nor is what a script finds by the clock or by chance, also if the
    // mapping has the script.
    let clock = json!({ "script": "doc['status'].value < System.currentTimeMillis()" });
    let field = |source: &str| json!({ "x": { "type": "long", "script": source } });
    let ranged = json!({ "range": { "x": { "gte": 0 } } });
    for (body, second) in [
        (json!({ "query": { "script": clock } }), "miss"),
        (json!({ "query": { "script": { "script": "doc['status'].value > 1" } } }), "hit"),
        (json!({ "aggs": { "a": { "filter": { "script": clock } } } }), "miss"),
        (json!({ "query": ranged, "runtime_mappings": field("emit(new Date().getTime())") }), "miss"),
        (json!({ "query": ranged, "runtime_mappings": field("emit((long) (Math.random() * 9))") }), "miss"),
        (json!({ "query": ranged, "runtime_mappings": field("emit(1)") }), "hit"),
    ] {
        for expected in ["miss", second] {
            let (status, answer, headers) = api.call(Method::POST, logs, &body.to_string()).await;
            assert_eq!(
                (status, &headers["x-ruskdb-cache"].to_str().unwrap()),
                (StatusCode::OK, &expected),
                "{answer}"
            );
        }
    }
    api.put("/timed", json!({ "mappings": { "runtime": field("emit(System.nanoTime())") } })).await;
    api.put("/timed/_doc/1", json!({})).await;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..5 {
        let shown = json!({ "query": { "match_all": {} }, "fields": ["x"] }).to_string();
        let (_, answer, headers) = api.call(Method::POST, "/timed/_search", &shown).await;
        assert_eq!(headers["x-ruskdb-cache"], "miss");
        seen.insert(answer["hits"]["hits"][0]["fields"]["x"].to_string());
        // What is kept of a split does not go by them either.
        let odd = json!({ "script": { "script": "doc['x'].value % 2 == 1" } });
        let body = json!({ "size": 0, "aggs": { "a": { "filter": odd } } }).to_string();
        let (status, answer, _) = api.call(Method::POST, "/timed/_search", &body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    assert!(seen.len() > 1, "{seen:?}");

    // Nor are boosts for an index that a name may no longer stand for.
    for (index, of) in [("one", "favourite"), ("two", "other")] {
        api.put(&format!("/{index}"), json!({ "aliases": { of: {} } })).await;
        api.put(&format!("/{index}/_doc/{index}"), json!({})).await;
    }
    let best = async |boosted: &str| {
        let body = json!({ "indices_boost": [{ boosted: 5 }] }).to_string();
        let (_, answer, headers) = api.call(Method::POST, "/one,two/_search", &body).await;
        let cache = headers["x-ruskdb-cache"].to_str().unwrap().to_string();
        (answer["hits"]["hits"][0]["_id"].as_str().unwrap().to_string(), cache)
    };
    let expected = |id: &str, cache: &str| (id.to_string(), cache.to_string());
    assert_eq!(best("one").await, expected("one", "miss"));
    assert_eq!(best("one").await, expected("one", "hit"));
    assert_eq!(best("favourite").await, expected("one", "miss"));
    let moved = json!({ "actions": [
        { "remove": { "index": "one", "alias": "favourite" } }, { "add": { "index": "two", "alias": "favourite" } }
    ] });
    assert_eq!(api.post("/_aliases", moved).await.0, 200);
    assert_eq!(best("favourite").await, expected("two", "miss"));

    // What is taken from a document of another index is part of the request.
    let vectors = json!({ "mappings": { "properties": { "v": { "type": "dense_vector", "dims": 2 } } } });
    api.put("/vectors", vectors.clone()).await;
    api.put("/asked", vectors).await;
    for (id, v) in [("1", [0, 1]), ("2", [1, 0])] {
        api.put(&format!("/vectors/_doc/{id}"), json!({ "v": v })).await;
    }
    let lookup = json!({ "lookup": { "index": "asked", "id": "it", "path": "v" } });
    let knn = json!({ "field": "v", "k": 1, "query_vector_builder": lookup });
    let terms = json!({ "terms": { "_id": { "index": "asked", "id": "it", "path": "id" } } });
    let again = json!({ "window_size": 1, "query": { "rescore_query": { "match_all": {} } } });
    let rescorer = json!({ "retriever": { "knn": knn }, "rescore": again });
    for body in [
        json!({ "knn": knn }),
        json!({ "query": { "bool": { "must": [{ "knn": knn }] } } }),
        json!({ "retriever": { "knn": knn } }),
        json!({ "retriever": { "rescorer": rescorer } }),
        json!({ "query": terms }),
        json!({ "post_filter": terms, "aggs": { "a": { "filter": terms } } }),
    ] {
        for (v, expected) in [([0, 1], "1"), ([1, 0], "2")] {
            api.put("/asked/_doc/it", json!({ "v": v, "id": expected })).await;
            for cache in ["miss", "hit"] {
                let (_, found, headers) = api.call(Method::POST, "/vectors/_search", &body.to_string()).await;
                assert_eq!(found["hits"]["hits"][0]["_id"], expected, "{body}");
                assert_eq!(headers["x-ruskdb-cache"], cache, "{body}");
            }
        }
    }
    let nowhere = json!({ "query": { "terms": { "_id": { "index": "none", "id": "it", "path": "id" } } } });
    let (status, ..) = api.call(Method::POST, "/vectors/_search", &nowhere.to_string()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Whatever the URL says makes it another request.
    for options in [
        "size=1",
        "from=1",
        "q=status:200",
        "q=status:200%0Asize=1",
        "q=status:200&size=1",
        "sort=status",
        "_source=false",
        "_source_includes=level",
        "rest_total_hits_as_int=true",
        "track_total_hits=false",
        "version=true",
        "seq_no_primary_term=true",
        "filter_path=hits.total",
        "expand_wildcards=all",
    ] {
        let path = format!("{logs}?{options}");
        for expected in ["miss", "hit"] {
            let (status, answer, headers) = api.call(Method::POST, &path, body).await;
            let seen = (status, headers["x-ruskdb-cache"].to_str().unwrap());
            assert_eq!(seen, (StatusCode::OK, expected), "{options} {answer}");
        }
    }
    for options in ["q=know+now", "request_cache=false"] {
        for _ in 0..2 {
            let (_, _, headers) = api.call(Method::POST, &format!("{logs}?{options}"), body).await;
            assert_eq!(headers["x-ruskdb-cache"], "miss", "{options}");
        }
    }

    // Bad requests are not cached as answers.
    let (status, _, _) = api.call(Method::POST, "/logs/_search", r#"{"query":{"bogus":{}}}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = api.call(Method::POST, "/logs/_search", r#"{"query":{"bogus":{}}}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn gzip_request_bodies_are_accepted() {
    use std::io::Write;
    let api = Api::new();
    api.create_logs().await;
    let docs = LogGenerator::with_vocabulary(5, 100).docs(50);
    let mut body = bulk_lines(&docs).join("\n");
    body.push('\n');
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(body.as_bytes()).unwrap();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/logs/_bulk")
        .header("content-encoding", "gzip")
        .body(Body::from(encoder.finish().unwrap()))
        .unwrap();
    let response = api.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let (_, body) = api.get("/logs/_count").await;
    assert_eq!(body["count"], 50);
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_reports_each_item_in_order() {
    let api = Api::new();
    api.create_logs().await;
    api.put("/other", json!({ "mappings": { "properties": { "n": { "type": "long" } } } })).await;
    let lines: Vec<String> = [
        r#"{"index":{"_id":"a"}}"#,
        r#"{"message":"first","status":200}"#,
        r#"{"create":{"_index":"other","_id":7}}"#,
        r#"{"n":1}"#,
        r#"{"index":{"_id":"bad"}}"#,
        r#"{"status":"not-a-number"}"#,
        r#"{"delete":{"_index":"missing","_id":"1"}}"#,
        "",
        r#"{"index":{}}"#,
        r#"{"message":"last"}"#,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let (status, body) = api.bulk("/logs/_bulk", &lines).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["errors"], true);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(
        items[0]["index"],
        json!({
            "_index": "logs", "_id": "a", "_version": 1, "result": "created", "_seq_no": 0, "_primary_term": 1,
            "_shards": { "total": 2, "successful": 1, "failed": 0 }, "status": 201
        })
    );
    assert_eq!(items[1]["create"]["_index"], "other");
    assert_eq!(items[1]["create"]["_id"], "7");
    assert_eq!(items[2]["index"]["status"], 400);
    assert_eq!(items[2]["index"]["error"]["type"], "document_parsing_exception");
    assert_eq!(items[2]["index"]["error"]["caused_by"]["type"], "illegal_argument_exception");
    assert!(items[2]["index"]["error"]["reason"].as_str().unwrap().contains("status"));
    assert_eq!(items[3]["delete"]["status"], 404);
    assert_eq!(items[3]["delete"]["error"]["type"], "index_not_found_exception");
    assert_eq!(items[4]["index"]["status"], 201);
    assert!(!items[4]["index"]["_id"].as_str().unwrap().is_empty());

    assert_eq!(api.get("/logs/_count").await.1["count"], 2);
    assert_eq!(api.get("/other/_count").await.1["count"], 1);
    let (_, body) = api.post("/logs/_search", json!({ "query": { "ids": { "values": ["a"] } } })).await;
    assert_eq!(body["hits"]["hits"][0]["_source"], json!({ "message": "first", "status": 200 }));
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_bulk_bodies_are_rejected_whole() {
    let api = Api::new();
    api.create_logs().await;
    for (body, needle) in [
        ("{\"index\":{}}\n", "no requests added"),
        ("{\"index\":{}}\n{}\n{\"index\":{}}", "must be terminated by a newline"),
        ("not json\n{}\n", "malformed action"),
        ("{}\n", "Malformed action/metadata line [1], expected FIELD_NAME but found [END_OBJECT]"),
        // Nothing but the action belongs to a deletion.
        ("{\"delete\":{\"_id\":\"1\"}}\n{}\n", "line [2], expected FIELD_NAME"),
        ("{\"update\":{\"_id\":\"1\"}}", "must be terminated by a newline"),
        (
            "{\"remove\":{\"_id\":\"1\"}}\n{}\n",
            "expected field [create], [delete], [index] or [update] but found [remove]",
        ),
        ("[]\n{}\n", "expected START_OBJECT but found [START_ARRAY]"),
        ("{\"index\":null}\n{}\n", "expected START_OBJECT or END_OBJECT but found [VALUE_NULL]"),
        ("\n\n", "Validation Failed: 1: no requests added;"),
        ("", "request body is required"),
        ("{\"index\":{\"_id\":{}}}\n{}\n", "a simple value for field [_id] but found [START_OBJECT]"),
    ] {
        let (status, response, _) = api.call(Method::POST, "/logs/_bulk", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(response["error"]["reason"].as_str().unwrap().contains(needle), "{response}");
    }
    // An empty document is one that is refused, and does not make the next
    // action the document.
    let body = "\n{\"index\":{\"_id\":\"1\"}}\n\n{\"index\":{\"_id\":\"2\"}}\n\n\n";
    let (status, response, _) = api.call(Method::POST, "/logs/_bulk", body).await;
    assert_eq!((status, &response["errors"]), (StatusCode::OK, &json!(true)), "{response}");
    let statuses: Vec<_> = (0..2).map(|i| response["items"][i]["index"]["status"].clone()).collect();
    assert_eq!(statuses, [400, 400], "{response}");
    // Without an index in the path, every action must name one.
    let (status, response, _) = api.call(Method::POST, "/_bulk", "{\"index\":{}}\n{}\n").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(response["error"]["reason"].as_str().unwrap().contains("1: index is missing;"));
    assert_eq!(api.get("/logs/_count").await.1["count"], 0);

    // A last action without a document is passed over.
    let body = "{\"index\":{\"_index\":\"logs\"}}\n{\"message\":\"hi\"}\n{\"index\":{}}\n";
    let (status, response, _) = api.call(Method::POST, "/logs/_bulk", body).await;
    assert_eq!((status, response["errors"].as_bool()), (StatusCode::OK, Some(false)));
    assert_eq!(response["items"].as_array().unwrap().len(), 1, "{response}");
}

#[tokio::test(flavor = "multi_thread")]
async fn single_document_endpoints() {
    let api = Api::new();
    api.create_logs().await;
    let (status, body) = api.post("/logs/_doc", json!({ "message": "auto id", "status": 1 })).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["result"], "created");
    let auto_id = body["_id"].as_str().unwrap().to_owned();
    assert!(!auto_id.is_empty());

    let (status, body) = api.put("/logs/_doc/my-id", json!({ "message": "explicit id", "status": 2 })).await;
    assert_eq!((status, body["_id"].as_str()), (StatusCode::CREATED, Some("my-id")));
    let (status, _) = api.post("/logs/_doc/other-id", json!({ "message": "posted", "status": 3 })).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = api.post("/logs/_doc", json!({ "status": "nope" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]["reason"].as_str().unwrap().contains("status"));
    let (status, _, _) = api.call(Method::POST, "/logs/_doc", "{ broken").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, body) = api
        .post("/logs/_search", json!({ "query": { "ids": { "values": [auto_id, "my-id", "other-id"] } } }))
        .await;
    assert_eq!(body["hits"]["total"]["value"], 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn search_request_forms_and_errors() {
    let api = Api::new();
    api.create_logs().await;
    api.bulk("/logs/_bulk", &bulk_lines(&LogGenerator::with_vocabulary(6, 50).docs(40))).await;

    // GET with no body, GET with a body, POST with an empty body.
    assert_eq!(api.get("/logs/_search").await.1["hits"]["hits"].as_array().unwrap().len(), 10);
    let (status, body, _) = api.call(Method::GET, "/logs/_search", json!({ "size": 2 }).to_string()).await;
    assert_eq!((status, body["hits"]["hits"].as_array().unwrap().len()), (StatusCode::OK, 2));
    assert_eq!(api.call(Method::POST, "/logs/_search", "").await.0, StatusCode::OK);

    let (_, body) = api
        .post("/logs/_search", json!({ "size": 0, "aggs": { "levels": { "terms": { "field": "level" } } } }))
        .await;
    let buckets = body["aggregations"]["levels"]["buckets"].as_array().unwrap();
    assert_eq!(buckets.iter().map(|b| b["doc_count"].as_u64().unwrap()).sum::<u64>(), 40);

    // What is wrong with the request itself, and what does not go with the
    // index: that is for each index to say.
    let (invalid, failed) = ("illegal_argument_exception", "search_phase_execution_exception");
    for (body, kind, cause, needle) in [
        (json!({ "size": 20000 }), failed, invalid, "from + size"),
        (
            json!({ "sort": [{ "message": "asc" }] }),
            failed,
            invalid,
            "Fielddata is disabled on [message] in [logs]",
        ),
        (json!({ "sort": ["nope"] }), failed, "query_shard_exception", "No mapping found for [nope]"),
        (json!({ "sugest": {} }), "parsing_exception", "parsing_exception", "[sugest]"),
    ] {
        let (status, response) = api.post("/logs/_search", body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {response}");
        assert_eq!(error_type(&response), kind, "{body} -> {response}");
        let root = &response["error"]["root_cause"][0];
        assert_eq!(root["type"], cause, "{response}");
        assert!(root["reason"].as_str().unwrap().contains(needle), "{response}");
    }
    let aggs = json!({ "a": { "terms": { "field": "level", "size": 0 } } });
    let (status, body) = api.post("/logs/_search", json!({ "aggs": aggs })).await;
    assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "x_content_parse_exception"));
    let cause = body["error"]["caused_by"]["reason"].as_str().unwrap();
    assert!(cause.contains("[size] must be greater than 0"), "{body}");
    let aggs = json!({ "a": { "terms": { "field": "level" }, "bogus": 1 } });
    let (status, body) = api.post("/logs/_search", json!({ "aggs": aggs })).await;
    assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "parsing_exception"));
    assert_eq!(
        body["error"]["reason"],
        "Expected [START_OBJECT] under [bogus], but got a [VALUE_NUMBER] in [a]"
    );
    let (status, body) = api.post("/logs/_search", json!({ "query": { "nope": {} } })).await;
    assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "parsing_exception"));
    assert_eq!(body["error"]["reason"], "unknown query [nope]");
    // What a shard finds wrong is told as in Elasticsearch, with the index.
    let (status, body) = api.post("/logs/_search", json!({ "query": { "term": { "status": "x" } } })).await;
    assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "search_phase_execution_exception"));
    let cause = &body["error"]["root_cause"][0];
    assert_eq!((&cause["type"], &cause["index"]), (&json!("query_shard_exception"), &json!("logs")));
    let (status, _, _) = api.call(Method::POST, "/logs/_search", "{ broken").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = api.get("/missing/_search").await;
    assert_eq!((status, error_type(&body)), (StatusCode::NOT_FOUND, "index_not_found_exception"));
    assert_eq!(api.get("/missing/_count").await.0, StatusCode::NOT_FOUND);
    assert_eq!(api.get("/missing/_stats").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn force_merge_and_cache_controls() {
    let api = Api::new();
    api.create_logs().await;
    let mut generator = LogGenerator::with_vocabulary(7, 80);
    for _ in 0..3 {
        api.bulk("/logs/_bulk", &bulk_lines(&generator.docs(20))).await;
    }
    assert_eq!(api.get("/logs/_stats").await.1["_all"]["total"]["segments"]["count"], 3);

    // Compaction is disabled on this node, so force-merge is a no-op...
    let (status, body) = api.post("/logs/_forcemerge", json!({})).await;
    assert_eq!((status, body["merges"].as_u64()), (StatusCode::OK, Some(0)));
    assert_eq!(api.post("/missing/_forcemerge", json!({})).await.0, StatusCode::NOT_FOUND);

    // ...and clearing caches makes the next search fetch from storage again.
    api.get("/logs/_search").await;
    let (_, warm) = api.get("/logs/_search").await;
    assert_eq!(warm["_ruskdb"]["splits"]["splits_opened"], 0);
    let (status, body) = api.post("/_ruskdb/cache/clear", json!({})).await;
    assert_eq!((status, body["acknowledged"].as_bool()), (StatusCode::OK, Some(true)));
    let (_, cold) = api.get("/logs/_search").await;
    assert_eq!(cold["_ruskdb"]["splits"]["splits_opened"], 3);

    let (status, body) = api.get("/_ruskdb/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["storage"]["puts"].as_u64().unwrap() >= 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn local_split_copies_and_cache_controls() {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::in_memory(scratch.path());
    config.ingest.commit_interval = Duration::from_millis(20);
    config.ingest.compaction = None;
    config.search.manifest_staleness = Duration::ZERO;
    config.split_cache_bytes = 1 << 30;
    let node = Node::open(config).unwrap();
    let api = Api { router: api::router(node.clone()), node, _scratch: scratch };
    api.create_logs().await;
    let mut generator = LogGenerator::with_vocabulary(7, 80);
    for _ in 0..3 {
        api.bulk("/logs/_bulk", &bulk_lines(&generator.docs(20))).await;
    }
    let held = |body: &Value| body["split_cache"]["splits"].as_u64();
    assert_eq!(held(&api.get("/_ruskdb/stats").await.1), Some(3));

    // Local copies answer without opening anything from the bucket.
    let (_, local) = api.get("/logs/_search").await;
    assert_eq!(local["_ruskdb"]["splits"]["splits_opened"], 0);
    assert_eq!(local["_ruskdb"]["storage"]["get_bytes"], 0);
    assert_eq!(local["hits"]["total"], json!({ "value": 60, "relation": "eq" }));

    // Set aside, the same search is cold; warming brings them back.
    api.post("/_ruskdb/cache/clear", json!({ "keep_local_files": true })).await;
    let (_, cold) = api.get("/logs/_search").await;
    assert_eq!(cold["_ruskdb"]["splits"]["splits_opened"], 3);
    let (status, warmed) = api.post("/_ruskdb/cache/warm", json!({})).await;
    assert_eq!((status, warmed["splits_loaded"].as_u64()), (StatusCode::OK, Some(0)));
    let (_, again) = api.get("/logs/_search").await;
    assert_eq!(again["_ruskdb"]["splits"]["splits_opened"], 0);
    assert_eq!(again["hits"]["hits"], local["hits"]["hits"]);

    // A full clear deletes the copies; warming downloads them again.
    api.post("/_ruskdb/cache/clear", json!({})).await;
    assert_eq!(held(&api.get("/_ruskdb/stats").await.1), Some(0));
    let (_, warmed) = api.post("/_ruskdb/cache/warm", json!({})).await;
    assert_eq!(warmed["splits_loaded"], 3);
    assert_eq!(held(&api.get("/_ruskdb/stats").await.1), Some(3));

    // Deleting the index deletes its copies.
    api.call(Method::DELETE, "/logs", "").await;
    assert_eq!(held(&api.get("/_ruskdb/stats").await.1), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn force_merge_compacts_when_enabled() {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::in_memory(scratch.path());
    config.ingest.commit_interval = Duration::from_millis(20);
    config.ingest.writer_threads = 1;
    config.ingest.writer_memory_bytes = 32 << 20;
    config.ingest.retired_grace = Duration::ZERO;
    config.ingest.compaction =
        Some(ruskdb_ingest::MergePolicy { merge_factor: 2, max_merge_factor: 8, ..Default::default() });
    config.search.manifest_staleness = Duration::ZERO;
    let node = Node::open(config).unwrap();
    let api = Api { router: api::router(node.clone()), node, _scratch: scratch };
    api.create_logs().await;
    let mut generator = LogGenerator::with_vocabulary(8, 80);
    for _ in 0..4 {
        api.bulk("/logs/_bulk", &bulk_lines(&generator.docs(25))).await;
    }
    let (status, body) = api.post("/logs/_forcemerge", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    // Background compaction may have merged some already; either way one split remains.
    let mut splits = body["splits"].as_u64().unwrap();
    for _ in 0..100 {
        if splits == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        splits = api.post("/logs/_forcemerge", json!({})).await.1["splits"].as_u64().unwrap();
    }
    assert_eq!(splits, 1);
    assert_eq!(api.get("/logs/_count").await.1["count"], 100);
    let merges = api.get("/logs/_stats/merge").await.1["indices"]["logs"]["total"]["merges"].clone();
    assert!(merges["total"].as_u64() >= Some(1) && merges["total_docs"].as_u64() >= Some(100), "{merges}");
    assert_eq!(merges["current"], 0);
    let table = api.get("/_cat/indices/logs?h=mt,mc&format=json").await.1;
    assert_eq!(table[0], json!({ "mt": merges["total"].to_string(), "mc": "0" }));
    let (_, body) =
        api.post("/logs/_search", json!({ "size": 0, "query": { "term": { "ok": true } } })).await;
    assert_eq!(body["_shards"]["total"], 1);
    api.node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn data_survives_a_restart_on_local_storage() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let mut config = NodeConfig::new(dir.path().join("bucket").to_str().unwrap());
        config.ingest.data_dir = dir.path().join("scratch");
        config.ingest.commit_interval = Duration::from_millis(20);
        config.ingest.writer_threads = 1;
        config.ingest.writer_memory_bytes = 32 << 20;
        config.ingest.compaction = None;
        Node::open(config).unwrap()
    };
    {
        let node = open();
        let api = Api { router: api::router(node.clone()), node, _scratch: tempfile::tempdir().unwrap() };
        api.create_logs().await;
        api.bulk("/logs/_bulk", &bulk_lines(&LogGenerator::new(9).docs(60))).await;
        api.node.shutdown().await;
    }
    // A brand-new process: nothing in memory, only the bucket directory.
    let node = open();
    let api = Api { router: api::router(node.clone()), node, _scratch: tempfile::tempdir().unwrap() };
    assert_eq!(api.get("/logs/_count").await.1["count"], 60);
    let (_, body) =
        api.post("/logs/_search", json!({ "query": { "term": { "level": "info" } }, "size": 1 })).await;
    assert!(body["hits"]["total"]["value"].as_u64().unwrap() > 0);
    assert_eq!(api.get("/_cat/indices?format=json").await.1[0]["index"], "logs");
}

#[test]
fn error_classification() {
    use ruskdb_common::Error;
    let cases = [
        (Error::NotFound("x".into()), 404),
        (Error::AlreadyExists("x".into()), 400),
        (Error::InvalidRequest("x".into()), 400),
        (Error::Unauthorized("x".into()), 401),
        (Error::Forbidden("x".into()), 403),
        (Error::Conflict("x".into()), 409),
        (Error::Storage("x".into()), 503),
        (Error::Index("x".into()), 500),
        (Error::Internal("x".into()), 500),
    ];
    for (error, status) in cases {
        assert_eq!(api::classify(&error).0.as_u16(), status, "{error:?}");
    }
}

const ADMIN_KEY: &str = "test-admin-key-0123456789";

fn secured() -> Api {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::in_memory(scratch.path());
    config.ingest.commit_interval = Duration::from_millis(20);
    config.ingest.writer_threads = 1;
    config.ingest.writer_memory_bytes = 32 << 20;
    config.ingest.compaction = None;
    config.search.manifest_staleness = Duration::ZERO;
    config.admin_key = Some(ADMIN_KEY.into());
    let node = Node::open(config).unwrap();
    Api { router: api::router(node.clone()), node, _scratch: scratch }
}

impl Api {
    async fn with_key(
        &self,
        key: Option<&str>,
        method: Method,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let body = if body.is_null() { String::new() } else { body.to_string() };
        let response = self.router.clone().oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn api_keys_enforce_roles() {
    let api = secured();
    let admin = Some(ADMIN_KEY);

    // Without a key only the probe, health check and console page are open.
    let (status, body) = api.with_key(None, Method::GET, "/", Value::Null).await;
    assert_eq!((status, body["auth_required"].as_bool()), (StatusCode::OK, Some(true)));
    assert_eq!(api.with_key(None, Method::GET, "/_cluster/health", Value::Null).await.0, StatusCode::OK);
    assert_eq!(api.with_key(None, Method::GET, "/_ui", Value::Null).await.0, StatusCode::OK);
    for (method, path) in [
        (Method::GET, "/_cat/indices?format=json"),
        (Method::PUT, "/logs"),
        (Method::GET, "/_ruskdb/keys"),
        (Method::POST, "/logs/_search"),
    ] {
        let (status, body) = api.with_key(None, method.clone(), path, Value::Null).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(error_type(&body), "security_exception");
    }
    assert_eq!(
        api.with_key(Some("wrong-key"), Method::GET, "/_cat/indices?format=json", Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );
    // A prefix of the right key is still wrong.
    assert_eq!(
        api.with_key(Some(&ADMIN_KEY[..10]), Method::GET, "/_cat/indices?format=json", Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );

    assert_eq!(api.with_key(admin, Method::PUT, "/logs", logs_mapping()).await.0, StatusCode::OK);

    let mut keys = std::collections::HashMap::new();
    for role in ["read", "write", "admin"] {
        let (status, body) = api
            .with_key(
                admin,
                Method::POST,
                "/_ruskdb/keys",
                json!({ "name": format!("{role} key"), "role": role }),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let key = body["key"].as_str().unwrap().to_owned();
        assert!(key.starts_with("rk_") && key.len() > 60);
        assert_eq!(body["record"]["role"], role);
        assert!(body["record"].get("hash").is_none(), "the hash must not be returned");
        keys.insert(role, key);
    }

    let doc = json!({ "message": "hello", "status": 200 });
    let search = json!({ "query": { "match_all": {} } });
    // (role, method, path, body, allowed)
    let cases = [
        ("read", Method::POST, "/logs/_search", search.clone(), true),
        ("read", Method::GET, "/logs/_count", Value::Null, true),
        ("read", Method::GET, "/_cat/indices?format=json", Value::Null, true),
        ("read", Method::POST, "/logs/_doc", doc.clone(), false),
        ("read", Method::GET, "/logs/_doc/none", Value::Null, true),
        ("read", Method::GET, "/logs/_source/none", Value::Null, true),
        ("read", Method::POST, "/logs/_mget", json!({ "ids": ["none"] }), true),
        ("read", Method::POST, "/_mget", json!({ "docs": [{ "_index": "logs", "_id": "none" }] }), true),
        ("read", Method::DELETE, "/logs/_doc/none", Value::Null, false),
        ("read", Method::DELETE, "/logs/_doc/_search", Value::Null, false),
        ("read", Method::POST, "/logs/_update/none", json!({ "doc": {}, "doc_as_upsert": true }), false),
        ("read", Method::POST, "/logs/_update/_mget", json!({ "doc": {}, "doc_as_upsert": true }), false),
        ("read", Method::POST, "/logs/_bulk", Value::Null, false),
        ("read", Method::PUT, "/other", json!({}), false),
        ("read", Method::GET, "/_ruskdb/keys", Value::Null, false),
        // Whoever was given an id may close it, but not what others have open.
        ("read", Method::DELETE, "/_search/scroll", json!({ "scroll_id": "_all" }), false),
        ("read", Method::DELETE, "/_search/scroll/_all", Value::Null, false),
        ("write", Method::DELETE, "/_search/scroll?scroll_id=_all", Value::Null, false),
        ("write", Method::POST, "/logs/_doc", doc.clone(), true),
        ("write", Method::POST, "/logs/_search", search.clone(), true),
        ("write", Method::POST, "/logs/_update/mine", json!({ "doc": doc, "doc_as_upsert": true }), true),
        ("write", Method::GET, "/logs/_doc/mine", Value::Null, true),
        ("write", Method::DELETE, "/logs/_doc/mine", Value::Null, true),
        ("write", Method::DELETE, "/logs", Value::Null, false),
        ("write", Method::POST, "/_ruskdb/keys", json!({ "name": "x" }), false),
        ("admin", Method::PUT, "/other", json!({}), true),
        ("admin", Method::GET, "/_ruskdb/keys", Value::Null, true),
        ("admin", Method::DELETE, "/other", Value::Null, true),
    ];
    for (role, method, path, body, allowed) in cases {
        let (status, response) = api.with_key(Some(&keys[role]), method.clone(), path, body).await;
        if path.ends_with("/none") && allowed {
            assert_eq!(status, StatusCode::NOT_FOUND, "{role} {method} {path} -> {response}");
        } else if allowed {
            assert!(status.is_success(), "{role} {method} {path} -> {status} {response}");
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{role} {method} {path}");
            assert_eq!(error_type(&response), "security_exception");
        }
    }
    let read = Some(keys["read"].as_str());
    for key in [read, admin] {
        let path = "/logs/_search?scroll=1m";
        let (_, page) = api.with_key(read, Method::POST, path, search.clone()).await;
        let id = if key == read { &page["_scroll_id"] } else { &json!("_all") };
        let body = json!({ "scroll_id": id });
        let (status, closed) = api.with_key(key, Method::DELETE, "/_search/scroll", body).await;
        assert_eq!((status, &closed["num_freed"]), (StatusCode::OK, &json!(1)));
    }
    // Elasticsearch clients send "ApiKey"; that scheme works too.
    let request = Request::builder()
        .uri("/logs/_count")
        .header("authorization", format!("ApiKey {}", keys["read"]))
        .body(Body::empty())
        .unwrap();
    assert_eq!(api.router.clone().oneshot(request).await.unwrap().status(), StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_path_reaches_data_without_a_key() {
    let api = secured();
    let (status, _) = api.with_key(Some(ADMIN_KEY), Method::PUT, "/orders", logs_mapping()).await;
    assert_eq!(status, StatusCode::OK);
    // Bodies that name the index themselves, sent below every open path.
    let search = "{\"index\":\"orders\"}\n{}\n";
    let write = "{\"index\":{\"_index\":\"orders\",\"_id\":\"intruder\"}}\n{\"level\":\"info\"}\n";
    let delete = "{\"delete\":{\"_index\":\"orders\",\"_id\":\"1\"}}\n";
    let upsert = r#"{"doc":{},"doc_as_upsert":true}"#;
    let many = r#"{"docs":[{"_index":"orders","_id":"1"}]}"#;
    for prefix in ["", "/_ui", "/_cluster", "/orders", "/_all"] {
        for (method, path, body) in [
            (Method::POST, "_msearch", search),
            (Method::GET, "_msearch", search),
            (Method::POST, "_bulk", write),
            (Method::PUT, "_bulk", write),
            (Method::POST, "_bulk", delete),
            (Method::GET, "_mget", many),
            (Method::POST, "_mget", many),
            (Method::GET, "_doc/1", ""),
            (Method::HEAD, "_doc/1", ""),
            (Method::DELETE, "_doc/1", ""),
            (Method::GET, "_source/1", ""),
            (Method::POST, "_update/1", upsert),
            (Method::POST, "_search", "{}"),
            (Method::POST, "_count", "{}"),
        ] {
            let path = format!("{prefix}/{path}");
            let (status, _, _) = api.call(method.clone(), &path, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
    }
    let (_, body) = api.with_key(Some(ADMIN_KEY), Method::GET, "/orders/_count", Value::Null).await;
    assert_eq!(body["count"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn api_keys_are_listed_revoked_and_stored_hashed() {
    let api = secured();
    let admin = Some(ADMIN_KEY);
    let (_, created) = api
        .with_key(admin, Method::POST, "/_ruskdb/keys", json!({ "name": "storefront", "role": "read" }))
        .await;
    let (key, id) =
        (created["key"].as_str().unwrap().to_owned(), created["record"]["id"].as_str().unwrap().to_owned());

    let (_, listed) = api.with_key(admin, Method::GET, "/_ruskdb/keys", Value::Null).await;
    assert_eq!(listed["keys"].as_array().unwrap().len(), 1);
    assert_eq!(listed["keys"][0]["name"], "storefront");
    assert!(!listed.to_string().contains(&key), "listing must never reveal a key");

    // What is in the bucket cannot be used to authenticate.
    let objects = api.node.storage.list("system/keys", None).await.unwrap();
    assert_eq!(objects.len(), 1);
    let stored =
        String::from_utf8(api.node.storage.get(&objects[0].path).await.unwrap().unwrap().to_vec()).unwrap();
    assert!(!stored.contains(&key) && stored.contains("\"hash\""));
    let hash = serde_json::from_str::<Value>(&stored).unwrap()["hash"].as_str().unwrap().to_owned();
    assert_eq!(
        api.with_key(Some(&hash), Method::GET, "/_cat/indices?format=json", Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );

    assert_eq!(
        api.with_key(Some(&key), Method::GET, "/_cat/indices?format=json", Value::Null).await.0,
        StatusCode::OK
    );
    assert_eq!(
        api.with_key(admin, Method::DELETE, &format!("/_ruskdb/keys/{id}"), Value::Null).await.0,
        StatusCode::OK
    );
    assert_eq!(
        api.with_key(Some(&key), Method::GET, "/_cat/indices?format=json", Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api.with_key(admin, Method::DELETE, &format!("/_ruskdb/keys/{id}"), Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api.with_key(admin, Method::DELETE, "/_ruskdb/keys/..%2Fx", Value::Null).await.0,
        StatusCode::BAD_REQUEST
    );

    for bad in [json!({}), json!({ "name": "" }), json!({ "name": "x", "role": "root" })] {
        assert_eq!(api.with_key(admin, Method::POST, "/_ruskdb/keys", bad).await.0, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn open_node_has_no_key_management_and_serves_the_console() {
    let api = Api::new();
    assert_eq!(api.get("/").await.1["auth_required"], false);
    assert_eq!(api.get("/_ruskdb/keys").await.0, StatusCode::BAD_REQUEST);
    let request = Request::builder().uri("/_ui").body(Body::empty()).unwrap();
    let response = api.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    let page = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&page).contains("RuskDB Console"));
}

#[tokio::test(flavor = "multi_thread")]
async fn suggest_endpoint() {
    let api = Api::new();
    api.create_logs().await;
    let docs: Vec<String> =
        ["connection refused by upstream", "connection reset", "connected to upstream", "request completed"]
            .iter()
            .map(|m| json!({ "message": m }).to_string())
            .collect();
    api.bulk("/logs/_bulk", &bulk_lines(&docs)).await;

    let (status, body) = api.post("/logs/_suggest", json!({ "field": "message", "text": "conn" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["completions"][0], json!({ "text": "connection", "doc_count": 2 }));
    assert_eq!(body["completions"][1]["text"], "connected");
    assert!(body["took_ms"].is_number());
    assert_eq!(body["correction"], Value::Null);

    let (_, body) = api
        .post("/logs/_suggest", json!({ "field": "message", "text": "conection refusd", "size": 3 }))
        .await;
    assert_eq!(body["correction"]["text"], "connection refused");
    assert_eq!(body["correction"]["changes"].as_array().unwrap().len(), 2);

    for bad in [
        json!({ "text": "a" }),
        json!({ "field": "message" }),
        json!({ "field": "status", "text": "2" }),
        json!({ "field": "message", "text": "a", "size": "many" }),
    ] {
        assert_eq!(api.post("/logs/_suggest", bad).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        api.post("/missing/_suggest", json!({ "field": "f", "text": "a" })).await.0,
        StatusCode::NOT_FOUND
    );
}

/// Runs without a disk cache, so that a mistake here touches no files.
#[tokio::test]
async fn names_with_separators_reach_no_index() {
    let api = Api::new();
    api.create_logs().await;
    api.post("/logs/_doc", json!({ "message": "hello" })).await;
    let objects = api.node.storage.list("indexes", None).await.unwrap().len();
    for name in [
        "%2F",
        "logs%2F",
        "%2Flogs",
        "logs%2Fmanifest",
        "..",
        "%2E%2E",
        "logs%2F..",
        "%2E%2E%2Findexes%2Flogs",
    ] {
        for method in [Method::DELETE, Method::PUT, Method::GET] {
            let (status, body, _) = api.call(method.clone(), &format!("/{name}"), "").await;
            assert!(status.is_client_error(), "{method} {name}: {status} {body}");
        }
        for path in ["_search", "_count", "_stats", "_disk_usage"] {
            let (status, body) = api.get(&format!("/{name}/{path}")).await;
            assert!(status.is_client_error(), "{name}/{path}: {status} {body}");
        }
        let (status, _) = api.post(&format!("/{name}/_doc"), json!({ "message": "x" })).await;
        assert!(status.is_client_error(), "{name}/_doc: {status}");
        let (status, _) = api.post(&format!("/{name}/_forcemerge"), json!({})).await;
        assert!(status.is_client_error(), "{name}/_forcemerge: {status}");
    }
    for name in ["/", "/tmp/x", "logs/", "../logs"] {
        let action = json!({ "index": { "_index": name } }).to_string();
        let (status, body) = api.bulk("/_bulk", &[action, json!({ "message": "x" }).to_string()]).await;
        assert_eq!((status, &body["errors"]), (StatusCode::OK, &json!(true)), "{name}");
        assert_eq!(
            body["items"][0]["index"]["error"]["type"], "invalid_index_name_exception",
            "{name}: {body}"
        );
    }
    assert_eq!(api.node.storage.list("indexes", None).await.unwrap().len(), objects);
    assert_eq!(api.get("/logs/_count").await.1["count"], 1);
}

#[tokio::test]
async fn writing_an_id_again_replaces_the_document() {
    let api = Api::new();
    api.create_logs().await;
    let write = async |method: Method, path: &str, status: i64| {
        let (code, body, _) = api.call(method, path, json!({ "status": status }).to_string()).await;
        (
            code.as_u16(),
            body["result"].as_str().map(str::to_owned),
            body["error"]["type"].as_str().map(str::to_owned),
        )
    };
    let (created, updated) = (Some("created".to_string()), Some("updated".to_string()));
    let conflict = Some("version_conflict_engine_exception".to_string());
    assert_eq!(write(Method::PUT, "/logs/_doc/1", 1).await, (201, created.clone(), None));
    assert_eq!(write(Method::PUT, "/logs/_doc/1", 2).await, (200, updated.clone(), None));
    assert_eq!(write(Method::POST, "/logs/_doc/1", 3).await, (200, updated, None));
    // Only if it is new.
    assert_eq!(write(Method::PUT, "/logs/_create/1", 4).await, (409, None, conflict.clone()));
    assert_eq!(write(Method::PUT, "/logs/_doc/1?op_type=create", 5).await, (409, None, conflict));
    assert_eq!(write(Method::PUT, "/logs/_create/2", 6).await, (201, created.clone(), None));
    assert_eq!(write(Method::PUT, "/logs/_doc/3?op_type=create", 7).await, (201, created, None));
    // What cannot be honoured is refused, not ignored.
    for (option, status, expected) in [
        ("if_seq_no=1&if_primary_term=1", 409, "version_conflict_engine_exception"),
        ("version=3", 400, "action_request_validation_exception"),
        ("version_type=external", 400, "action_request_validation_exception"),
        ("op_type=delete", 400, "illegal_argument_exception"),
        ("refresh=maybe", 400, "illegal_argument_exception"),
    ] {
        let (code, _, kind) = write(Method::PUT, &format!("/logs/_doc/1?{option}"), 8).await;
        assert_eq!((code, kind.as_deref()), (status, Some(expected)), "{option}");
    }
    let (_, found) = api.post("/logs/_search", json!({ "sort": [{ "status": "asc" }] })).await;
    let statuses: Vec<&Value> =
        found["hits"]["hits"].as_array().unwrap().iter().map(|hit| &hit["_source"]["status"]).collect();
    assert_eq!(statuses, [3, 6, 7]);

    let lines = [
        r#"{"index":{"_id":"1"}}"#,
        r#"{"status":10}"#,
        r#"{"create":{"_id":"1"}}"#,
        r#"{"status":11}"#,
        r#"{"index":{"_id":"9"}}"#,
        r#"{"status":12}"#,
        r#"{"index":{"_id":"2","if_seq_no":0,"if_primary_term":1}}"#,
        r#"{"status":13}"#,
        r#"{"index":{"_id":"4"}}"#,
        r#"{"status":"not a number"}"#,
        r#"{"index":{"_id":""}}"#,
        r#"{"status":14}"#,
        r#"{"index":{"_id":"3","op_type":"create"}}"#,
        r#"{"status":15}"#,
    ];
    let (status, body) = api.bulk("/logs/_bulk", &lines.map(String::from)).await;
    assert_eq!((status, &body["errors"]), (StatusCode::OK, &json!(true)));
    let items: Vec<(String, u64)> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let item = item.as_object().unwrap().values().next().unwrap();
            let what = item["result"].as_str().or(item["error"]["type"].as_str()).unwrap();
            (what.to_string(), item["status"].as_u64().unwrap())
        })
        .collect();
    let expected = [
        ("updated", 200),
        ("version_conflict_engine_exception", 409),
        ("created", 201),
        ("version_conflict_engine_exception", 409),
        ("document_parsing_exception", 400),
        ("illegal_argument_exception", 400),
        ("version_conflict_engine_exception", 409),
    ];
    assert_eq!(items, expected.map(|(what, status)| (what.to_string(), status)));
    assert_eq!(body["items"][1]["create"]["_id"], "1", "failed items still say which document it was");
    assert_eq!(api.get("/logs/_count").await.1["count"], 4);
}

#[tokio::test]
async fn an_index_recreated_under_its_name_starts_from_nothing() {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::in_memory(scratch.path());
    config.ingest.commit_interval = Duration::from_millis(20);
    config.result_cache_bytes = 1 << 20;
    let node = Node::open(config).unwrap();
    let api = Api { router: api::router(node.clone()), node, _scratch: scratch };
    for round in 0..3 {
        // Another mapping every time, and the same number of writes.
        let field = format!("field{round}");
        let mapping = json!({ "mappings": { "properties": { &field: { "type": "keyword" } } } });
        assert_eq!(api.put("/things", mapping).await.0, StatusCode::OK);
        let (status, body) = api.put("/things/_doc/1", json!({ &field: format!("value{round}") })).await;
        assert_eq!(status, StatusCode::CREATED, "round {round}: {body}");
        // Nothing cached for an earlier index of this name may answer.
        for path in ["/things/_search", "/_all/_search", "/thing*/_search"] {
            let (_, found) = api.post(path, json!({ "query": { "match_all": {} } })).await;
            assert_eq!(
                found["hits"]["hits"][0]["_source"],
                json!({ &field: format!("value{round}") }),
                "{path}"
            );
        }
        let (status, _) = api.post("/things/_search", json!({ "query": { "term": { &field: "x" } } })).await;
        assert_eq!(status, StatusCode::OK);
        let (_, suggestions) = api.post("/things/_suggest", json!({ "field": field, "text": "val" })).await;
        assert_eq!(suggestions["completions"][0]["text"], format!("value{round}"), "{suggestions}");
        assert_eq!(api.call(Method::DELETE, "/things", "").await.0, StatusCode::OK);
        assert_eq!(api.get("/things/_count").await.0, StatusCode::NOT_FOUND);
        assert_eq!(api.post("/_all/_search", json!({})).await.1["hits"]["total"]["value"], 0);
        assert_eq!(api.get("/_cat/indices?format=json").await.1, json!([]));
    }
}

/// One thread runs everything here, so whatever holds it up shows.
#[tokio::test(flavor = "current_thread")]
async fn hostile_queries_are_refused_without_holding_up_others() {
    let api = Api::new();
    api.create_logs().await;
    api.post("/logs/_doc", json!({ "message": "hello", "service": "api" })).await;
    let deep = |n: usize| format!("{}a{}", "(b ".repeat(n), ")".repeat(n));
    for query in [
        json!({ "regexp": { "service": "((a{1,50}){1,50}){1,50}" } }),
        json!({ "regexp": { "service": "a".repeat(1001) } }),
        json!({ "query_string": { "query": deep(900) } }),
        json!({ "query_string": { "query": deep(100_000) } }),
        json!({ "query_string": { "query": "NOT ".repeat(1000) + "a" } }),
    ] {
        let started = std::time::Instant::now();
        let (status, body) = api.post("/logs/_search", json!({ "query": query })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }
    // Parentheses around a single word mean nothing, however many.
    let redundant = format!("{}hello{}", "(".repeat(900), ")".repeat(900));
    let (status, body) =
        api.post("/logs/_search", json!({ "query": { "query_string": { "query": redundant } } })).await;
    assert_eq!((status, &body["hits"]["total"]["value"]), (StatusCode::OK, &json!(1)), "{body}");
    // The slowest pattern still allowed, with a health check meanwhile.
    let slow = api.post("/logs/_search", json!({ "query": { "regexp": { "service": "(a?){900}" } } }));
    let quick = async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let started = std::time::Instant::now();
        assert_eq!(api.get("/_cluster/health").await.0, StatusCode::OK);
        started.elapsed()
    };
    let (_, waited) = tokio::join!(slow, quick);
    assert!(waited < Duration::from_millis(200), "{waited:?}");
}

#[tokio::test]
async fn number_ids_are_kept_digit_by_digit() {
    let api = Api::new();
    api.create_logs().await;
    let ids = ["18446744073709551616", "18446744073709551617", "7", "1.5", "1.50", "1e2", "-3"];
    let lines: Vec<String> = ids
        .iter()
        .flat_map(|id| [format!(r#"{{"index":{{"_index":"logs","_id": {id} }}}}"#), r#"{"status":1}"#.into()])
        .collect();
    let (_, body) = api.bulk("/_bulk", &lines).await;
    let items = body["items"].as_array().unwrap();
    for (item, id) in items.iter().zip(ids) {
        assert_eq!((&item["index"]["_id"], &item["index"]["result"]), (&json!(id), &json!("created")));
    }
    assert_eq!(api.get("/logs/_count").await.1["count"], ids.len());
    // A number and the text of it are the same id.
    assert_eq!(api.put("/logs/_doc/7", json!({ "status": 2 })).await.1["result"], "updated");
}

#[tokio::test]
async fn names_are_taken_as_they_are() {
    let api = Api::new();
    api.create_logs().await;
    for name in ["logs%20", "%20logs", "missing%20", "%20"] {
        for path in ["_search", "_count"] {
            let (status, body) = api.get(&format!("/{name}/{path}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{name}/{path}: {body}");
        }
    }
    // The web console lives there.
    assert_eq!(api.put("/console", json!({})).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn keys_promise_no_more_than_they_do() {
    let api = secured();
    let admin = Some(ADMIN_KEY);
    let create = async |body: Value| api.with_key(admin, Method::POST, "/_ruskdb/keys", body).await;
    let (status, body) = create(json!({ "name": "shop", "role": "read", "indexes": ["shop"] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]["reason"].as_str().unwrap().contains("[indexes] is not supported"), "{body}");

    let (_, body) = create(json!({ "name": "reader", "role": "read" })).await;
    let reader = body["key"].as_str().unwrap().to_string();
    let (_, body) = create(json!({ "name": "writer", "role": "write" })).await;
    let writer = body["key"].as_str().unwrap().to_string();
    assert_eq!(api.with_key(admin, Method::PUT, "/logs", logs_mapping()).await.0, StatusCode::OK);
    // Clients ask whether an index exists with HEAD.
    assert_eq!(api.with_key(Some(&reader), Method::HEAD, "/logs", Value::Null).await.0, StatusCode::OK);
    assert_eq!(api.with_key(Some(&reader), Method::HEAD, "/no", Value::Null).await.0, StatusCode::NOT_FOUND);
    // An id may look like an endpoint, for good or ill.
    let doc = json!({ "message": "x" });
    for path in ["/logs/_doc/_forcemerge", "/logs/_create/_search", "/logs/_doc/_count"] {
        assert_eq!(
            api.with_key(Some(&writer), Method::PUT, path, doc.clone()).await.0,
            StatusCode::CREATED,
            "{path}"
        );
        assert_eq!(
            api.with_key(Some(&reader), Method::PUT, path, doc.clone()).await.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let merge = api.with_key(Some(&writer), Method::POST, "/logs/_forcemerge", Value::Null).await;
    assert_eq!(merge.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn requests_that_could_be_read_two_ways_are_refused() {
    let api = Api::new();
    api.create_logs().await;
    assert_eq!(api.put("/orders", logs_mapping()).await.0, StatusCode::OK);
    for header in [
        r#"{"index":{"_id":1},"create":{"_id":2}}"#,
        r#"{"index":{"_index":["orders"]}}"#,
        r#"{"index":"orders"}"#,
        r#"{"index":["orders"]}"#,
        r#"{"index":null}"#,
        r#"{"index":{"index":"orders"}}"#,
        r#"{"index":{"id":"1"}}"#,
        "{}",
        "5",
    ] {
        let (status, body) = api.bulk("/logs/_bulk", &[header.into(), r#"{"status":1}"#.into()]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{header}: {body}");
    }
    assert_eq!(api.get("/_count").await.1["count"], 0);

    // What clients may add, although it means nothing here.
    let extra = r#"{"index":{"_type":"_doc","routing":"a","pipeline":null,"require_alias":false}}"#;
    let (_, body) = api.bulk("/orders/_bulk", &[extra.into(), r#"{"status":1}"#.into()]).await;
    assert_eq!(body["errors"], false, "{body}");
    for (header, expected) in [
        (r#"{"index":"orders"}"#, Ok(1)),
        (r#"{"indices":["orders"]}"#, Ok(1)),
        (r#"{"indices":"logs","ignore_unavailable":true}"#, Ok(0)),
        (r#"{"index":"orders","allow_partial_search_results":true,"ignoreThrottled":true}"#, Ok(1)),
        ("", Ok(1)),
        ("{}", Ok(1)),
        (r#"{"Index":"logs"}"#, Err(400)),
        (r#"{"indexes":"logs"}"#, Err(400)),
        ("5", Err(400)),
        (r#"["logs"]"#, Err(400)),
    ] {
        let (_, body) = api.bulk("/_msearch", &[header.into(), r#"{"size":0}"#.into()]).await;
        let answer = &body["responses"][0];
        match expected {
            Ok(total) => assert_eq!(answer["hits"]["total"]["value"], total, "{header}: {answer}"),
            Err(status) => assert_eq!(answer["status"], status, "{header}: {answer}"),
        }
    }
}

/// Clients give up on what takes long. That must not leave it half done.
#[tokio::test]
async fn a_deletion_goes_on_without_its_caller() {
    let api = Api::new();
    api.create_logs().await;
    api.put("/logs/_doc/1", json!({ "status": 1 })).await;
    tokio::select! {
        biased;
        _ = api.node.delete_index("logs") => panic!("nothing was interrupted"),
        () = std::future::ready(()) => {}
    }
    let mut left = 1;
    for _ in 0..200 {
        left = api.node.storage.list("indexes/logs/splits", None).await.unwrap().len();
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(left, 0);
    assert_eq!(api.get("/logs").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn one_damaged_index_leaves_the_others_alone() {
    let api = Api::new();
    api.create_logs().await;
    api.put("/logs/_doc/1", json!({ "status": 1 })).await;
    let manifest = "indexes/broken/manifest/00000000000000000001.json";
    api.node.storage.put(manifest, "{\"cut".into()).await.unwrap();
    let (status, rows) = api.get("/_cat/indices?format=json").await;
    assert_eq!(status, StatusCode::OK);
    let health: Vec<_> = rows.as_array().unwrap().iter().map(|r| (&r["index"], &r["health"])).collect();
    assert_eq!(health, [(&json!("broken"), &json!("red")), (&json!("logs"), &json!("green"))]);
    for path in ["/logs/_count", "/lo*/_count", "/logs,lo*/_count"] {
        assert_eq!(api.get(path).await.1["count"], 1, "{path}");
    }
    // What would leave out the damaged one says so.
    assert_eq!(api.get("/_count").await.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(api.call(Method::DELETE, "/broken", "").await.0, StatusCode::OK);
    assert_eq!(api.get("/_count").await.1["count"], 1);
}

#[tokio::test]
async fn blank_headers_mean_the_index_in_the_path() {
    let api = Api::new();
    api.create_logs().await;
    api.put("/logs/_doc/1", json!({ "status": 1 })).await;
    let two = "\n{\"size\":0}\r\n\r\n{\"size\":1}\n\n";
    let (status, body, _) = api.call(Method::POST, "/logs/_msearch", two).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answers = body["responses"].as_array().unwrap();
    let hits: Vec<_> = answers.iter().map(|a| a["hits"]["hits"].as_array().map(Vec::len)).collect();
    assert_eq!(hits, [Some(0), Some(1)], "{body}");
    let (_, body, _) = api.call(Method::POST, "/logs/_msearch", "{}\n\n{}\n{}\n").await;
    assert_eq!(body["responses"][0]["status"], 400, "{body}");
    assert_eq!(body["responses"][1]["status"], 200, "{body}");
}

/// An answer without what is said about versions and copies.
fn plain(mut answer: Value) -> Value {
    match &mut answer {
        Value::Object(members) => {
            for name in ["_version", "_seq_no", "_primary_term", "_shards", "forced_refresh"] {
                members.remove(name);
            }
            members.values_mut().for_each(|member| *member = plain(member.take()));
        }
        Value::Array(items) => items.iter_mut().for_each(|item| *item = plain(item.take())),
        _ => {}
    }
    answer
}

/// Two documents to read: `1` with nested fields and a long number, and `2`.
async fn api_with_documents() -> Api {
    let api = Api::new();
    api.create_logs().await;
    let first = r#"{"status":1,"big":12345678901234567890123,"o":{"x":[1.10,2],"y":"z"},"level":"info"}"#;
    assert_eq!(api.call(Method::PUT, "/logs/_doc/1", first).await.0, StatusCode::CREATED);
    assert_eq!(api.put("/logs/_doc/2", json!({ "status": 2 })).await.0, StatusCode::CREATED);
    api
}

/// The status and the text of an answer: parsing it would round its numbers.
async fn text(api: &Api, method: Method, path: &str, body: &str) -> (u16, String) {
    let request = Request::builder().method(method).uri(path).body(Body::from(body.to_string())).unwrap();
    let response = api.router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_read_by_id() {
    let api = api_with_documents().await;
    let source = r#"{"status":1,"big":12345678901234567890123,"o":{"x":[1.10,2],"y":"z"},"level":"info"}"#;
    let numbers = r#""_version":1,"_seq_no":0,"_primary_term":1"#;
    let whole = format!(r#"{{"_index":"logs","_id":"1",{numbers},"found":true,"_source":{source}}}"#);
    for options in ["", "?realtime=false", "?_source=true", "?refresh=true&preference=_local&routing=a"] {
        let answer = text(&api, Method::GET, &format!("/logs/_doc/1{options}"), "").await;
        assert_eq!(answer, (200, whole.clone()), "{options}");
    }
    assert_eq!(text(&api, Method::GET, "/logs/_source/1", "").await, (200, source.into()));
    // Some of its fields.
    for (options, expected) in [
        ("_source=status,level", json!({ "status": 1, "level": "info" })),
        ("_source=o.x", json!({ "o": { "x": [1.10, 2] } })),
        ("_source_includes=o.*,status&_source_excludes=o.x", json!({ "status": 1, "o": { "y": "z" } })),
        ("_source_excludes=o,big", json!({ "status": 1, "level": "info" })),
        ("_source=true&_source_includes=level", json!({ "level": "info" })),
        ("_source=nothing", json!({})),
    ] {
        let (_, body) = api.get(&format!("/logs/_doc/1?{options}")).await;
        assert_eq!(body["_source"], expected, "{options}");
        assert_eq!(api.get(&format!("/logs/_source/1?{options}")).await.1, expected, "{options}");
    }
    let (_, body) = api.get("/logs/_doc/1?_source=false").await;
    assert_eq!(plain(body), json!({ "_index": "logs", "_id": "1", "found": true }));
    assert_eq!(api.get("/logs/_source/1?_source=false").await.0, StatusCode::BAD_REQUEST);

    // Not there.
    let (status, body) = api.get("/logs/_doc/3").await;
    assert_eq!(
        (status, body),
        (StatusCode::NOT_FOUND, json!({ "_index": "logs", "_id": "3", "found": false }))
    );
    let (status, body) = api.get("/logs/_source/3").await;
    assert_eq!((status, error_type(&body)), (StatusCode::NOT_FOUND, "resource_not_found_exception"));
    for path in ["/none/_doc/1", "/none/_source/1", "/lo*/_doc/1", "/_all/_doc/1", "/logs,logs/_doc/1"] {
        let (status, body) = api.get(path).await;
        assert_eq!(
            (status, error_type(&body)),
            (StatusCode::NOT_FOUND, "index_not_found_exception"),
            "{path}"
        );
    }
    // Asking whether it is there.
    for (path, expected) in
        [("/logs/_doc/1", 200), ("/logs/_doc/3", 404), ("/logs/_source/2", 200), ("/logs/_source/3", 404)]
    {
        assert_eq!(text(&api, Method::HEAD, path, "").await, (expected, String::new()), "{path}");
    }
    // What would not be honoured.
    for option in ["version=x", "version_type=other", "if_seq_no=-1", "realtime=maybe"] {
        for path in ["/logs/_doc/1", "/logs/_source/1"] {
            let (status, body) = api.get(&format!("{path}?{option}")).await;
            assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "illegal_argument_exception"));
        }
    }
    // Any text can be an id.
    let id = "a/b c?ü*,\"";
    let encoded = "a%2Fb%20c%3F%C3%BC*,%22";
    assert_eq!(api.put(&format!("/logs/_doc/{encoded}"), json!({ "status": 9 })).await.1["_id"], id);
    let (status, body) = api.get(&format!("/logs/_doc/{encoded}")).await;
    assert_eq!((status, &body["_id"], &body["_source"]["status"]), (StatusCode::OK, &json!(id), &json!(9)));
}

#[tokio::test(flavor = "multi_thread")]
async fn many_documents_are_read_at_once() {
    let api = api_with_documents().await;
    assert_eq!(api.put("/orders", logs_mapping()).await.0, StatusCode::OK);
    api.put("/orders/_doc/1", json!({ "status": 100, "level": "paid" })).await;
    let (status, body) = api
        .post(
            "/_mget?_source_includes=status",
            json!({ "docs": [
                { "_index": "logs", "_id": "2" },
                { "_index": "orders", "_id": 1 },
                { "_index": "logs", "_id": "3", "routing": "a" },
                { "_index": "none", "_id": "1" },
                { "_index": "logs", "_id": "1", "_source": ["level", "o.y"] },
                { "_index": "orders", "_id": "1", "_source": false },
                { "_index": "orders", "_id": "1", "_source": { "excludes": "status" } },
                { "_index": "orders", "_id": "1", "_source": true },
                { "_index": "logs", "_id": "2" },
            ] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let expected = json!([
        { "_index": "logs", "_id": "2", "found": true, "_source": { "status": 2 } },
        { "_index": "orders", "_id": "1", "found": true, "_source": { "status": 100 } },
        { "_index": "logs", "_id": "3", "found": false },
        { "_index": "none", "_id": "1", "error": null },
        { "_index": "logs", "_id": "1", "found": true, "_source": { "level": "info", "o": { "y": "z" } } },
        { "_index": "orders", "_id": "1", "found": true },
        { "_index": "orders", "_id": "1", "found": true, "_source": { "level": "paid" } },
        { "_index": "orders", "_id": "1", "found": true, "_source": { "status": 100, "level": "paid" } },
        { "_index": "logs", "_id": "2", "found": true, "_source": { "status": 2 } },
    ]);
    let mut docs = plain(body["docs"].clone());
    let error = docs[3]["error"].take();
    assert_eq!(docs, expected);
    for error in [&error, &error["root_cause"][0]] {
        assert_eq!(error["type"], "index_not_found_exception");
        assert_eq!((&error["reason"], &error["index"]), (&json!("no such index [none]"), &json!("none")));
    }

    // By id alone, in the index of the path. Long numbers are not rounded.
    let long = "12345678901234567890123";
    api.put(&format!("/logs/_doc/{long}"), json!({ "status": 5 })).await;
    let ids = format!(r#"{{"ids":[{long},"1",12345678901234567890124]}}"#);
    let (_, body) = text(&api, Method::GET, "/logs/_mget?_source=big", &ids).await;
    let expected = concat!(
        r#"{"docs":[{"_index":"logs","_id":"12345678901234567890123","_version":1,"_seq_no":2,"#,
        r#""_primary_term":1,"found":true,"_source":{}},{"_index":"logs","_id":"1","_version":1,"#,
        r#""_seq_no":0,"_primary_term":1,"found":true,"_source":{"big":12345678901234567890123}},"#,
        r#"{"_index":"logs","_id":"12345678901234567890124","found":false}]}"#
    );
    assert_eq!(body, expected);
    // The index of the path is only for those without one.
    let docs = json!({ "docs": [{ "_id": "2" }, { "_index": "orders", "_id": "2" }] });
    let (_, body) = api.post("/logs/_mget", docs).await;
    assert_eq!((&body["docs"][0]["found"], &body["docs"][1]["found"]), (&json!(true), &json!(false)));

    let invalid = "action_request_validation_exception";
    for (path, body, kind, needle) in [
        ("/_mget", json!({}), invalid, " 1: no documents to get;"),
        ("/logs/_mget", json!({ "ids": [] }), invalid, "no documents to get"),
        (
            "/_mget",
            json!({ "docs": [{ "_id": "1" }, { "_index": "logs" }] }),
            invalid,
            " 1: index is missing for doc 0;2: id is missing for doc 1;",
        ),
        (
            "/logs/_mget",
            json!({ "ids": vec!["1"; 10_001] }),
            "illegal_argument_exception",
            "at most 10000 documents",
        ),
        ("/_mget", json!({ "ids": ["1"] }), invalid, "index is missing for doc 0"),
        ("/logs/_mget", json!({ "id": ["1"] }), "parsing_exception", "unknown key [id] for a START_ARRAY"),
        ("/logs/_mget", json!({ "ids": [["1"]] }), "illegal_argument_exception", "should only contain ids"),
        ("/logs/_mget", json!({ "ids": "1" }), "illegal_argument_exception", "malformed"),
        (
            "/logs/_mget",
            json!({ "docs": [{ "_id": "1", "_routing": "2" }] }),
            "parse_exception",
            "unknown field [_routing]",
        ),
    ] {
        let (status, answer) = api.post(path, body).await;
        assert_eq!((status, error_type(&answer)), (StatusCode::BAD_REQUEST, kind), "{needle}");
        assert!(answer["error"]["reason"].as_str().unwrap().contains(needle), "{needle}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_deleted_by_id() {
    let api = api_with_documents().await;
    let delete = async |path: &str| {
        let (status, body, _) = api.call(Method::DELETE, path, "").await;
        (status.as_u16(), plain(body))
    };
    // Not if it depends on something that is not so.
    for (option, expected) in [
        ("if_seq_no=1&if_primary_term=1", (409, "version_conflict_engine_exception")),
        ("version=3", (400, "action_request_validation_exception")),
        ("version_type=external", (400, "action_request_validation_exception")),
    ] {
        let (status, body) = delete(&format!("/logs/_doc/1?{option}")).await;
        assert_eq!((status, error_type(&body)), expected, "{option}");
    }
    assert_eq!(api.get("/logs/_count").await.1["count"], 2);
    let deleted = json!({ "_index": "logs", "_id": "1", "result": "deleted" });
    assert_eq!(delete("/logs/_doc/1?refresh=wait_for").await, (200, deleted));
    let missing = json!({ "_index": "logs", "_id": "1", "result": "not_found" });
    assert_eq!(delete("/logs/_doc/1").await, (404, missing));
    assert_eq!(api.get("/logs/_doc/1").await.0, StatusCode::NOT_FOUND);
    let (_, body) = api.post("/logs/_search", json!({})).await;
    assert_eq!((&body["hits"]["total"]["value"], &body["hits"]["hits"][0]["_id"]), (&json!(1), &json!("2")));
    let (status, body) = delete("/none/_doc/1").await;
    assert_eq!((status, error_type(&body)), (404, "index_not_found_exception"));
    assert_eq!(api.put("/logs/_create/1", json!({ "status": 3 })).await.0, StatusCode::CREATED);
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_updated_by_id() {
    let api = api_with_documents().await;
    let result = |id: &str, result: &str| json!({ "_index": "logs", "_id": id, "result": result });
    let update = async |path: &str, body: Value| {
        let (status, body) = api.post(&format!("/logs/_update/{path}"), body).await;
        (status.as_u16(), plain(body))
    };
    let changes = json!({ "doc": { "status": 7, "o": { "y": "new" } } });
    assert_eq!(update("1", changes.clone()).await, (200, result("1", "updated")));
    let source = r#"{"status":7,"big":12345678901234567890123,"o":{"x":[1.10,2],"y":"new"},"level":"info"}"#;
    assert_eq!(text(&api, Method::GET, "/logs/_source/1", "").await, (200, source.into()));
    assert_eq!(update("1", changes.clone()).await, (200, result("1", "noop")));
    let insisting = json!({ "doc": { "status": 7 }, "detect_noop": false });
    assert_eq!(update("1?retry_on_conflict=3", insisting).await, (200, result("1", "updated")));

    let (status, body) = update("3", changes.clone()).await;
    assert_eq!((status, error_type(&body)), (404, "document_missing_exception"));
    assert_eq!(body["error"]["reason"], "[3]: document missing");
    let with = |more: Value| {
        let mut body = changes.clone();
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        body
    };
    let upsert = with(json!({ "upsert": { "status": 1, "level": "new" } }));
    assert_eq!(update("3", upsert.clone()).await, (201, result("3", "created")));
    assert_eq!(api.get("/logs/_source/3").await.1, json!({ "status": 1, "level": "new" }));
    assert_eq!(update("3", upsert).await, (200, result("3", "updated")));
    let merged = json!({ "status": 7, "level": "new", "o": { "y": "new" } });
    assert_eq!(api.get("/logs/_source/3").await.1, merged);
    // The changes win over what else there is to start from.
    let both = with(json!({ "upsert": { "status": 1 }, "doc_as_upsert": true }));
    assert_eq!(update("4", both).await, (201, result("4", "created")));
    assert_eq!(api.get("/logs/_source/4").await.1, changes["doc"]);

    // The document as it then is.
    let (status, body) = update("3", json!({ "doc": { "level": "x" }, "_source": ["level"] })).await;
    let get = json!({ "found": true, "_source": { "level": "x" } });
    assert_eq!((status, &body["result"], &body["get"]), (200, &json!("updated"), &get));
    let whole = json!({ "status": 7, "level": "x", "o": { "y": "new" } });
    let (_, body) = update("3?_source=true", json!({ "doc": {} })).await;
    assert_eq!((&body["result"], &body["get"]["_source"]), (&json!("noop"), &whole));
    let (_, body) = update("3?_source_excludes=o", json!({ "doc": {} })).await;
    assert_eq!(body["get"]["_source"], json!({ "status": 7, "level": "x" }));

    // Nothing of what is refused changes anything.
    let missing = "Validation Failed: 1: script or doc is missing;";
    let twice = "Validation Failed: 1: can't provide both script and doc;";
    let flag = "[UpdateRequest] failed to parse field [doc_as_upsert]";
    for (body, needle) in [
        (json!({}), missing),
        (json!({ "upsert": {} }), missing),
        (json!({ "doc": {}, "script": "1" }), twice),
        (json!({ "doc": null }), "[UpdateRequest] doc doesn't support values of type: VALUE_NULL"),
        (json!({ "doc": [1] }), "[UpdateRequest] doc doesn't support values of type: START_ARRAY"),
        (
            json!({ "doc": {}, "upsert": 1 }),
            "[UpdateRequest] upsert doesn't support values of type: VALUE_NUMBER",
        ),
        (json!({ "doc": {}, "doc_as_upsert": "yes" }), flag),
        (json!({ "script": 5 }), "[UpdateRequest] script doesn't support values of type: VALUE_NUMBER"),
        (json!({ "dac": {} }), "[UpdateRequest] unknown field [dac] did you mean [doc]?"),
        (json!({ "status": 1 }), "[UpdateRequest] unknown field [status]"),
        (json!([]), "[UpdateRequest] Expected START_OBJECT but was: START_ARRAY"),
    ] {
        let (status, answer) = update("3", body).await;
        assert_eq!((status, &answer["error"]["reason"]), (400, &json!(needle)), "{answer}");
    }
    let (status, answer) = update("3", json!({ "doc": { "status": "many" } })).await;
    assert_eq!((status, error_type(&answer)), (400, "document_parsing_exception"), "{answer}");
    assert!(answer["error"]["reason"].as_str().unwrap().contains("[status] of type [long]"), "{answer}");
    assert_eq!(api.get("/logs/_source/3").await.1, whole);
    assert_eq!(api.call(Method::POST, "/logs/_update/3", "").await.0, StatusCode::BAD_REQUEST);
    let (status, body) = api.post("/none/_update/3", changes).await;
    assert_eq!((status, error_type(&body)), (StatusCode::NOT_FOUND, "index_not_found_exception"));
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_deletes_and_updates_in_order() {
    let api = api_with_documents().await;
    let lines = [
        r#"{"delete":{"_id":"2"}}"#,
        r#"{"delete":{"_id":"2"}}"#,
        r#"{"index":{"_id":"2"}}"#,
        r#"{"status":20}"#,
        r#"{"update":{"_id":"2","retry_on_conflict":3}}"#,
        r#"{"doc":{"level":"x"},"_source":true}"#,
        r#"{"update":{"_id":"2","_source":"status"}}"#,
        r#"{"doc":{"level":"y"}}"#,
        r#"{"update":{"_id":"3"}}"#,
        r#"{"doc":{"level":"y"}}"#,
        r#"{"update":{"_id":"3"}}"#,
        r#"{"doc":{"level":"y"},"doc_as_upsert":true}"#,
        r#"{"create":{"_id":"3"}}"#,
        r#"{"status":30}"#,
        r#"{"update":{"_id":"3"}}"#,
        r#"{"script":"x"}"#,
        r#"{"update":{"_id":"3"}}"#,
        r#"{"doc":{"status":"many"}}"#,
        r#"{"delete":{"_id":"3","if_seq_no":1,"if_primary_term":1}}"#,
        r#"{"delete":{"_id":"1","_index":"none"}}"#,
        r#"{"delete":{"_id":1}}"#,
    ];
    let (status, body) = api.bulk("/logs/_bulk", &lines.map(String::from)).await;
    assert_eq!((status, &body["errors"]), (StatusCode::OK, &json!(true)));
    let items: Vec<(String, String, u64)> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let (action, item) = item.as_object().unwrap().iter().next().unwrap();
            let what = item["result"].as_str().or(item["error"]["type"].as_str()).unwrap();
            (action.clone(), what.to_string(), item["status"].as_u64().unwrap())
        })
        .collect();
    let expected = [
        ("delete", "deleted", 200),
        ("delete", "not_found", 404),
        ("index", "created", 201),
        ("update", "updated", 200),
        ("update", "updated", 200),
        ("update", "document_missing_exception", 404),
        ("update", "created", 201),
        ("create", "version_conflict_engine_exception", 409),
        ("update", "illegal_argument_exception", 400),
        ("update", "document_parsing_exception", 400),
        ("delete", "version_conflict_engine_exception", 409),
        ("delete", "index_not_found_exception", 404),
        ("delete", "deleted", 200),
    ];
    assert_eq!(items, expected.map(|(action, what, status)| (action.into(), what.into(), status)));
    let get = |i: usize| plain(body["items"][i]["update"]["get"].clone());
    assert_eq!(get(3), json!({ "found": true, "_source": { "status": 20, "level": "x" } }));
    assert_eq!(get(4), json!({ "found": true, "_source": { "status": 20 } }));
    assert!(get(6).is_null());
    let deleted = json!({ "_index": "logs", "_id": "2", "result": "deleted", "status": 200 });
    assert_eq!(plain(body["items"][0]["delete"].clone()), deleted);

    let (_, body) = api.post("/logs/_mget", json!({ "ids": ["1", "2", "3"] })).await;
    let sources: Vec<&Value> = (0..3).map(|i| &body["docs"][i]["_source"]).collect();
    assert_eq!(sources, [&Value::Null, &json!({ "status": 20, "level": "y" }), &json!({ "level": "y" })]);
    assert_eq!(api.get("/logs/_count").await.1["count"], 2);

    // Deleting what is not there is no error, and updates can be asked for
    // their documents all at once.
    let lines = [r#"{"delete":{"_id":"9"}}"#, r#"{"update":{"_id":"3"}}"#, r#"{"doc":{}}"#];
    let (_, body) = api.bulk("/logs/_bulk?_source=true", &lines.map(String::from)).await;
    assert_eq!(body["errors"], false, "{body}");
    assert_eq!(body["items"][1]["update"]["get"]["_source"], json!({ "level": "y" }));

    // Documents stand where they were written last, not where it was tried.
    let update = |id: &str, n: u8| {
        [json!({ "update": { "_id": id } }), json!({ "doc": { "n": n }, "doc_as_upsert": true })]
    };
    for updates in [vec![("b", 0), ("a", 0)], vec![("a", 1), ("b", 1), ("a", 1)]] {
        let lines: Vec<String> =
            updates.into_iter().flat_map(|(id, n)| update(id, n)).map(|line| line.to_string()).collect();
        assert_eq!(api.bulk("/ordered/_bulk", &lines).await.1["errors"], false);
    }
    let (_, found) = api.get("/ordered/_search").await;
    let ids: Vec<&Value> = found["hits"]["hits"].as_array().unwrap().iter().map(|hit| &hit["_id"]).collect();
    assert_eq!(ids, ["a", "b"]);
}

/// The version, the sequence number and the reason of an answer.
fn told(body: &Value) -> (Option<u64>, Option<u64>, &str) {
    let reason = body["error"]["reason"].as_str().unwrap_or_default();
    (body["_version"].as_u64(), body["_seq_no"].as_u64(), reason)
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_tell_and_heed_versions() {
    let api = api_with_documents().await;
    let call = async |method: Method, path: &str, body: Value| {
        let (status, body, _) = api.call(method, path, body.to_string()).await;
        (status.as_u16(), body)
    };
    let doc = json!({ "status": 5 });
    let (status, body) = call(Method::PUT, "/logs/_doc/1?refresh=true", doc.clone()).await;
    let expected = json!({
        "_index": "logs", "_id": "1", "_version": 2, "result": "updated", "forced_refresh": true,
        "_shards": { "total": 2, "successful": 1, "failed": 0 }, "_seq_no": 2, "_primary_term": 1
    });
    assert_eq!((status, body), (200, expected));
    // Nothing to do, so nowhere done.
    let update = json!({ "doc": doc, "_source": true });
    let (_, body) = call(Method::POST, "/logs/_update/1?refresh=true", update).await;
    let expected = json!({
        "_index": "logs", "_id": "1", "_version": 2, "result": "noop",
        "_shards": { "total": 0, "successful": 0, "failed": 0 }, "_seq_no": 2, "_primary_term": 1,
        "get": { "_seq_no": 2, "_primary_term": 1, "found": true, "_source": { "status": 5 } }
    });
    assert_eq!(body, expected);

    let conflict = "[1]: version conflict, required seqNo [0], primary term [1]. current document has seqNo [2] \
                    and primary term [1]";
    for (method, path, body) in [
        (Method::PUT, "/logs/_doc/1", json!({})),
        (Method::DELETE, "/logs/_doc/1", json!({})),
        (Method::POST, "/logs/_update/1", json!({ "doc": {} })),
    ] {
        let path = format!("{path}?if_seq_no=0&if_primary_term=1");
        let (status, body) = call(method, &path, body).await;
        assert_eq!((status, told(&body)), (409, (None, None, conflict)), "{path}");
        assert_eq!((&body["error"]["index"], &body["error"]["shard"]), (&json!("logs"), &json!("0")));
    }
    let of_body = json!({ "doc": { "status": 6 }, "if_seq_no": 2, "if_primary_term": 1 });
    let (status, body) = call(Method::POST, "/logs/_update/1", of_body).await;
    assert_eq!((status, told(&body)), (200, (Some(3), Some(3), "")));

    let (status, body) = call(Method::PUT, "/logs/_doc/e?version=7&version_type=external", doc.clone()).await;
    assert_eq!((status, body["_version"].as_u64()), (201, Some(7)));
    let (status, body) = call(Method::PUT, "/logs/_doc/e?version=7&version_type=external", doc.clone()).await;
    let conflict = "[e]: version conflict, current version [7] is higher or equal to the one provided [7]";
    assert_eq!((status, told(&body).2), (409, conflict));
    let same = "/logs/_doc/e?version=7&version_type=external_gte";
    assert_eq!(call(Method::PUT, same, doc.clone()).await.0, 200);

    // Contradictions, of which there may be several.
    for (path, needle) in [
        (
            "/logs/_doc/1?version=3",
            "1: internal versioning can not be used for optimistic concurrency control",
        ),
        ("/logs/_doc/1?version_type=external", "illegal version value [-3] for version type [EXTERNAL]"),
        ("/logs/_doc/1?if_seq_no=3", "ifSeqNo is set, but primary term is [0]"),
        ("/logs/_doc/1?if_primary_term=3", "ifSeqNo is unassigned, but primary term is [3]"),
        ("/logs/_create/1?if_seq_no=3&if_primary_term=1", "create operations do not support compare and set"),
        ("/logs/_create/1?version=3", "create operations do not support explicit versions"),
        ("/logs/_doc/1?if_seq_no=x", "Failed to parse long parameter [if_seq_no] with value [x]"),
        ("/logs/_doc/1?if_seq_no=-1", "sequence numbers must be non negative. got [-1]."),
        ("/logs/_doc/1?version_type=other", "No version type match [other]"),
    ] {
        let (status, body) = call(Method::PUT, path, doc.clone()).await;
        assert_eq!(status, 400, "{path}");
        assert!(told(&body).2.contains(needle), "{path}: {body}");
    }
    // One in a bulk request is enough for none of it to be done.
    let lines = [
        r#"{"index":{"_id":"new"}}"#,
        r#"{"status":1}"#,
        r#"{"index":{"_id":"1","if_seq_no":4}}"#,
        r#"{"status":1}"#,
        r#"{"delete":{}}"#,
    ];
    let (status, body) = api.bulk("/logs/_bulk", &lines.map(String::from)).await;
    let reason = "Validation Failed: 1: ifSeqNo is set, but primary term is [0];2: id is missing;";
    assert_eq!((status, told(&body).2), (StatusCode::BAD_REQUEST, reason));
    assert_eq!(api.get("/logs/_doc/new").await.0, StatusCode::NOT_FOUND);
    let lines = [
        r#"{"index":{"_id":"1","if_seq_no":0,"if_primary_term":1}}"#,
        r#"{"status":1}"#,
        r#"{"index":{"_id":"e","version":9,"version_type":"external","routing":7}}"#,
        r#"{"status":1}"#,
    ];
    let (_, body) = api.bulk("/logs/_bulk?refresh=true", &lines.map(String::from)).await;
    let items = &body["items"];
    assert_eq!((&items[0]["index"]["status"], &items[1]["index"]["_version"]), (&json!(409), &json!(9)));
    assert_eq!(items[1]["index"]["forced_refresh"], true);
    assert_eq!(api.get("/logs/_doc/e").await.1["_routing"], "7");
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_heed_versions_and_stored_fields() {
    let api = Api::new();
    let mappings = json!({ "properties": {
        "name": { "type": "keyword", "store": true },
        "o": { "properties": { "n": { "type": "integer", "store": true } } },
        "other": { "type": "keyword" }
    } });
    api.put("/things", json!({ "mappings": mappings })).await;
    let doc = json!({ "name": ["a", 7], "o": [{ "n": 1 }, { "n": 2 }], "other": "x" });
    api.put("/things/_doc/1?routing=north", doc.clone()).await;
    let stored = json!({ "name": ["a", "7"], "o.n": [1, 2] });
    for (options, fields, source) in [
        ("stored_fields=name,o.n,other,none", stored.clone(), Value::Null),
        ("stored_fields=name,o.n,_source", stored, doc.clone()),
        ("stored_fields=name&_source=other", json!({ "name": ["a", "7"] }), json!({ "other": "x" })),
        ("stored_fields=_routing", Value::Null, Value::Null),
        ("version=1", Value::Null, doc.clone()),
    ] {
        let (status, body) = api.get(&format!("/things/_doc/1?{options}")).await;
        assert_eq!(
            (status, &body["fields"], &body["_source"]),
            (StatusCode::OK, &fields, &source),
            "{options}"
        );
        assert_eq!(body["_routing"], "north");
    }
    let conflict = "[1]: version conflict, current version [1] is different than the one provided [2]";
    for path in ["/things/_doc/1?version=2", "/things/_source/1?version=2&version_type=external"] {
        let (status, body) = api.get(path).await;
        assert_eq!((status, told(&body).2), (StatusCode::CONFLICT, conflict), "{path}");
    }
    assert_eq!(api.get("/things/_doc/2?version=2").await.0, StatusCode::NOT_FOUND);
    let docs = json!({ "docs": [
        { "_id": "1", "stored_fields": "name" },
        { "_id": "1", "stored_fields": ["o.n", "_source"] },
        { "_id": "1", "version": 2 },
        { "_id": "1", "_source": "other" },
        { "_id": "1" },
    ] });
    let (_, body) = api.post("/things/_mget?stored_fields=o.n", docs).await;
    let docs = &body["docs"];
    let fields: Vec<&Value> = (0..5).map(|i| &docs[i]["fields"]).collect();
    let numbers = json!({ "o.n": [1, 2] });
    assert_eq!(fields, [&json!({ "name": ["a", "7"] }), &numbers, &Value::Null, &numbers, &numbers]);
    let sources: Vec<&Value> = (0..5).map(|i| &docs[i]["_source"]).collect();
    let other = json!({ "other": "x" });
    assert_eq!(sources, [&Value::Null, &doc, &Value::Null, &other, &Value::Null]);
    assert_eq!(docs[2]["error"]["reason"], conflict);
}

#[tokio::test(flavor = "multi_thread")]
async fn routing_values_lead_to_documents() {
    let api = Api::new();
    let ask = async |method: Method, path: &str, body: Value| {
        let (status, body, _) = api.call(method, path, body.to_string()).await;
        (status.as_u16(), body)
    };
    // As if on another shard.
    api.put("/parts", json!({ "settings": { "number_of_shards": 5, "number_of_routing_shards": 5 } })).await;
    assert_eq!(ask(Method::PUT, "/parts/_doc/1?routing=5", json!({ "a": 1 })).await.0, 201);
    for (query, expected) in [("", 404), ("?routing=5", 200), ("?routing=", 404)] {
        for path in ["/parts/_doc/1", "/parts/_source/1"] {
            assert_eq!(
                ask(Method::GET, &format!("{path}{query}"), json!({})).await.0,
                expected,
                "{path}{query}"
            );
        }
        let update = json!({ "doc": { "a": 2 } });
        assert_eq!(
            ask(Method::POST, &format!("/parts/_update/1{query}"), update).await.0,
            expected,
            "{query}"
        );
    }
    let docs = json!({ "docs": [{ "_id": "1" }, { "_id": "1", "routing": 5 }] });
    let (_, body) = ask(Method::POST, "/parts/_mget", docs).await;
    assert_eq!((&body["docs"][0]["found"], &body["docs"][1]["found"]), (&json!(false), &json!(true)));
    let (status, body) = ask(Method::DELETE, "/parts/_doc/1", json!({})).await;
    assert_eq!((status, &body["result"]), (404, &json!("not_found")));
    assert_eq!(ask(Method::DELETE, "/parts/_doc/1?routing=5", json!({})).await.0, 200);

    api.put("/kept", json!({ "mappings": { "_routing": { "required": true } } })).await;
    for (method, path) in [
        (Method::PUT, "/kept/_doc/1"),
        (Method::POST, "/kept/_update/1"),
        (Method::DELETE, "/kept/_doc/1"),
        (Method::GET, "/kept/_doc/1"),
        (Method::GET, "/kept/_source/1"),
    ] {
        let (status, body) = ask(method, path, json!({ "doc": {} })).await;
        assert_eq!((status, error_type(&body)), (400, "routing_missing_exception"), "{path}");
        assert_eq!(body["error"]["reason"], "routing is required for [kept]/[1]");
    }
    let lines = [
        r#"{"index":{"_id":"1"}}"#,
        r#"{"a":1}"#,
        r#"{"index":{"_id":"2","routing":"r","op_type":"create"}}"#,
        r#"{"a":1}"#,
    ];
    let (_, body) = api.bulk("/kept/_bulk", &lines.map(String::from)).await;
    assert_eq!(body["items"][0]["index"]["error"]["type"], "routing_missing_exception");
    assert_eq!(body["items"][1]["create"]["result"], "created");
    let (_, body) = ask(Method::POST, "/kept/_mget", json!({ "ids": ["2"] })).await;
    assert_eq!(body["docs"][0]["error"]["type"], "routing_missing_exception");
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_and_names_have_limits() {
    let api = Api::new();
    let put = async |path: &str, body: Value| {
        let (status, body) = api.put(path, body).await;
        (status.as_u16(), body["error"]["reason"].as_str().unwrap_or_default().to_string())
    };
    api.put("/lists", json!({ "settings": { "index.mapping.array_objects.limit": 2 } })).await;
    for (document, expected) in [
        (json!({ "a": [{ "x": 1 }, { "x": 2 }] }), 201),
        (json!({ "a": [{ "x": 1 }, { "x": 2 }, { "x": 3 }] }), 400),
        (json!({ "a": [{ "x": 1 }, { "x": 2 }], "b": [{}] }), 400),
        (json!({ "c": [[{ "x": 1 }], [{ "x": 1 }, { "x": 1 }]] }), 400),
        (json!({ "d": [{ "y": [{ "z": 1 }] }, { "x": 1 }] }), 400),
        (json!({ "e": { "b": { "c": 1 } }, "f": { "e": 1 }, "g": { "g": 1 } }), 201),
    ] {
        let (status, reason) = put("/lists/_doc/1", document.clone()).await;
        assert_eq!(status == 400, expected == 400, "{document}: {reason}");
        assert_eq!(status == 400, reason.contains("allowed limit of [2]"), "{reason}");
    }
    // What was refused has left nothing in the mapping.
    let (_, body) = api.get("/lists/_mapping").await;
    let fields: Vec<&String> = body["lists"]["mappings"]["properties"].as_object().unwrap().keys().collect();
    assert_eq!(fields, ["a", "e", "f", "g"]);

    let short = json!({ "index.mapping.field_name_length.limit": 10 });
    api.put("/names", json!({ "settings": short })).await;
    let too_long = "Field name [0123456789x] is longer than the limit of [10] characters";
    assert_eq!(put("/names/_doc/1", json!({ "a": { "0123456789x": 1 } })).await, (400, too_long.into()));
    assert_eq!(put("/names/_doc/1", json!({ "0123456789x": null, "éééééééééé": 1 })).await.0, 201);
    let mapping = json!({ "properties": { "a": { "type": "text", "fields": { "0123456789x": { "type": "keyword" } } } } });
    let expected = format!("Failed to parse mapping: {too_long}");
    assert_eq!(put("/names/_mapping", mapping.clone()).await, (400, expected.clone()));
    assert_eq!(put("/more", json!({ "settings": short, "mappings": mapping })).await, (400, expected));

    let mut lenient = short;
    lenient["index.mapping.field_name_length.ignore_dynamic_beyond_limit"] = json!(true);
    api.put("/some", json!({ "settings": lenient })).await;
    let document = json!({ "a": { "0123456789x": [1, 2], "b": 1 }, "0123456789y": { "c": 1 } });
    assert_eq!(put("/some/_doc/1", document.clone()).await.0, 201);
    let (_, body) = api.get("/some/_doc/1?stored_fields=_ignored&_source=true").await;
    assert_eq!((&body["_ignored"], &body["_source"]), (&json!(["0123456789y", "a.0123456789x"]), &document));
    assert!(api.get("/some/_doc/1").await.1["_ignored"].is_null());
    let (_, body) = api.get("/some/_mapping").await;
    let expected = json!({ "a": { "properties": { "b": { "type": "long" } } } });
    assert_eq!(body["some"]["mappings"]["properties"], expected);
}

/// Naming one document over and over, or many different things to do, costs a
/// few bytes. What it leads to is bounded.
#[tokio::test(flavor = "multi_thread")]
async fn reading_many_documents_is_bounded() {
    let api = api_with_documents().await;
    let big = json!({ "level": "x", "note": "x".repeat(3 << 20) });
    assert_eq!(api.put("/logs/_doc/big", big).await.0, StatusCode::CREATED);
    let refused = |(status, body): (StatusCode, Value), needle: &str| {
        assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "illegal_argument_exception"));
        assert!(body["error"]["reason"].as_str().unwrap().contains(needle), "{needle}: {body}");
    };
    refused(api.post("/logs/_mget", json!({ "ids": vec!["big"; 50] })).await, "at most 128 MiB");
    let (status, body) = api.post("/logs/_mget?_source=level", json!({ "ids": vec!["big"; 50] })).await;
    assert_eq!((status, &body["docs"][49]["_source"]), (StatusCode::OK, &json!({ "level": "x" })));

    let docs = |n: usize| -> Value {
        let doc = |i| json!({ "_id": "1", "_source": [format!("field{i}"), "level"] });
        json!({ "docs": (0..n).map(doc).collect::<Vec<_>>() })
    };
    refused(api.post("/logs/_mget", docs(101)).await, "different combinations");
    let (status, body) = api.post("/logs/_mget", docs(100)).await;
    assert_eq!((status, &body["docs"][99]["_source"]), (StatusCode::OK, &json!({ "level": "info" })));

    refused(api.post("/_mget", json!({ "docs": vec![json!({}); 10_001] })).await, "at most 10000");
    let long = format!("{{{}}}", " ".repeat(16 << 20));
    let (status, body) = text(&api, Method::POST, "/_mget", &long).await;
    refused((StatusCode::from_u16(status).unwrap(), serde_json::from_str(&body).unwrap()), "16 MiB");
}

/// Elasticsearch refuses these as a whole, rather than document by document.
#[tokio::test(flavor = "multi_thread")]
async fn former_options_of_bulk_actions_are_refused() {
    let api = api_with_documents().await;
    for option in ["_version", "_version_type", "_routing", "_if_seq_no", "_if_primary_term"] {
        for action in ["update", "delete"] {
            let line = json!({ action: { "_id": "1", option: 1 } }).to_string();
            let (status, body) = api.bulk("/logs/_bulk", &[line, r#"{"doc":{}}"#.into()]).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{action} {option}: {body}");
            let reason = body["error"]["reason"].as_str().unwrap();
            assert!(reason.contains(&format!("unknown parameter [{option}]")), "{reason}");
        }
    }
    assert_eq!(api.get("/logs/_doc/1").await.0, StatusCode::OK);
}

#[tokio::test]
async fn texts_are_analyzed() {
    let api = Api::new();
    let words = |body: &Value| -> Vec<String> {
        let tokens = body["tokens"].as_array().unwrap_or_else(|| panic!("{body}"));
        tokens.iter().map(|token| token["token"].as_str().unwrap().to_string()).collect()
    };
    // Offsets count what JavaScript and Java call characters.
    let (status, body) = api.post("/_analyze", json!({ "text": "😀 Two" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "tokens": [
            { "token": "😀", "start_offset": 0, "end_offset": 2, "type": "<EMOJI>", "position": 0 },
            { "token": "two", "start_offset": 3, "end_offset": 6, "type": "<ALPHANUM>", "position": 1 },
        ] })
    );
    let body = json!({
        "tokenizer": "keyword", "char_filter": ["html_strip"], "text": ["<b>Hot</b>", "Water"],
        "filter": ["lowercase", { "type": "edge_ngram", "min_gram": 3, "max_gram": 3 }],
    });
    let (_, body, _) = api.call(Method::GET, "/_analyze", body.to_string()).await;
    assert_eq!(words(&body), ["hot", "wat"]);

    // What an index defines, and what its fields use.
    let (status, body) = api
        .put(
            "/parts",
            json!({
                "settings": {
                    "index.analyze.max_token_count": 3,
                    "analysis": {
                        "normalizer": { "plain": { "type": "custom", "filter": ["lowercase"] } },
                        "analyzer": {
                            "codes": { "tokenizer": "whitespace", "filter": ["uppercase"], "position_increment_gap": 9 },
                        },
                    },
                },
                "mappings": { "properties": {
                    "code": { "type": "text", "analyzer": "codes", "fields": { "raw": { "type": "keyword", "normalizer": "plain" } } },
                    "count": { "type": "long" },
                    "typed": { "type": "search_as_you_type", "analyzer": "codes" },
                } },
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (request, expected) in [
        (json!({ "analyzer": "codes", "text": "a-1 b" }), vec!["A-1", "B"]),
        (json!({ "field": "typed", "text": "a-1 b" }), vec!["A-1", "B"]),
        (json!({ "field": "typed._2gram", "text": "a-1 b c" }), vec!["A-1 B", "B C"]),
        (json!({ "field": "typed._3gram", "text": "a-1 b c" }), vec!["A-1 B C"]),
        (json!({ "field": "typed._index_prefix", "text": "a" }), vec!["A", "A ", "A  "]),
        (json!({ "field": "typed._4gram", "text": "a-1" }), vec!["a", "1"]),
        (json!({ "field": "code", "text": "a-1 b" }), vec!["A-1", "B"]),
        (json!({ "field": "code.raw", "text": "A-1 B" }), vec!["a-1 b"]),
        (json!({ "normalizer": "plain", "text": "A-1 B" }), vec!["a-1 b"]),
        (json!({ "field": "unknown", "text": "A-1" }), vec!["a", "1"]),
    ] {
        let (_, body) = api.post("/parts/_analyze", request.clone()).await;
        assert_eq!(words(&body), expected, "{request}");
    }
    let (_, body) = api.post("/parts/_analyze", json!({ "analyzer": "codes", "text": ["a", "b"] })).await;
    assert_eq!(body["tokens"][1]["position"], 10);

    // The index under another name.
    let alias = json!({ "actions": [{ "add": { "index": "parts", "alias": "stock" } }] });
    assert_eq!(api.post("/_aliases", alias).await.0, StatusCode::OK);
    let (_, body) = api.post("/stock/_analyze", json!({ "analyzer": "codes", "text": "a-1" })).await;
    assert_eq!(words(&body), ["A-1"]);
    // Parts of words are looked for in the form that analyzers store.
    let documents = [r#"{"index":{"_id":"1"}}"#.to_string(), r#"{"code":"valve-12"}"#.to_string()];
    assert_eq!(api.bulk("/parts/_bulk?refresh=true", &documents).await.0, StatusCode::OK);
    let (_, body) = api.post("/parts/_search", json!({ "query": { "prefix": { "code": "Val" } } })).await;
    assert_eq!(body["hits"]["total"]["value"], 1, "{body}");
    assert_eq!(api.post("/parts/_close", json!({})).await.0, StatusCode::OK);
    let (status, body) = api.post("/parts/_analyze", json!({ "text": "a" })).await;
    assert_eq!((status, error_type(&body)), (StatusCode::BAD_REQUEST, "index_closed_exception"));
    // Its analyzers may change now, but only to some that work.
    let analyzers = |kind: &str| json!({ "analysis": { "analyzer": { "other": { "type": kind } } } });
    let (status, body) = api.put("/parts/_settings", analyzers("nope")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["reason"], "Unknown analyzer type [nope] for [other]");
    assert_eq!(api.put("/parts/_settings", analyzers("simple")).await.0, StatusCode::OK);

    // Each step, with only the details that are wanted.
    let (_, body) = api
        .post(
            "/_analyze",
            json!({ "tokenizer": "standard", "filter": ["porter_stem"], "text": "pipes", "explain": true, "attributes": "keyword" }),
        )
        .await;
    let token = |text: &str| json!({ "token": text, "start_offset": 0, "end_offset": 5, "type": "<ALPHANUM>", "position": 0 });
    let mut stemmed = token("pipe");
    stemmed["keyword"] = json!(false);
    assert_eq!(
        body,
        json!({ "detail": {
            "custom_analyzer": true,
            "charfilters": [],
            "tokenizer": { "name": "standard", "tokens": [token("pipes")] },
            "tokenfilters": [{ "name": "porter_stem", "tokens": [stemmed] }],
        } })
    );
    let (_, body) =
        api.post("/_analyze", json!({ "analyzer": "simple", "text": "a", "explain": true })).await;
    assert_eq!(body["detail"]["analyzer"]["name"], "simple");
    assert_eq!(body["detail"]["analyzer"]["tokens"][0]["bytes"], "[61]");
}

#[tokio::test]
async fn mistakes_in_analyze_requests_are_explained() {
    let api = Api::new();
    let (status, _) = api
        .put(
            "/parts",
            json!({
                "settings": { "index": { "analyze": { "max_token_count": 3 } } },
                "mappings": { "properties": { "count": { "type": "long" } } },
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    for (path, body, kind, reason) in [
        ("/_analyze", "", "parse_exception", "request body or source parameter is required"),
        ("/_analyze", "{}", "action_request_validation_exception", "Validation Failed: 1: text is missing;"),
        (
            "/_analyze",
            r#"{"text": "a", "colour": 1}"#,
            "x_content_parse_exception",
            "[1:15] [analyze_request] unknown field [colour]",
        ),
        (
            "/_analyze",
            r#"{"text": "a", "analyzer": "nope"}"#,
            "illegal_argument_exception",
            "failed to find global analyzer [nope]",
        ),
        (
            "/_analyze",
            r#"{"text": "a", "filter": ["nope"]}"#,
            "illegal_argument_exception",
            "failed to find global filter under [nope]",
        ),
        (
            "/_analyze",
            r#"{"text": "a", "tokenizer": "thai"}"#,
            "illegal_argument_exception",
            "tokenizer [thai]: type [thai] is not supported: it takes a dictionary of Thai words",
        ),
        (
            "/parts/_analyze",
            r#"{"text": "a", "field": "count"}"#,
            "illegal_argument_exception",
            "Can't process field [count], Analysis requests are only supported on tokenized fields",
        ),
        (
            "/parts/_analyze",
            r#"{"text": "a b c d"}"#,
            "status_exception",
            "The number of tokens produced by calling _analyze has exceeded the allowed maximum of [3]. This limit can be set by changing the [index.analyze.max_token_count] index level setting.",
        ),
    ] {
        let (status, answer, _) = api.call(Method::POST, path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!((error_type(&answer), answer["error"]["reason"].as_str().unwrap()), (kind, reason));
    }
    assert_eq!(api.post("/missing/_analyze", json!({ "text": "a" })).await.0, StatusCode::NOT_FOUND);

    // An index with parts that cannot work is not created.
    for (analysis, reason) in [
        (json!({ "filter": { "f": { "type": "nope" } } }), "Unknown filter type [nope] for [f]"),
        (
            json!({ "analyzer": { "a": { "tokenizer": "nope" } } }),
            "Custom Analyzer [a] failed to find tokenizer under name [nope]",
        ),
    ] {
        let (status, answer) = api.put("/broken", json!({ "settings": { "analysis": analysis } })).await;
        assert_eq!((status, answer["error"]["reason"].as_str().unwrap()), (StatusCode::BAD_REQUEST, reason));
    }
}
