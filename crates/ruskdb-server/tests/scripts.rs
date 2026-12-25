//! Scripts through the REST API: keeping them, and updates by them.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request};
use ruskdb_server::{Node, NodeConfig, api};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Api {
    router: Router,
    _node: Node,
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
        let node = Node::open(config).unwrap();
        Self { router: api::router(node.clone()), _node: node, _scratch: scratch }
    }

    async fn send(&self, method: Method, path: &str, body: String) -> (u16, Value) {
        let request = Request::builder().method(method).uri(path).body(Body::from(body)).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.send(Method::GET, path, String::new()).await
    }

    async fn put(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(Method::PUT, path, body.to_string()).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.send(Method::POST, path, body.to_string()).await
    }

    /// What a document holds, or null if there is none.
    async fn source(&self, id: &str) -> Value {
        self.get(&format!("/stock/_doc/{id}")).await.1["_source"].clone()
    }
}

fn reason(answer: &Value) -> &Value {
    &answer["error"]["reason"]
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_are_kept_under_a_name() {
    let api = Api::new();
    let script = json!({ "lang": "painless", "source": "ctx._source.left -= params.sold" });
    let done = json!({ "acknowledged": true });
    assert_eq!(api.put("/_scripts/sell", json!({ "script": script })).await, (200, done.clone()));
    let found = json!({ "_id": "sell", "found": true, "script": script });
    assert_eq!(api.get("/_scripts/sell").await, (200, found));
    assert_eq!(api.get("/_scripts/buy").await, (404, json!({ "_id": "buy", "found": false })));

    // One that is for something is checked for it, and one of an unknown
    // language is refused in any case.
    let broken = json!({ "script": { "lang": "painless", "source": "ctx.op +++" } });
    assert_eq!(api.put("/_scripts/broken", broken.clone()).await.0, 200);
    let (status, answer) = api.put("/_scripts/broken/update", broken).await;
    assert_eq!((status, reason(&answer)), (400, &json!("compile error")), "{answer}");
    let foreign = json!({ "script": { "lang": "python", "source": "1" } });
    assert_eq!(api.put("/_scripts/foreign", foreign).await.0, 400);

    assert_eq!(api.send(Method::DELETE, "/_scripts/sell", String::new()).await, (200, done));
    assert_eq!(api.get("/_scripts/sell").await.0, 404);
    let (status, answer) = api.send(Method::DELETE, "/_scripts/sell", String::new()).await;
    let expected = json!("stored script [sell] does not exist and cannot be deleted");
    assert_eq!((status, reason(&answer)), (404, &expected));
}

#[tokio::test(flavor = "multi_thread")]
async fn contexts_and_languages_are_listed() {
    let api = Api::new();
    let (_, contexts) = api.get("/_script_context").await;
    let named = |name: &str| {
        let contexts = contexts["contexts"].as_array().unwrap();
        contexts.iter().find(|context| context["name"] == name).unwrap_or(&Value::Null)["methods"].clone()
    };
    assert!(named("update").as_array().unwrap().iter().any(|method| method["name"] == "execute"));
    let score = json!({ "name": "execute", "return_type": "double", "params": [
        { "type": "org.elasticsearch.script.ScoreScript$ExplanationHolder", "name": "explanation" },
    ] });
    assert!(named("score").as_array().unwrap().contains(&score), "{}", named("score"));
    let (_, languages) = api.get("/_script_language").await;
    assert_eq!(languages["types_allowed"], json!(["inline", "stored"]));
    let names: Vec<&Value> =
        languages["language_contexts"].as_array().unwrap().iter().map(|l| &l["language"]).collect();
    assert_eq!(names, ["expression", "mustache", "painless"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_can_be_tried_out() {
    let api = Api::new();
    let script = json!({ "source": "params.n * 2 + 1", "params": { "n": 20 } });
    let answer = api.post("/_scripts/painless/_execute", json!({ "script": script })).await;
    assert_eq!(answer, (200, json!({ "result": "41" })));
    let endless = json!({ "script": { "source": "while (true) { }" } });
    let (status, answer) = api.post("/_scripts/painless/_execute", endless).await;
    assert_eq!((status, &answer["error"]["type"]), (400, &json!("script_exception")), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_can_be_tried_out_on_a_document() {
    let api = Api::new();
    let fields = json!({
        "size": { "type": "long" }, "word": { "type": "keyword" }, "text": { "type": "text" },
        "day": { "type": "date" }, "place": { "type": "geo_point" },
        "vector": { "type": "dense_vector", "dims": 2 },
    });
    let runtime = json!({ "half": { "type": "double", "script": "emit(doc['size'].value / 2.0)" } });
    let mapping = json!({ "mappings": { "runtime": runtime, "properties": fields } });
    assert_eq!(api.put("/boxes", mapping).await.0, 200);
    let document = json!({
        "size": 7, "word": ["b", "a"], "text": "red box", "day": "2024-02-29", "place": [4, 3],
        "vector": [1, 2],
    });
    let execute = async |context: &str, source: &str, query: Value| {
        let mut setup = json!({ "index": "boxes", "document": document });
        if !query.is_null() {
            setup["query"] = query;
        }
        let script = json!({ "source": source, "params": { "v": [1, 2] } });
        let body = json!({ "script": script, "context": context, "context_setup": setup });
        api.post("/_scripts/painless/_execute", body).await
    };
    let red = json!({ "constant_score": { "filter": { "match": { "text": "red" } }, "boost": 3 } });
    for (context, source, query, expected) in [
        ("filter", "doc['size'].value > 5 && doc['half'].value < 4", Value::Null, json!(true)),
        ("filter", "doc['word'].size() == 1", Value::Null, json!(false)),
        ("score", "dotProduct(params.v, 'vector')", Value::Null, json!(5.0)),
        ("score", "doc['size'].value / 10.0 + _score", Value::Null, json!(0.7)),
        ("score", "doc['size'].value * _score", red, json!(21.0)),
        ("score", "-1.0 / 0", Value::Null, json!("-Infinity")),
        ("long_field", "emit(doc['size'].value); emit(3)", Value::Null, json!([7, 3])),
        ("double_field", "emit(doc['half'].value)", Value::Null, json!([3.5])),
        ("boolean_field", "emit(true); emit(false)", Value::Null, json!([false, true])),
        ("keyword_field", "emit(field('text').get('')); emit('a')", Value::Null, json!(["red box", "a"])),
        (
            "date_field",
            "emit(doc['day'].value.toInstant().toEpochMilli() + 1)",
            Value::Null,
            json!(["2024-02-29T00:00:00.001Z"]),
        ),
        ("ip_field", "emit('::ffff:10.0.0.1')", Value::Null, json!(["10.0.0.1"])),
        (
            "geo_point_field",
            "emit(1.5, 2)",
            Value::Null,
            json!([{ "type": "Point", "coordinates": [2.0, 1.5] }]),
        ),
        (
            "composite_field",
            "emit('a', 1); emit('a', 'x'); emit(['b': true])",
            Value::Null,
            json!({ "composite_field.a": [1, "x"], "composite_field.b": [true] }),
        ),
    ] {
        assert_eq!(execute(context, source, query).await, (200, json!({ "result": expected })), "{source}");
    }
    let (_, counted) = api.get("/boxes/_count").await;
    assert_eq!(counted["count"], 0);

    let blue = json!({ "match": { "text": "blue" } });
    for (context, source, query, expected) in [
        ("score", "_score", blue, "The provided query did not match the sample document"),
        (
            "filter",
            "int n = 0; while (n >= 0) { n = 1 } return true",
            Value::Null,
            "The maximum number of statements that can be executed in a loop has been reached.",
        ),
        ("filter", "doc['nope'].value", Value::Null, "No field found for [nope] in mapping"),
        ("update", "ctx.op = 'none'", Value::Null, "unsupported script context name [update]"),
    ] {
        let (status, answer) = execute(context, source, query).await;
        assert!(status == 400 && answer.to_string().contains(expected), "{source}: {status} {answer}");
    }
    let script = json!({ "source": "true" });
    for (body, expected) in [
        (json!({ "script": script, "context": "filter" }), "context_setup is a required parameter"),
        (
            json!({ "script": script, "context": "filter", "context_setup": { "index": "boxes" } }),
            "document is a required parameter",
        ),
        (json!({ "script": script, "context_setup": { "index": "none" } }), "no such index [none]"),
        (json!({ "script": script, "context_setup": { "document": 5 } }), "values of type: VALUE_NUMBER"),
    ] {
        let (_, answer) = api.post("/_scripts/painless/_execute", body).await;
        assert!(answer.to_string().contains(expected), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_update_documents() {
    let api = Api::new();
    let mapping = json!({ "mappings": { "properties": { "left": { "type": "long" } } } });
    assert_eq!(api.put("/stock", mapping).await.0, 200);
    api.put("/stock/_doc/1", json!({ "left": 10 })).await;
    let sell = json!({ "script": { "lang": "painless", "source": "ctx._source.left -= params.sold" } });
    api.put("/_scripts/sell", sell).await;

    let sold = json!({ "script": { "id": "sell", "params": { "sold": 3 } }, "_source": true });
    let (status, answer) = api.post("/stock/_update/1", sold.clone()).await;
    let left = &answer["get"]["_source"];
    assert_eq!((status, &answer["result"], left), (200, &json!("updated"), &json!({ "left": 7 })));

    // A document that is not there is inserted as it is, or changed by the
    // script before.
    let mut fresh = json!({ "script": "ctx._source.left++", "upsert": { "left": 1 } });
    assert_eq!(api.post("/stock/_update/2", sold.clone()).await.0, 404);
    assert_eq!(api.post("/stock/_update/2", fresh.clone()).await.0, 201);
    fresh["scripted_upsert"] = json!(true);
    assert_eq!(api.post("/stock/_update/3", fresh.clone()).await.0, 201);
    assert_eq!((api.source("2").await, api.source("3").await), (json!({ "left": 1 }), json!({ "left": 2 })));

    // The script can want nothing to be done, or the document to go.
    let (_, answer) = api.post("/stock/_update/3", json!({ "script": "ctx.op = 'none'" })).await;
    assert_eq!((&answer["result"], &answer["_version"]), (&json!("noop"), &json!(1)));
    fresh["script"] = json!("ctx.op = 'none'");
    let (status, answer) = api.post("/stock/_update/4", fresh).await;
    let expected = json!({
        "_index": "stock", "_id": "4", "_version": -1, "result": "noop", "_seq_no": -2, "_primary_term": 0,
        "_shards": { "total": 0, "successful": 0, "failed": 0 }, "get": { "found": false },
    });
    assert_eq!((status, answer), (200, expected));
    let (_, answer) = api.post("/stock/_update/3", json!({ "script": "ctx.op = 'delete'" })).await;
    assert_eq!((&answer["result"], api.source("3").await), (&json!("deleted"), Value::Null));
    // Of one that goes, only what is picked of it is told.
    for (wanted, source) in [
        (json!(false), Value::Null),
        (json!(true), Value::Null),
        (json!("left"), json!({ "left": 9 })),
        (json!(["none"]), json!({})),
        (json!({ "excludes": ["left"] }), json!({ "sold": 1 })),
    ] {
        api.put("/stock/_doc/3", json!({ "left": 10, "sold": 1 })).await;
        let gone = json!({ "script": "ctx._source.left--; ctx.op = 'delete'", "_source": wanted });
        let (_, answer) = api.post("/stock/_update/3", gone).await;
        let found = if wanted == json!(false) { Value::Null } else { json!(true) };
        assert_eq!((&answer["result"], &answer["get"]["found"]), (&json!("deleted"), &found), "{wanted}");
        assert_eq!(answer["get"]["_source"], source, "{wanted}");
    }

    // What a script threw is told, and nothing has been changed.
    for (script, reason, line) in [
        (json!("ctx._source.none.x = 1"), "runtime error", "ctx._source.none.x = 1"),
        (json!("ctx._source.left +++"), "compile error", "ctx._source.left +++"),
    ] {
        let (status, answer) = api.post("/stock/_update/1", json!({ "script": script })).await;
        assert_eq!((status, &answer["error"]["reason"]), (400, &json!("failed to execute script")));
        let cause = &answer["error"]["caused_by"];
        assert_eq!((&cause["type"], &cause["reason"]), (&json!("script_exception"), &json!(reason)));
        assert_eq!(cause["script_stack"][0], line);
    }
    let (status, answer) = api.post("/stock/_update/1", json!({ "script": { "id": "steal" } })).await;
    let expected = json!({
        "type": "resource_not_found_exception", "reason": "unable to find script [steal] in cluster state",
    });
    assert_eq!((status, &answer["error"]["caused_by"]), (400, &expected));
    assert_eq!(api.source("1").await, json!({ "left": 7 }));
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_update_documents_in_bulk() {
    let api = Api::new();
    let sell = json!({ "script": { "lang": "painless", "source": "ctx._source.left -= params.sold" } });
    api.put("/_scripts/sell", sell).await;
    let lines = [
        json!({ "index": { "_id": "1" } }),
        json!({ "left": 10 }),
        json!({ "update": { "_id": "1" } }),
        json!({ "script": { "id": "sell", "params": { "sold": 3 } } }),
        json!({ "update": { "_id": "1", "_source": true } }),
        json!({ "script": { "source": "ctx._source.left *= params.k", "params": { "k": 2 } } }),
        json!({ "update": { "_id": "1" } }),
        json!({ "script": "ctx._source.left = nothing" }),
        json!({ "update": { "_id": "2" } }),
        json!({ "script": "ctx.op = 'delete'" }),
        json!({ "update": { "_id": "1" } }),
        json!({ "script": "if (ctx._source.left == 14) { ctx.op = 'delete' }" }),
    ];
    let bulk = |lines: &[Value]| lines.iter().map(|line| format!("{line}\n")).collect::<String>();
    let (_, answer) = api.send(Method::POST, "/stock/_bulk", bulk(&lines)).await;
    let items = answer["items"].as_array().unwrap();
    let told: Vec<(&Value, &Value)> =
        items[1..].iter().map(|item| (&item["update"]["status"], &item["update"]["result"])).collect();
    let (updated, deleted) = (json!("updated"), json!("deleted"));
    let (fine, null) = (json!(200), Value::Null);
    let expected =
        [(&fine, &updated), (&fine, &updated), (&json!(400), &null), (&json!(404), &null), (&fine, &deleted)];
    assert_eq!(told, expected, "{answer}");
    assert_eq!(items[2]["update"]["get"]["_source"], json!({ "left": 14 }));

    // What cannot be meant stops all of it.
    let lines = [
        json!({ "index": { "_id": "5" } }),
        json!({ "left": 10 }),
        json!({ "update": { "_id": "1" } }),
        json!({ "script": { "sauce": "1" } }),
    ];
    let (status, answer) = api.send(Method::POST, "/stock/_bulk", bulk(&lines)).await;
    assert_eq!((status, reason(&answer)), (400, &json!("[UpdateRequest] failed to parse field [script]")));
    assert_eq!(api.source("5").await, Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_of_metrics_can_be_restricted() {
    let api = Api::new();
    assert_eq!(api.put("/stock/_doc/1?refresh=true", json!({ "n": 2 })).await.0, 201);
    let stored = json!({ "script": { "lang": "painless", "source": "state.n = [0, 0].size() - 2" } });
    assert_eq!(api.put("/_scripts/begin", stored).await.0, 200);
    let map = "state.n += Math.max(doc.n.value, 1)";
    let search = |init: Value| {
        let metric = json!({
            "init_script": init, "map_script": map, "combine_script": "state.n", "reduce_script": "states[0]",
        });
        json!({ "size": 0, "aggs": { "in": { "global": {}, "aggs": { "it": { "scripted_metric": metric } } } } })
    };
    let (named, inline) = (search(json!({ "id": "begin" })), search(json!("state.n = 0")));
    let ask = async |body: &Value| {
        let (status, answer) = api.post("/stock/_search", body.clone()).await;
        let reason = answer["error"]["failed_shards"][0]["reason"]["reason"].clone();
        (status, if status == 200 { answer["aggregations"]["in"]["it"]["value"].clone() } else { reason })
    };
    let refused = |script: &str| (400, json!(format!("[{script}] contains not allowed script: [it]")));
    let set = async |settings: Value| {
        let settings = json!({ "transient": { "search.aggs": settings } });
        assert_eq!(api.put("/_cluster/settings", settings).await.0, 200);
    };

    // Any may run at first, and an answer that is kept is not given again
    // once its scripts are no longer allowed.
    assert_eq!(ask(&named).await, (200, json!(2)));
    assert_eq!(ask(&inline).await, (200, json!(2)));
    set(json!({ "only_allowed_metric_scripts": true })).await;
    assert_eq!(ask(&named).await, refused("init_script"));
    assert_eq!(ask(&inline).await, refused("init_script"));
    set(json!({ "allowed_inline_metric_scripts": [map, "state.n", "begin"] })).await;
    assert_eq!(ask(&named).await, refused("init_script"));
    set(json!({ "allowed_stored_metric_scripts": ["begin", "state.n = 0"] })).await;
    assert_eq!(ask(&named).await, refused("reduce_script"));
    set(json!({ "allowed_inline_metric_scripts": [map, "state.n", "states[0]"] })).await;
    assert_eq!(ask(&named).await, (200, json!(2)));
    assert_eq!(ask(&inline).await, refused("init_script"));

    // Every way to search has the same rules.
    let lines = format!("{}\n{inline}\n", json!({ "index": "stock" }));
    let several = api.send(Method::POST, "/_msearch", lines).await.1;
    assert_eq!(several["responses"][0]["status"], 400, "{several}");
    let template = json!({ "source": inline.to_string() });
    assert_eq!(api.post("/stock/_search/template", template).await.0, 400);
    let (_, shown) = api.get("/_cluster/settings").await;
    let list = &shown["transient"]["search"]["aggs"]["allowed_inline_metric_scripts"];
    assert_eq!(list, &json!([map, "state.n", "states[0]"]));
}
