//! A node to send requests to. Not every test needs all of this.
#![allow(dead_code)]

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request};
use ruskdb_server::{Node, NodeConfig, api};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A node on a bucket that others may share.
pub struct Api {
    pub router: Router,
    pub node: Node,
    _scratch: tempfile::TempDir,
}

pub fn node_on(bucket: &str, change: impl FnOnce(&mut NodeConfig)) -> Api {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::new(bucket);
    config.ingest.data_dir = scratch.path().into();
    config.ingest.commit_interval = Duration::from_millis(5);
    config.ingest.writer_threads = 1;
    config.ingest.writer_memory_bytes = 32 << 20;
    config.ingest.compaction = None;
    config.search.manifest_staleness = Duration::ZERO;
    config.result_cache_bytes = 1 << 20;
    change(&mut config);
    let node = Node::open(config).unwrap();
    Api { router: api::router(node.clone()), node, _scratch: scratch }
}

impl Api {
    pub fn new() -> Self {
        node_on("memory://", |_| {})
    }

    pub async fn text(&self, method: &str, path: &str, body: impl Into<String>) -> (u16, String) {
        let method: Method = method.parse().unwrap();
        let request = Request::builder().method(method).uri(path).body(Body::from(body.into())).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// What a request is warned of.
    pub async fn warnings(
        &self,
        method: &str,
        path: &str,
        body: Value,
        headers: &[(&str, &str)],
    ) -> Vec<String> {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        assert!(response.status().is_success(), "{method} {path}: {response:?}");
        let told = response.headers().get_all("warning").iter();
        told.map(|told| told.to_str().unwrap().split_once(" \"").unwrap().1.trim_end_matches('"').into())
            .collect()
    }

    pub async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = if body.is_null() { String::new() } else { body.to_string() };
        let (status, text) = self.text(method, path, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// Calls what has to succeed.
    pub async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    pub async fn get(&self, path: &str) -> Value {
        self.ok("GET", path, Value::Null).await
    }

    /// The status, type and reason of an error.
    pub async fn refused(&self, method: &str, path: &str, body: Value) -> (u16, String, String) {
        let (status, answer) = self.call(method, path, body).await;
        let part = |name: &str| answer["error"][name].as_str().unwrap_or_default().to_string();
        assert!(status >= 400, "{method} {path}: {status} {answer}");
        (status, part("type"), part("reason"))
    }

    /// The ids a search finds, with their indexes.
    pub async fn found(&self, path: &str) -> Vec<String> {
        let answer = self.ok("POST", path, json!({ "size": 100 })).await;
        let hits = answer["hits"]["hits"].as_array().unwrap();
        let name =
            |hit: &Value| format!("{}/{}", hit["_index"].as_str().unwrap(), hit["_id"].as_str().unwrap());
        let mut hits: Vec<String> = hits.iter().map(name).collect();
        hits.sort();
        assert_eq!(answer["hits"]["total"]["value"], hits.len());
        hits
    }
}
