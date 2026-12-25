//! What an index keeps of the JSON of its documents, and what works without
//! it. The answers are those of Elasticsearch 9.6.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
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
        let mut config = NodeConfig::new("memory://");
        config.ingest.data_dir = scratch.path().into();
        config.ingest.commit_interval = Duration::from_millis(5);
        config.ingest.writer_threads = 1;
        config.ingest.writer_memory_bytes = 32 << 20;
        config.ingest.compaction = None;
        config.search.manifest_staleness = Duration::ZERO;
        Self { router: api::router(Node::open(config).unwrap()), _scratch: scratch }
    }

    async fn call(&self, method: &str, path: &str, body: impl ToString) -> (u16, Value) {
        let request = Request::builder().method(method).uri(path).body(Body::from(body.to_string())).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn ok(&self, method: &str, path: &str, body: impl ToString) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!((200..300).contains(&status), "{method} {path}: {status} {answer}");
        answer
    }

    /// The status and the reason of a refusal.
    async fn refused(&self, method: &str, path: &str, body: impl ToString) -> (u16, String) {
        let (status, answer) = self.call(method, path, body).await;
        let error = &answer["error"];
        let cause = Some(&error["caused_by"]).filter(|cause| !cause.is_null()).unwrap_or(error);
        (status, cause["reason"].as_str().unwrap_or_else(|| panic!("{path}: {answer}")).to_string())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_can_do_without_sources() {
    let api = Api::new();
    let fields = json!({
        "a": { "type": "keyword" }, "s": { "type": "keyword", "store": true }, "t": { "type": "text" },
    });
    let mapped = json!({ "mappings": { "_source": { "enabled": false }, "properties": fields } });
    let set = json!({ "settings": { "index.mapping.source.mode": "disabled" }, "mappings": { "properties": fields } });
    for (index, body) in [("mapped", mapped), ("set", set)] {
        api.ok("PUT", &format!("/{index}"), body).await;
        let doc = json!({ "a": "b", "s": "x", "t": "some words" });
        api.ok("PUT", &format!("/{index}/_doc/1?refresh=true"), doc).await;

        let found = api.ok("GET", &format!("/{index}/_doc/1?_source_includes=a"), "").await;
        assert_eq!((&found["found"], found.get("_source")), (&json!(true), None));
        let search = json!({
            "query": { "match": { "t": "words" } }, "fields": ["*"], "docvalue_fields": ["a"],
            "highlight": { "fields": { "t": {} } },
        });
        let found = api.ok("POST", &format!("/{index}/_search"), search).await;
        let hit = &found["hits"]["hits"][0];
        assert_eq!((hit.get("_source"), hit.get("highlight")), (None, None));
        assert_eq!(hit["fields"], json!({ "a": ["b"] }));

        let (status, why) = api.refused("GET", &format!("/{index}/_source/1"), "").await;
        assert_eq!((status, why), (404, format!("Source not found [{index}]/[1]")));
        let (status, why) = api.refused("POST", &format!("/{index}/_search"), r#"{"_source":["a"]}"#).await;
        assert_eq!(status, 400);
        assert!(why.starts_with("unable to fetch fields from _source field: _source is disabled"), "{why}");
        for changes in [json!({ "doc": { "a": "c" } }), json!({ "doc": { "a": "c" }, "doc_as_upsert": true })]
        {
            let (status, why) = api.refused("POST", &format!("/{index}/_update/1"), changes).await;
            assert_eq!((status, why.as_str()), (400, "[1]: document source missing"));
        }
        // Also if the document has only just been written.
        let both = format!(
            "{}\n{}\n{}\n{}\n",
            json!({ "index": { "_index": index, "_id": "2" } }),
            json!({ "a": "n" }),
            json!({ "update": { "_index": index, "_id": "2" } }),
            json!({ "doc": { "a": "m" } }),
        );
        let done = api.ok("POST", "/_bulk?refresh=true", both).await;
        assert_eq!(done["items"][1]["update"]["error"]["type"], "document_source_missing_exception");
        let new = json!({ "doc": { "a": "c" }, "upsert": { "a": "q" } });
        api.ok("POST", &format!("/{index}/_update/3?refresh=true"), new).await;
        let terms = json!({ "query": { "terms": { "a": ["n", "q"] } } });
        assert_eq!(api.ok("POST", &format!("/{index}/_count"), terms).await["count"], 2);
        api.ok("DELETE", &format!("/{index}/_doc/1"), "").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_part_of_a_source_can_be_left_out() {
    let api = Api::new();
    let source = json!({ "includes": ["a*", "o.n"], "excludes": ["*.secret", "ab"] });
    api.ok("PUT", "/i", json!({ "mappings": { "_source": source } })).await;
    assert_eq!(api.ok("GET", "/i/_mapping", "").await["i"]["mappings"]["_source"], source);
    let doc =
        r#"{"a":1.50,"ab":2,"o":{"n":1,"m":2},"ax":{"secret":1,"q":[{"r":1},{"secret":2,"z":3}]},"e":{}}"#;
    api.ok("PUT", "/i/_doc/1?refresh=true", doc).await;
    let kept = json!({ "a": 1.5, "o": { "n": 1 }, "ax": { "q": [{ "r": 1 }, { "z": 3 }] } });
    assert_eq!(api.ok("GET", "/i/_doc/1", "").await["_source"], kept);
    // All of it was indexed.
    let count = |field: &str| json!({ "query": { "exists": { "field": field } } });
    for field in ["ab", "o.m", "ax.secret"] {
        assert_eq!(api.ok("POST", "/i/_count", count(field)).await["count"], 1, "{field}");
    }
    // What was left out is gone for an update.
    let done = api.ok("POST", "/i/_update/1?refresh=true&_source=true", r#"{"doc":{"o":{"m":5}}}"#).await;
    assert_eq!(done["get"]["_source"]["o"], json!({ "n": 1, "m": 5 }));
    assert_eq!(api.ok("GET", "/i/_doc/1", "").await["_source"], kept);
    assert_eq!(api.ok("POST", "/i/_count", count("o.m")).await["count"], 1);
    assert_eq!(api.ok("POST", "/i/_count", count("ab")).await["count"], 0);

    let (status, why) = api.refused("PUT", "/i/_mapping", json!({ "_source": { "enabled": false } })).await;
    assert_eq!(status, 400);
    assert!(why.contains("Cannot update parameter [enabled] from [true] to [false]"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn modes_are_followed_or_refused() {
    let api = Api::new();
    let with = |mode: &str| json!({ "settings": { "index.mapping.source.mode": mode } });
    for (mode, why) in [
        ("synthetic", "is not supported yet"),
        ("columnar_stored", "unsupported source mode [COLUMNAR_STORED] for index mode [standard]"),
        ("other", "unknown source mode [other]"),
    ] {
        let (status, reason) = api.refused("PUT", "/i", with(mode)).await;
        assert_eq!(status, 400);
        assert!(reason.contains(why), "{mode}: {reason}");
    }
    api.ok("PUT", "/i", with("stored")).await;
    let settings = api.ok("GET", "/i/_settings", "").await;
    assert_eq!(settings["i"]["settings"]["index"]["mapping"]["source"]["mode"], "stored");
    let (status, _) = api.refused("PUT", "/i/_settings", r#"{"index.mapping.source.mode":"disabled"}"#).await;
    assert_eq!(status, 400);
    // The mapping once was the place for it.
    api.ok("PUT", "/j", json!({ "mappings": { "_source": { "mode": "disabled" } } })).await;
    api.ok("PUT", "/j/_doc/1", r#"{"a":1}"#).await;
    assert_eq!(api.ok("GET", "/j/_doc/1", "").await["_source"], json!({ "a": 1 }));
    assert_eq!(api.ok("GET", "/j/_mapping", "").await["j"]["mappings"].get("_source"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_fields_do_not_need_a_source() {
    let api = Api::new();
    let fields = json!({
        "k": { "type": "keyword", "store": true, "null_value": "N", "ignore_above": 4 },
        "l": { "type": "long", "store": true },
        "u": { "type": "unsigned_long", "store": true },
        "o": { "properties": { "x": { "type": "date", "format": "yyyy", "store": true } } },
        // Both are in the index only once.
        "t": { "type": "text", "fields": { "r": { "type": "text", "store": true } } },
        "m": { "type": "keyword", "copy_to": "k" },
        "n": { "type": "keyword" },
    });
    let doc = json!({
        "k": ["b", "a", "b", null, "toolong"], "l": ["5", 3.7], "u": 7, "o": { "x": 2020 },
        "t": ["some words", "more"], "m": "cc", "n": "n",
    });
    let k = json!(["b", "a", "b", "N", "cc"]);
    let all = json!({ "k": k, "l": [5, 3], "u": ["7"], "o.x": ["2020"], "t.r": ["some words", "more"] });
    for (index, source, kept) in [
        ("whole", json!({}), Some(doc.clone())),
        ("part", json!({ "includes": ["n"] }), Some(json!({ "n": "n" }))),
        ("none", json!({ "enabled": false }), None),
    ] {
        api.ok(
            "PUT",
            &format!("/{index}"),
            json!({ "mappings": { "_source": source, "properties": fields } }),
        )
        .await;
        api.ok("PUT", &format!("/{index}/_doc/1?refresh=true"), &doc).await;
        let hit = async |search: Value| {
            let found = api.ok("POST", &format!("/{index}/_search"), search).await;
            found["hits"]["hits"][0].clone()
        };
        let found = hit(json!({ "stored_fields": ["*"] })).await;
        assert_eq!((&found["fields"], found.get("_source")), (&all, None), "{index}");
        let found = hit(json!({ "stored_fields": ["o.*", "n", "nope"], "_source": true })).await;
        assert_eq!((&found["fields"], found.get("_source")), (&json!({ "o.x": ["2020"] }), kept.as_ref()));
        let twice = json!({ "stored_fields": ["k", "l"], "docvalue_fields": ["k"], "fields": ["l"] });
        let column = ["N", "a", "b", "cc"].map(Value::from);
        let both: Vec<Value> = k.as_array().unwrap().iter().cloned().chain(column).collect();
        assert_eq!(hit(twice).await["fields"]["k"], Value::from(both), "{index}");
        let marked =
            json!({ "query": { "match": { "t.r": "words" } }, "highlight": { "fields": { "t.r": {} } } });
        assert_eq!(hit(marked).await["highlight"], json!({ "t.r": ["some <em>words</em>"] }), "{index}");

        let found = api.ok("GET", &format!("/{index}/_doc/1?stored_fields=k,n,*"), "").await;
        assert_eq!((&found["fields"], found.get("_source")), (&json!({ "k": k }), None), "{index}");
        let docs = json!({ "docs": [
            { "_id": "1", "stored_fields": "k" }, { "_id": "1", "stored_fields": ["u"] }, { "_id": "1" },
        ] });
        let found = api.ok("POST", &format!("/{index}/_mget"), docs).await;
        let told =
            |n: usize| (found["docs"][n].get("fields").cloned(), found["docs"][n].get("_source").cloned());
        assert_eq!(told(0), (Some(json!({ "k": k })), None));
        assert_eq!(told(1), (Some(json!({ "u": ["7"] })), None));
        assert_eq!(told(2), (None, kept));
    }
    // By-query operations need all that there was, or what is kept of it.
    for (path, body) in [
        ("/none/_update_by_query", json!({})),
        ("/_reindex", json!({ "source": { "index": "none" }, "dest": { "index": "other" } })),
    ] {
        let (status, why) = api.refused("POST", path, body).await;
        assert_eq!((status, why.as_str()), (400, "[none][1] didn't store _source"));
    }
    let copy = json!({ "source": { "index": "part" }, "dest": { "index": "other" } });
    assert_eq!(api.ok("POST", "/_reindex?refresh=true", copy).await["created"], 1);
    assert_eq!(api.ok("GET", "/other/_doc/1", "").await["_source"], json!({ "n": "n" }));
}
