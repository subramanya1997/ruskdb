//! Managing indexes through the REST API: aliases, index expressions,
//! templates, settings, and what the cluster says about itself.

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
    node: Node,
    _scratch: tempfile::TempDir,
}

fn node_on(bucket: &str, change: impl FnOnce(&mut NodeConfig)) -> Api {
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
    fn new() -> Self {
        node_on("memory://", |_| {})
    }

    async fn text(&self, method: &str, path: &str, body: impl Into<String>) -> (u16, String) {
        let method: Method = method.parse().unwrap();
        let request = Request::builder().method(method).uri(path).body(Body::from(body.into())).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = if body.is_null() { String::new() } else { body.to_string() };
        let (status, text) = self.text(method, path, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// Calls what has to succeed.
    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    async fn get(&self, path: &str) -> Value {
        self.ok("GET", path, Value::Null).await
    }

    /// The status, type and reason of an error.
    async fn refused(&self, method: &str, path: &str, body: Value) -> (u16, String, String) {
        let (status, answer) = self.call(method, path, body).await;
        let part = |name: &str| answer["error"][name].as_str().unwrap_or_default().to_string();
        assert!(status >= 400, "{method} {path}: {status} {answer}");
        (status, part("type"), part("reason"))
    }

    /// The ids a search finds, with their indexes.
    async fn found(&self, path: &str) -> Vec<String> {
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

/// Indexes `a` and `b`, each with documents 1 and 2, whose `n` is their id.
async fn two_indexes() -> Api {
    let api = Api::new();
    for index in ["a", "b"] {
        for n in [1, 2] {
            api.ok("PUT", &format!("/{index}/_doc/{n}"), json!({ "n": n })).await;
        }
    }
    api
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_through_aliases_find_what_they_let_through() {
    let api = two_indexes().await;
    let actions = json!({ "actions": [
        { "add": { "indices": ["a", "b"], "alias": "both" } },
        { "add": { "index": "a", "aliases": ["first", "one"], "filter": { "term": { "n": 1 } }, "routing": 7 } },
        { "add": { "index": "b", "alias": "first", "filter": { "term": { "n": 2 } } } },
    ] });
    assert_eq!(api.ok("POST", "/_aliases", actions).await, json!({ "acknowledged": true, "errors": false }));
    for (names, expected) in [
        ("both", &["a/1", "a/2", "b/1", "b/2"][..]),
        ("first", &["a/1", "b/2"]),
        ("one", &["a/1"]),
        ("fir*", &["a/1", "b/2"]),
        ("one,b", &["a/1", "b/1", "b/2"]),
        ("one,a", &["a/1", "a/2"]),
        ("fir*,-b", &["a/1"]),
    ] {
        assert_eq!(api.found(&format!("/{names}/_search")).await, expected, "{names}");
        let count = api.get(&format!("/{names}/_count")).await["count"].clone();
        assert_eq!(count, expected.len(), "{names}");
    }
    // A query of the search and that of the alias both have to match, and
    // only the one of the search counts for the score.
    let search = json!({ "query": { "term": { "n": 1 } } });
    let direct = api.ok("POST", "/a/_search", search.clone()).await["hits"]["max_score"].clone();
    let hits = api.ok("POST", "/first/_search", search).await["hits"].clone();
    assert_eq!((&hits["total"]["value"], &hits["max_score"]), (&json!(1), &direct));

    // The answer to the same request changes with the alias.
    api.ok("PUT", "/a/_alias/one", json!({ "filter": { "term": { "n": 2 } } })).await;
    assert_eq!(api.found("/one/_search").await, ["a/2"]);

    // Several searches at once, each with its own idea of what may be
    // missing.
    let lines = [
        json!({ "index": "one" }),
        json!({}),
        json!({ "index": "a,gone", "ignore_unavailable": true }),
        json!({}),
        json!({ "index": "gone" }),
        json!({}),
        json!({ "index": "gone*", "allow_no_indices": false }),
        json!({}),
    ];
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    let answer: Value = serde_json::from_str(&api.text("POST", "/_msearch", body).await.1).unwrap();
    let totals: Vec<&Value> = (0..4).map(|i| &answer["responses"][i]["hits"]["total"]["value"]).collect();
    assert_eq!(totals, [&json!(1), &json!(2), &Value::Null, &Value::Null]);
    assert_eq!(answer["responses"][3]["error"]["reason"], "no such index [gone*]");
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_through_aliases() {
    let api = two_indexes().await;
    api.ok("PUT", "/a/_alias/one", json!({ "filter": { "term": { "n": 1 } } })).await;
    let actions = json!({ "actions": [
        { "add": { "index": "a", "alias": "current", "is_write_index": false } },
        { "add": { "index": "b", "alias": "current", "is_write_index": true } },
        { "add": { "index": "*", "alias": "both" } },
    ] });
    api.ok("POST", "/_aliases", actions).await;

    // Asked for by id, a document is found whatever the filter says.
    assert_eq!(api.get("/one/_doc/2").await["_index"], "a");
    assert_eq!(api.get("/one/_source/2").await, json!({ "n": 2 }));
    let several = api.refused("GET", "/both/_doc/1", Value::Null).await;
    assert_eq!((several.0, several.1.as_str()), (400, "illegal_argument_exception"));
    let docs = json!({ "docs": [{ "_index": "one", "_id": "1" }, { "_index": "both", "_id": "1" }] });
    let docs = api.ok("POST", "/_mget", docs).await;
    assert_eq!((&docs["docs"][0]["_index"], &docs["docs"][0]["found"]), (&json!("a"), &json!(true)));
    assert_eq!(docs["docs"][1]["error"]["type"], "illegal_argument_exception");

    // Writes go to the one index that is for them, in the order they came,
    // under whichever name.
    assert_eq!(api.ok("PUT", "/current/_doc/3", json!({ "n": 3 })).await["_index"], "b");
    let refused = api.refused("PUT", "/both/_doc/3", json!({})).await;
    assert!(refused.2.starts_with("no write index is defined for alias [both]"), "{refused:?}");
    let bulk = [
        json!({ "index": { "_index": "current", "_id": "4" } }),
        json!({ "n": 4 }),
        json!({ "update": { "_index": "b", "_id": "4" } }),
        json!({ "doc": { "m": 1 } }),
        json!({ "delete": { "_index": "current", "_id": "3" } }),
        json!({ "index": { "_index": "b", "_id": "5", "require_alias": true } }),
        json!({}),
        json!({ "index": { "_index": "both", "_id": "5" } }),
        json!({}),
    ];
    let body: String = bulk.iter().map(|line| format!("{line}\n")).collect();
    let answer: Value = serde_json::from_str(&api.text("POST", "/_bulk", body).await.1).unwrap();
    let seen = |i: usize, op: &str| {
        let item = &answer["items"][i][op];
        (item["_index"].as_str().unwrap().to_string(), item["status"].as_u64().unwrap())
    };
    assert_eq!(seen(0, "index"), ("b".into(), 201));
    assert_eq!(seen(1, "update"), ("b".into(), 200));
    assert_eq!(seen(2, "delete"), ("b".into(), 200));
    assert_eq!(seen(3, "index"), ("b".into(), 404));
    assert_eq!(seen(4, "index"), ("both".into(), 400));
    assert_eq!(api.get("/b/_source/4").await, json!({ "n": 4, "m": 1 }));

    let refused = api.refused("PUT", "/new/_doc/1?require_alias=true", json!({})).await;
    assert_eq!((refused.0, refused.1.as_str()), (404, "index_not_found_exception"));
    assert_eq!(api.call("HEAD", "/new", Value::Null).await.0, 404, "not created");
}

#[tokio::test(flavor = "multi_thread")]
async fn aliases_are_changed_together() {
    let api = two_indexes().await;
    let change = |actions: Value| json!({ "actions": actions });
    // One bad action, and nothing happens.
    for (bad, status, reason) in [
        (json!({ "add": { "index": "gone", "alias": "y" } }), 404, "no such index [gone]"),
        (json!({ "add": { "index": "g*", "alias": "y" } }), 404, "no such index [g*]"),
        (json!({ "add": { "index": "a", "alias": "b" } }), 400, "Invalid alias name [b]"),
        (json!({ "add": { "index": "a", "alias": "_y" } }), 400, "Invalid alias name [_y]"),
        (json!({ "add": { "index": "a", "alias": "y", "colour": 1 } }), 400, "[add] unknown field [colour]"),
        (
            json!({ "add": { "index": "a", "alias": "y", "filter": { "x": {} } } }),
            400,
            "failed to parse filter",
        ),
        (json!({ "add": { "index": "a", "alias": "y", "must_exist": true } }), 400, "[add] unknown field"),
        (json!({ "remove": { "index": "a", "alias": "y", "must_exist": true } }), 404, "aliases [y] missing"),
        (json!({ "add": { "index": "a" } }), 400, "[aliases] failed to parse field [actions]"),
        (json!({ "colour": { "index": "a" } }), 400, "[alias_action] unknown field [colour]"),
    ] {
        let good = json!({ "add": { "index": "a", "alias": "x" } });
        let refused = api.refused("POST", "/_aliases", change(json!([good, bad]))).await;
        assert!(refused.0 == status && refused.2.starts_with(reason), "{bad}: {refused:?}");
    }
    assert_eq!(api.get("/_alias").await, json!({ "a": { "aliases": {} }, "b": { "aliases": {} } }));

    // Something to remove that is not there is only reported.
    let partly = change(json!([
        { "add": { "index": "a", "alias": "x" } },
        { "remove": { "index": "*", "alias": "y" } },
    ]));
    let partly = api.ok("POST", "/_aliases", partly).await;
    assert_eq!((&partly["errors"], &partly["action_results"][0]["status"]), (&json!(true), &json!(200)));
    let missing = &partly["action_results"][1];
    assert_eq!(missing["action"], json!({ "type": "remove", "indices": ["a", "b"], "aliases": ["y"] }));
    assert_eq!(
        (&missing["status"], &missing["error"]["type"]),
        (&json!(404), &json!("aliases_not_found_exception"))
    );

    // An alias takes the place of an index.
    let replace =
        change(json!([{ "add": { "index": "b", "alias": "a" } }, { "remove_index": { "index": "a" } }]));
    api.ok("POST", "/_aliases", replace).await;
    assert_eq!(api.found("/a/_search").await, ["b/1", "b/2"]);
    assert_eq!(api.get("/_alias").await, json!({ "b": { "aliases": { "a": {} } } }));
    let refused = api.refused("PUT", "/a", Value::Null).await;
    assert_eq!((refused.0, refused.1.as_str()), (400, "invalid_index_name_exception"));
    let refused = api.refused("DELETE", "/a", Value::Null).await;
    assert!(refused.2.starts_with("The provided expression [a] matches an alias"), "{refused:?}");
    assert_eq!(api.found("/a/_search").await.len(), 2, "still there");
}

#[tokio::test(flavor = "multi_thread")]
async fn aliases_are_listed() {
    let api = Api::new();
    let filter = json!({ "term": { "n": 1 } });
    let aliases = json!({
        "x1": { "filter": filter, "routing": "r" }, "x2": {}, "y": { "is_write_index": true, "is_hidden": true },
        "<z-{2024.02||/M{yyyy.MM}}>": {},
    });
    api.ok("PUT", "/a", json!({ "aliases": aliases })).await;
    api.ok("PUT", "/b", json!({ "settings": { "hidden": true } })).await;
    let x1 = json!({ "filter": filter, "index_routing": "r", "search_routing": "r" });
    let y = json!({ "is_write_index": true, "is_hidden": true });
    let all = json!({ "x1": x1, "x2": {}, "y": y, "z-2024.02": {} });
    assert_eq!(api.get("/_alias").await, json!({ "a": { "aliases": all }, "b": { "aliases": {} } }));
    assert_eq!(api.get("/a").await["a"]["aliases"], all);
    assert_eq!(api.get("/_alias/x*").await, json!({ "a": { "aliases": { "x1": x1, "x2": {} } } }));
    assert_eq!(api.get("/*/_alias/y,x*,-x1").await, json!({ "a": { "aliases": { "x2": {}, "y": y } } }));
    assert_eq!(api.get("/_alias/q*").await, json!({}));
    let partly = api.call("GET", "/a/_alias/x2,w,v", Value::Null).await;
    let answer = json!({ "a": { "aliases": { "x2": {} } }, "error": "aliases [v,w] missing", "status": 404 });
    assert_eq!(partly, (404, answer));
    for (path, status) in
        [("/_alias/x1", 200), ("/_alias/w", 404), ("/a/_alias/x1", 200), ("/b/_alias/x1", 404)]
    {
        assert_eq!(api.call("HEAD", path, Value::Null).await.0, status, "{path}");
    }
    api.ok("DELETE", "/*/_alias/x*", Value::Null).await;
    assert_eq!(api.refused("DELETE", "/a/_alias/x1", Value::Null).await.0, 404);
    assert_eq!(api.get("/_alias/_all").await, json!({ "a": { "aliases": { "y": y, "z-2024.02": {} } } }));

    // An index that cannot have the aliases it is to have is not created.
    for bad in [json!({ "a": {} }), json!({ "_x": {} }), json!({ "x": { "filter": { "x": {} } } }), json!([])]
    {
        assert_eq!(api.refused("PUT", "/c", json!({ "aliases": bad })).await.0, 400, "{bad}");
        assert_eq!(api.call("HEAD", "/c", Value::Null).await.0, 404);
    }
}

/// One node changes an alias; the other has not looked for a while.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_agree_on_aliases() {
    let bucket = tempfile::tempdir().unwrap();
    let uri = bucket.path().to_str().unwrap();
    let a = node_on(uri, |_| {});
    let trusting = |config: &mut NodeConfig| config.search.manifest_staleness = Duration::from_secs(60);
    let b = node_on(uri, trusting);
    a.ok("PUT", "/logs-1/_doc/1", json!({ "n": 1 })).await;
    a.ok("PUT", "/logs-2/_doc/2", json!({ "n": 2 })).await;
    a.ok("PUT", "/logs-1/_alias/logs", Value::Null).await;
    assert_eq!(b.found("/logs/_search").await, ["logs-1/1"]);

    let swap = json!({ "actions": [
        { "add": { "index": "logs-2", "alias": "logs" } }, { "remove": { "index": "logs-1", "alias": "logs" } },
        { "add": { "index": "logs-2", "alias": "fresh" } },
    ] });
    a.ok("POST", "/_aliases", swap).await;
    assert_eq!(b.found("/logs/_search").await, ["logs-1/1"], "for as long as it trusts what it knows");
    // It must not create an index in place of an alias it has not heard of.
    assert_eq!(b.ok("PUT", "/fresh/_doc/3", json!({ "n": 3 })).await["_index"], "logs-2");
    assert_eq!(b.found("/logs/_search").await, ["logs-2/2", "logs-2/3"]);

    // Both change aliases at once, and neither is lost.
    let add = |name: String| json!({ "actions": [{ "add": { "index": "logs-1", "alias": name } }] });
    let changes = (0..20).map(|n| {
        let node = if n % 2 == 0 { &a } else { &b };
        node.ok("POST", "/_aliases", add(format!("n{n}")))
    });
    futures::future::join_all(changes).await;
    let all = a.get("/logs-1/_alias/n*").await;
    assert_eq!(all["logs-1"]["aliases"].as_object().unwrap().len(), 20);

    // An index and an alias of one name, both created at the same moment:
    // at most one of them comes to be.
    for n in 0..10 {
        let name = format!("race{n}");
        let (path, body) = (format!("/{name}"), add(name.clone()));
        let (index, alias) =
            tokio::join!(a.call("PUT", &path, Value::Null), b.call("POST", "/_aliases", body));
        assert!(index.0 != 200 || alias.0 != 200, "{index:?} {alias:?}");
        let is_index = a.node.metastore.refresh(&name).await.is_ok();
        assert_eq!(is_index, index.0 == 200);
        assert_eq!(a.call("HEAD", &format!("/_alias/{name}"), Value::Null).await.0 == 200, alias.0 == 200);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn index_expressions_on_every_endpoint() {
    let api = two_indexes().await;
    api.ok("PUT", "/secret", json!({ "settings": { "index.hidden": true } })).await;
    api.ok("PUT", "/a/_alias/x", Value::Null).await;
    let keys = |answer: &Value| answer.as_object().unwrap().keys().cloned().collect::<Vec<_>>().join(" ");
    for part in ["_mapping", "_settings", ""] {
        for (names, expected) in [
            ("*", "a b"),
            ("_all", "a b"),
            ("x", "a"),
            ("*,-x*", "b"),
            ("s*", ""),
            ("secret", "secret"),
            ("s*?expand_wildcards=all", "secret"),
            ("a,gone?ignore_unavailable=true", "a"),
        ] {
            let (names, query) = names.split_once('?').unwrap_or((names, ""));
            let answer = api.get(&format!("/{names}/{part}?{query}").replace("/?", "?")).await;
            assert_eq!(keys(&answer), expected, "{names} {part} {query}");
        }
    }
    for path in ["_mapping", "_settings", "_search", "_count", "_refresh", "_flush", "_alias"] {
        let method = if path.starts_with("_re") || path.starts_with("_fl") { "POST" } else { "GET" };
        let refused = api.refused(method, &format!("/a,gone/{path}"), Value::Null).await;
        assert_eq!(
            refused,
            (404, "index_not_found_exception".into(), "no such index [gone]".into()),
            "{path}"
        );
        let refused = api.refused(method, &format!("/a/{path}?expand_wildcards=x"), Value::Null).await;
        assert_eq!(refused.2, "No valid expand wildcard value [x]", "{path}");
        let refused = api.refused(method, &format!("/g*/{path}?allow_no_indices=false"), Value::Null).await;
        assert_eq!(refused.0, 404, "{path}");
    }
    // Deleting takes names, several if need be, and all of them have to be
    // right.
    for pattern in ["*", "_all", "a,b*"] {
        let refused = api.refused("DELETE", &format!("/{pattern}"), Value::Null).await;
        assert_eq!(refused.2, "Wildcard expressions or all indices are not allowed");
    }
    assert_eq!(api.refused("DELETE", "/a,gone", Value::Null).await.0, 404);
    assert_eq!(keys(&api.get("/_all").await), "a b");
    api.ok("DELETE", "/a,gone,b?ignore_unavailable=true", Value::Null).await;
    assert_eq!(api.get("/_all").await, json!({}));

    // A name made of a date.
    let today = api.ok("PUT", "/%3Cday-%7Bnow%2Fd%7D%3E", Value::Null).await["index"].clone();
    let today = today.as_str().unwrap();
    assert!(today.starts_with("day-20") && today.len() == "day-2026.12.25".len(), "{today}");
    let written = api.ok("PUT", "/%3Cday-%7Bnow%2Fd%7D%3E/_doc/1", json!({ "n": 1 })).await;
    assert!(written["_index"].as_str().unwrap().starts_with("day-20"));
}

#[tokio::test(flavor = "multi_thread")]
async fn index_templates_shape_new_indexes() {
    let api = Api::new();
    let component = |template: Value| json!({ "template": template });
    let base = component(json!({
        "settings": { "number_of_replicas": 0, "index.priority": "1", "analysis": { "analyzer": { "x": { "type": "simple" } } } },
        "mappings": { "dynamic": "strict", "properties": { "a": { "type": "keyword", "ignore_above": 5 } } },
        "aliases": { "all": {}, "{index}-x": {} },
    }));
    api.ok("PUT", "/_component_template/base", base).await;
    let more = component(json!({
        "settings": { "index": { "priority": 2 } },
        "mappings": { "properties": { "a": { "type": "keyword" }, "n.x": { "type": "long" } } },
    }));
    api.ok("PUT", "/_component_template/more", more).await;
    let template = json!({
        "index_patterns": "logs-*", "composed_of": ["base", "more"], "priority": 5,
        "template": {
            "mappings": { "properties": { "t": { "type": "text", "analyzer": "x" }, "n.y": { "type": "long" } } },
            "aliases": { "ones": { "filter": { "term": { "n.x": 1 } } } },
        },
    });
    api.ok("PUT", "/_index_template/logs", template).await;
    api.ok("PUT", "/_index_template/any", json!({ "index_patterns": ["*"] })).await;
    api.ok("PUT", "/_template/old", json!({ "index_patterns": ["*"], "mappings": { "dynamic": false } }))
        .await;

    let request = json!({
        "settings": { "index.priority": 3 },
        "mappings": { "properties": { "n.x": { "type": "integer" } } },
        "aliases": { "all": { "is_write_index": true } },
    });
    api.ok("PUT", "/logs-1", request).await;
    let index = api.get("/logs-1").await["logs-1"].clone();
    let mappings = json!({
        "dynamic": "strict",
        "properties": {
            "a": { "type": "keyword" },
            "n": { "properties": { "x": { "type": "integer" }, "y": { "type": "long" } } },
            "t": { "type": "text", "analyzer": "x" },
        },
    });
    assert_eq!(index["mappings"], mappings);
    let settings = &index["settings"]["index"];
    assert_eq!((&settings["priority"], &settings["number_of_replicas"]), (&json!("3"), &json!("0")));
    let aliases = json!({
        "all": { "is_write_index": true }, "logs-1-x": {}, "ones": { "filter": { "term": { "n.x": 1 } } },
    });
    assert_eq!(index["aliases"], aliases);

    // The first document creates an index the same way.
    api.ok("PUT", "/logs-2/_doc/1", json!({ "n": { "x": 1 } })).await;
    assert_eq!(api.found("/ones/_search").await, ["logs-2/1"]);
    let refused = api.refused("PUT", "/logs-2/_doc/2", json!({ "new": 1 })).await;
    assert_eq!(refused.1, "strict_dynamic_mapping_exception");

    // What would come of it can be asked beforehand.
    let simulated = api.ok("POST", "/_index_template/_simulate_index/logs-9", Value::Null).await;
    assert_eq!(simulated["template"]["settings"]["index"]["priority"], "2");
    assert_eq!(
        simulated["template"]["mappings"]["properties"]["n"],
        json!({
            "properties": { "x": { "type": "long" }, "y": { "type": "long" } },
        })
    );
    let others: Vec<&Value> =
        simulated["overlapping"].as_array().unwrap().iter().map(|o| &o["name"]).collect();
    assert_eq!(others, ["old", "any"]);

    // Nothing that is still needed or would not go together.
    let refused = api.refused("DELETE", "/_component_template/base", Value::Null).await;
    assert!(refused.2.contains("still in use by index templates [logs]"), "{refused:?}");
    for (path, body, reason) in [
        ("_index_template/other", json!({ "index_patterns": ["l*-1"], "priority": 5 }), "same priority [5]"),
        (
            "_index_template/other",
            json!({ "index_patterns": ["x"], "composed_of": ["gone"] }),
            "do not exist",
        ),
        ("_index_template/other", json!({ "index_patterns": ["x"], "data_stream": {} }), "[data_stream]"),
        ("_index_template/other", json!({}), "Required [index_patterns]"),
        ("_index_template/Other", json!({ "index_patterns": ["x"] }), "lower cased"),
        (
            "_component_template/base",
            json!({ "template": { "mappings": { "dynamic": "strict" } } }),
            "[logs]",
        ),
        (
            "_component_template/base",
            json!({ "template": { "settings": { "colour": 1 } } }),
            "unknown setting",
        ),
        (
            "_component_template/x",
            json!({ "template": { "colour": {} } }),
            "failed to parse field [template]",
        ),
        ("_template/logs", json!({ "index_patterns": ["logs-1"] }), "use composable templates"),
        ("_template/logs", json!({ "index_patterns": [] }), "index patterns are missing"),
    ] {
        let refused = api.refused("PUT", &format!("/{path}"), body.clone()).await;
        assert!(refused.0 == 400 && refused.2.contains(reason), "{path} {body}: {refused:?}");
    }
    for path in ["_index_template/gone", "_component_template/gone", "_template/gone"] {
        for method in ["GET", "HEAD", "DELETE"] {
            assert_eq!(api.call(method, &format!("/{path}"), Value::Null).await.0, 404, "{method} {path}");
        }
    }
    let no_creation = json!({ "index_patterns": ["no-*"], "priority": 9, "allow_auto_create": false });
    api.ok("PUT", "/_index_template/no", no_creation).await;
    assert_eq!(api.refused("PUT", "/no-1/_doc/1", json!({})).await.0, 404);
    api.ok("PUT", "/no-1", Value::Null).await;
    api.ok("DELETE", "/_index_template/logs,any", Value::Null).await;
    api.ok("DELETE", "/_component_template/*", Value::Null).await;

    // Hidden indexes are not meant by templates for everything.
    api.ok("PUT", "/shown", Value::Null).await;
    api.ok("PUT", "/hidden", json!({ "settings": { "hidden": true } })).await;
    assert_eq!(api.get("/shown/_mapping").await["shown"]["mappings"]["dynamic"], "false");
    assert_eq!(api.get("/hidden/_mapping").await["hidden"]["mappings"], json!({}));
}

/// Legacy templates apply together, in order.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_templates_fill_in_what_others_leave_open() {
    let api = Api::new();
    let first = json!({
        "index_patterns": ["a*"], "order": 1,
        "settings": { "priority": 1, "codec": "best_compression" },
        "mappings": { "properties": { "k": { "type": "keyword", "ignore_above": 4 }, "n": { "type": "long" } } },
        "aliases": { "x": {}, "{index}-y": {} },
    });
    let second = json!({
        "index_patterns": ["ab"], "order": 2, "settings": { "index": { "priority": 2 } },
        "mappings": { "properties": { "k": { "type": "keyword" } } },
        "aliases": { "x": { "filter": { "term": { "n": 1 } } } },
    });
    api.ok("PUT", "/_template/second", second).await;
    api.ok("PUT", "/_template/first", first).await;
    api.ok("PUT", "/ab", json!({ "mappings": { "properties": { "d": { "type": "date" } } } })).await;
    let index = api.get("/ab").await["ab"].clone();
    let fields = json!({
        "k": { "type": "keyword", "ignore_above": 4 }, "n": { "type": "long" }, "d": { "type": "date" },
    });
    assert_eq!(index["mappings"]["properties"], fields);
    assert_eq!(index["aliases"], json!({ "ab-y": {}, "x": { "filter": { "term": { "n": 1 } } } }));
    let settings = &index["settings"]["index"];
    assert_eq!((&settings["priority"], &settings["codec"]), (&json!("2"), &json!("best_compression")));
    let shown = api.get("/_template/f*,second?flat_settings=true").await;
    assert_eq!(shown["second"]["settings"], json!({ "index.priority": "2" }));
    assert_eq!(shown.as_object().unwrap().len(), 2);
}
