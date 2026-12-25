//! Deleting, updating and copying what a query finds, through the REST API.

use std::collections::BTreeSet;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request};
use ruskdb_server::{Node, NodeConfig, api};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A node on a bucket that others may share.
struct Api {
    router: Router,
    _node: Node,
    _scratch: tempfile::TempDir,
}

fn node_on(bucket: &str) -> Api {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::new(bucket);
    config.ingest.data_dir = scratch.path().into();
    config.ingest.commit_interval = Duration::from_millis(5);
    config.ingest.writer_threads = 1;
    config.ingest.writer_memory_bytes = 32 << 20;
    config.search.manifest_staleness = Duration::ZERO;
    let node = Node::open(config).unwrap();
    Api { router: api::router(node.clone()), _node: node, _scratch: scratch }
}

impl Api {
    fn new() -> Self {
        node_on("memory://")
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

    /// Fills an index with documents whose id and `n` count from 0, in
    /// several splits.
    async fn fill(&self, index: &str, documents: usize) {
        let ids: Vec<usize> = (0..documents).collect();
        for part in ids.chunks(documents.div_ceil(3).max(1)) {
            let line = |n: &usize| {
                format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n},\"even\":{}}}\n", n % 2 == 0)
            };
            let lines: String = part.iter().map(line).collect();
            let answer = self.ok("POST", &format!("/{index}/_bulk"), Value::String(lines)).await;
            assert_eq!(answer["errors"], false);
        }
    }

    async fn count(&self, index: &str, query: Value) -> u64 {
        let answer = self.ok("POST", &format!("/{index}/_count"), json!({ "query": query })).await;
        answer["count"].as_u64().unwrap()
    }
}

fn all() -> Value {
    json!({ "query": { "match_all": {} } })
}

/// The named counters of an answer.
fn counted<const N: usize>(answer: &Value, names: [&str; N]) -> [u64; N] {
    names.map(|name| answer[name].as_u64().unwrap_or_else(|| panic!("no {name} in {answer}")))
}

#[tokio::test(flavor = "multi_thread")]
async fn deletes_and_updates_what_a_query_finds() {
    let api = Api::new();
    api.fill("a", 100).await;
    let even = json!({ "query": { "term": { "even": true } } });
    let answer = api.ok("POST", "/a/_delete_by_query?scroll_size=7", even.clone()).await;
    assert_eq!(counted(&answer, ["total", "deleted", "version_conflicts"]), [50, 50, 0]);
    assert_eq!((&answer["failures"], &answer["requests_per_second"]), (&json!([]), &json!(-1.0)));
    assert_eq!(
        (api.count("a", all()["query"].clone()).await, api.count("a", even["query"].clone()).await),
        (50, 0)
    );

    // A field that the mapping has only now.
    let mapping =
        json!({ "properties": { "n": { "type": "long", "fields": { "k": { "type": "keyword" } } } } });
    api.ok("PUT", "/a/_mapping", mapping).await;
    let seven = json!({ "term": { "n.k": "7" } });
    assert_eq!(api.count("a", seven.clone()).await, 0);
    let answer = api.ok("POST", "/a/_update_by_query?slices=3&scroll_size=4", Value::Null).await;
    assert_eq!(counted(&answer, ["total", "updated", "deleted"]), [50, 50, 0]);
    let slices = answer["slices"].as_array().unwrap();
    assert_eq!(slices.iter().map(|slice| slice["updated"].as_u64().unwrap()).sum::<u64>(), 50);
    assert_eq!(api.count("a", seven).await, 1);
    assert_eq!(api.ok("GET", "/a/_doc/7", Value::Null).await["_version"], 2);

    // The others stay for each time there is a limit.
    for (url, deleted) in [("max_docs=3", 3), ("max_docs=5&slices=2&scroll_size=1", 5)] {
        let answer = api.ok("POST", &format!("/a/_delete_by_query?{url}"), all()).await;
        assert_eq!(counted(&answer, ["total", "deleted"]), [deleted, deleted]);
    }
    assert_eq!(api.count("a", all()["query"].clone()).await, 42);
    // Slices that are asked for one by one stay the same while the index
    // changes.
    for id in 0..3 {
        let slice = json!({ "slice": { "id": id, "max": 3 }, "query": { "match_all": {} } });
        api.ok("POST", "/a/_delete_by_query", slice).await;
    }
    assert_eq!(api.count("a", all()["query"].clone()).await, 0);

    // Only what an alias shows.
    api.fill("b", 10).await;
    let alias = json!({ "actions": [{ "add": { "index": "b", "alias": "few", "filter": { "range": { "n": { "lt": 3 } } } } }] });
    api.ok("POST", "/_aliases", alias).await;
    assert_eq!(api.ok("POST", "/few/_delete_by_query", all()).await["deleted"], 3);
    api.ok("PUT", "/b/_settings", json!({ "index.blocks.write": true })).await;
    let (status, answer) = api.call("POST", "/b/_delete_by_query", all()).await;
    assert_eq!((status, answer["failures"].as_array().unwrap().len()), (403, 7));
    assert_eq!(api.refused("POST", "/none/_delete_by_query", all()).await.0, 404);
    let nothing = api.ok("POST", "/none*/_update_by_query", Value::Null).await;
    assert_eq!(counted(&nothing, ["total", "batches"]), [0, 0]);
}

/// Another node changes documents all the time while they are being updated
/// and deleted. Whoever changes a document last has the last word, and
/// nobody's change is lost.
#[tokio::test(flavor = "multi_thread")]
async fn never_overwrites_what_has_changed_meanwhile() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (one, other) = (node_on(&bucket), node_on(&bucket));
    one.fill("a", 3000).await;
    let changes = async {
        let mut changed = BTreeSet::new();
        for round in 0..10 {
            let ids: Vec<usize> = (0..20).map(|n| (n * 149 + round * 37) % 3000).collect();
            let line =
                |id: &usize| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{{\"n\":{id},\"mine\":true}}\n");
            let lines: String = ids.iter().map(line).collect();
            assert_eq!(other.ok("POST", "/a/_bulk", Value::String(lines)).await["errors"], false);
            changed.extend(ids);
        }
        changed
    };
    let updates = async {
        let mut done = Vec::new();
        for slices in [1, 3] {
            let path = format!("/a/_update_by_query?conflicts=proceed&scroll_size=100&slices={slices}");
            done.push(one.ok("POST", &path, Value::Null).await);
        }
        done
    };
    let (changed, done) = tokio::join!(changes, updates);
    for answer in &done {
        let [total, updated, conflicts] = counted(answer, ["total", "updated", "version_conflicts"]);
        assert_eq!((total, updated + conflicts), (3000, 3000), "{answer}");
    }
    let mine = json!({ "term": { "mine": true } });
    assert_eq!(one.count("a", mine.clone()).await, changed.len() as u64);
    assert_eq!(one.count("a", all()["query"].clone()).await, 3000);

    // What is written again while everything is deleted stays.
    let again = async {
        for id in 0..40 {
            other.ok("PUT", &format!("/a/_doc/{}", id * 70), json!({ "again": true })).await;
        }
    };
    let query = json!({ "query": { "bool": { "must_not": { "term": { "again": true } } } } });
    let (deleted, ()) =
        tokio::join!(one.ok("POST", "/a/_delete_by_query?conflicts=proceed&scroll_size=50", query), again);
    assert_eq!(one.count("a", json!({ "term": { "again": true } })).await, 40, "{deleted}");
    assert_eq!(one.count("a", all()["query"].clone()).await, 40);
}
