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
    // Each page is a search of the index.
    let stats = api.ok("GET", "/a/_stats", Value::Null).await;
    assert_eq!(stats["indices"]["a"]["total"]["search"]["query_total"], 3);
    // An id that somebody has changed is none.
    let changed = id.replace(&id[id.len() - 9..], &"A".repeat(9));
    let body = json!({ "scroll": "1m", "scroll_id": changed });
    assert_eq!(api.refused("POST", "/_search/scroll", body).await.0, 400);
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

#[tokio::test(flavor = "multi_thread")]
async fn queries_are_looked_at_without_running_them() {
    let api = Api::new();
    let properties = json!({ "t": { "type": "text" }, "n": { "type": "long" } });
    api.fill("a", properties, &[json!({ "t": "quick fox", "n": 1 }), json!({ "t": "dog" })]).await;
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
    assert_eq!(api.refused("POST", "/a/_validate/query", json!({})).await.0, 400);
    assert_eq!(api.refused("POST", "/none/_validate/query", wrong.clone()).await.0, 404);

    let fox = query(json!({ "match": { "t": "fox" } }));
    let answer = api.ok("POST", "/a/_explain/0", fox.clone()).await;
    let score = api.ok("POST", "/a/_search", fox.clone()).await["hits"]["max_score"].as_f64().unwrap();
    let explained = answer["explanation"]["value"].as_f64().unwrap();
    assert!(answer["matched"] == true && (explained - score).abs() < 1e-6, "{answer}");
    assert!(answer["explanation"]["description"].as_str().unwrap().contains("t:fox"), "{answer}");
    assert_eq!(answer.get("get"), None);
    let answer = api.ok("GET", "/a/_explain/0?q=fox&df=t&_source=n", Value::Null).await;
    assert_eq!(answer["get"]["_source"], json!({ "n": 1 }));
    let answer = api.ok("POST", "/a/_explain/1", fox.clone()).await;
    assert_eq!((&answer["matched"], &answer["explanation"]["value"]), (&json!(false), &json!(0.0)));
    let (status, answer) = api.call("POST", "/a/_explain/2", fox.clone()).await;
    assert_eq!((status, answer), (404, json!({ "_index": "a", "_id": "2", "matched": false })));
    assert_eq!(api.refused("POST", "/a/_explain/0", json!({})).await.0, 400);
    assert_eq!(api.refused("POST", "/a*/_explain/0", fox).await.0, 404);
    let (status, answer) = api.call("POST", "/a/_explain/0", wrong).await;
    assert_eq!((status, &answer["error"]["type"]), (400, &json!("query_shard_exception")));
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_and_what_can_be_done_with_them() {
    let api = Api::new();
    let properties = json!({
        "t": { "type": "text", "fields": { "raw": { "type": "keyword", "ignore_above": 3 } } },
        "o": { "properties": { "n": { "type": "long" }, "none": { "type": "date" } } }
    });
    api.fill("a", properties, &[json!({ "t": "quick" }), json!({ "o": { "n": 5 } })]).await;
    api.fill("b", json!({ "t": { "type": "keyword" } }), &[json!({ "t": "x" })]).await;
    let names =
        |answer: &Value| -> Vec<String> { answer["fields"].as_object().unwrap().keys().cloned().collect() };

    let answer = api.ok("GET", "/_field_caps?fields=t", Value::Null).await;
    assert_eq!(answer["indices"], json!(["a", "b"]));
    assert_eq!(answer["fields"]["t"]["text"]["aggregatable"], false);
    assert_eq!(answer["fields"]["t"]["keyword"]["indices"], json!(["b"]));
    let answer = api.ok("POST", "/a/_field_caps?filters=-metadata", json!({ "fields": "*" })).await;
    assert_eq!(names(&answer), ["o", "o.n", "o.none", "t", "t.raw"]);
    let filled = "/a/_field_caps?fields=*&filters=-metadata&include_empty_fields=false";
    assert_eq!(names(&api.ok("GET", filled, Value::Null).await), ["o", "o.n", "t"]);
    let filter = |from: Value| json!({ "index_filter": { "range": { "o.n": { "gte": from } } } });
    let of = |from: Value| api.ok("POST", "/a,b/_field_caps?fields=t", filter(from));
    assert_eq!(of(json!(5)).await["indices"], json!(["a"]));
    assert_eq!(of(json!(6)).await, json!({ "indices": [], "fields": {} }));
    for (path, body) in [
        ("/a/_field_caps", Value::Null),
        ("/a/_field_caps?fields=t", json!({ "fields": ["t"] })),
        ("/a/_field_caps?fields=t&filters=other", Value::Null),
        ("/a/_field_caps?fields=t", json!({ "index_filter": { "none": {} } })),
        ("/a/_field_caps?fields=t", json!({ "runtime_mappings": { "r": { "type": "long" } } })),
    ] {
        assert_eq!(api.refused("POST", path, body).await.0, 400, "{path}");
    }
}
