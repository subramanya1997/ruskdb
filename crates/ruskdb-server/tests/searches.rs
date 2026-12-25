//! Searching through the REST API, beyond single searches.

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
        config.ingest.commit_interval = Duration::from_millis(5);
        config.ingest.writer_threads = 1;
        config.ingest.writer_memory_bytes = 32 << 20;
        config.ingest.compaction = None;
        config.search.manifest_staleness = Duration::ZERO;
        config.result_cache_bytes = 1 << 20;
        Self { router: api::router(Node::open(config).unwrap()), _scratch: scratch }
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let method: Method = method.parse().unwrap();
        let body = match body {
            Value::Null => String::new(),
            Value::String(lines) => lines,
            body => body.to_string(),
        };
        let request = Request::builder().method(method).uri(path).body(Body::from(body)).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Calls what has to succeed.
    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    /// The status and reason of an error.
    async fn refused(&self, method: &str, path: &str, body: Value) -> (u16, String) {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status >= 400, "{method} {path}: {status} {answer}");
        (status, answer["error"]["reason"].as_str().unwrap_or_default().to_string())
    }

    /// Creates an index and fills it, with ids that count from 0.
    async fn fill(&self, index: &str, properties: Value, documents: &[Value]) {
        let mapping = json!({ "mappings": { "properties": properties } });
        self.ok("PUT", &format!("/{index}"), mapping).await;
        let lines: Vec<String> = documents
            .iter()
            .enumerate()
            .map(|(id, document)| format!("{}\n{document}\n", json!({ "index": { "_id": id.to_string() } })))
            .collect();
        self.ok("POST", &format!("/{index}/_bulk"), Value::String(lines.concat())).await;
    }
}

fn ids(answer: &Value) -> Vec<&str> {
    let hits = answer["hits"]["hits"].as_array().unwrap();
    hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn scrolls_and_points_in_time() {
    let api = Api::new();
    let numbers: Vec<Value> = (0..5).map(|n| json!({ "n": 10 - n })).collect();
    api.fill("a", json!({ "n": { "type": "long" } }), &numbers).await;

    let first = api.ok("POST", "/a/_search?scroll=1m&size=2&sort=n&rest_total_hits_as_int", json!({})).await;
    assert_eq!((ids(&first), &first["hits"]["total"]), (vec!["4", "3"], &json!(5)));
    assert_eq!(first["hits"]["hits"][0]["sort"], json!([6]));
    let body = json!({ "scroll": "1m", "scroll_id": first["_scroll_id"] });
    let second = api.ok("POST", "/_search/scroll", body).await;
    assert_eq!((ids(&second), &second["hits"]["total"]["value"]), (vec!["2", "1"], &json!(5)));
    let id = second["_scroll_id"].as_str().unwrap();
    let third = api
        .ok("GET", &format!("/_search/scroll/{id}?scroll=1m&rest_total_hits_as_int=true"), Value::Null)
        .await;
    assert_eq!((ids(&third), &third["hits"]["total"]), (vec!["0"], &json!(5)));
    let cleared = json!({ "scroll_id": [third["_scroll_id"]] });
    let answer = api.ok("DELETE", "/_search/scroll", cleared.clone()).await;
    assert_eq!(answer, json!({ "succeeded": true, "num_freed": 1 }));
    assert_eq!(api.call("DELETE", "/_search/scroll", cleared).await.0, 404);
    assert_eq!(api.call("GET", &format!("/_search/scroll?scroll_id={id}"), Value::Null).await.0, 404);
    api.ok("POST", "/a/_search?scroll=1m", json!({})).await;
    let answer = api.ok("DELETE", "/_search/scroll/_all", Value::Null).await;
    assert_eq!(answer["num_freed"], 1);

    let pit = api.ok("POST", "/a/_pit?keep_alive=1m", Value::Null).await["id"].clone();
    let body = json!({ "pit": { "id": pit }, "sort": "n", "size": 1 });
    let one = api.ok("POST", "/_search", body.clone()).await;
    assert_eq!((ids(&one), &one["hits"]["hits"][0]["sort"]), (vec!["4"], &json!([6, 4])));
    // A point in time has indexes of its own.
    let (status, reason) = api.refused("POST", "/a/_search?routing=x", body.clone()).await;
    assert!(status == 400 && reason.contains("[indices]") && reason.contains("[routing]"), "{reason}");
    let lines = format!("{}\n{body}\n{}\n{body}\n", json!({}), json!({ "index": "a" }));
    let answers = api.ok("POST", "/_msearch", Value::String(lines)).await;
    assert_eq!(ids(&answers["responses"][0]), ["4"]);
    assert_eq!(answers["responses"][1]["status"], 400);
    assert_eq!(api.ok("DELETE", "/_pit", json!({ "id": pit })).await["num_freed"], 1);
    assert_eq!(api.refused("POST", "/_search", body).await.0, 404);

    // Indexes that can have nothing for a filter are left out.
    api.fill("b", json!({ "n": { "type": "long" } }), &[json!({ "n": 100 })]).await;
    let filter = json!({ "index_filter": { "range": { "n": { "gte": 50 } } } });
    let opened = api.ok("POST", "/a,b/_pit?keep_alive=1m", filter).await;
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
        let (status, found) = api.refused(method, path, body).await;
        assert!(status == 400 && found.contains(reason), "{method} {path}: {found}");
    }
}
