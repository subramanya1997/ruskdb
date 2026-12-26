//! Managing indexes through the REST API: aliases, index expressions,
//! templates, settings, and what the cluster says about itself.

mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use common::{Api, node_on};
use ruskdb_server::NodeConfig;
use serde_json::{Value, json};
use tower::ServiceExt;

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

    // A filter may call a script that is kept, also in a template.
    let source = json!({ "lang": "painless", "source": "doc['n'].value == params.n" });
    api.ok("PUT", "/_scripts/has", json!({ "script": source })).await;
    let called =
        |id: &str| json!({ "filter": { "script": { "script": { "id": id, "params": { "n": 2 } } } } });
    api.ok("PUT", "/a/_alias/called", called("has")).await;
    assert_eq!(api.found("/called/_search").await, ["a/2"]);
    let template =
        |id: &str| json!({ "index_patterns": ["t-*"], "template": { "aliases": { "ts": called(id) } } });
    api.ok("PUT", "/_index_template/t", template("has")).await;
    for (path, body) in [("/a/_alias/other", called("none")), ("/_index_template/u", template("none"))] {
        let (status, _, reason) = api.refused("PUT", path, body).await;
        assert!(status == 400 || status == 404, "{path}: {status} {reason}");
    }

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
        (
            "_index_template/other",
            json!({ "index_patterns": ["x"], "data_stream": { "colour": 1 } }),
            "failed to parse field [data_stream]",
        ),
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

#[tokio::test(flavor = "multi_thread")]
async fn settings_change_as_far_as_they_can() {
    let api = two_indexes().await;
    let mine = |answer: Value| answer["a"]["settings"].clone();
    api.ok("PUT", "/a/_settings", json!({ "index": { "priority": 4, "refresh_interval": "7s" } })).await;
    api.ok("PUT", "/a/_settings", json!({ "settings": { "index.refresh_interval": null } })).await;
    api.ok("PUT", "/a/_settings?preserve_existing=true", json!({ "priority": 9, "max_ngram_diff": 7 })).await;
    let shown =
        mine(api.get("/a/_settings/index.pr*,index.max*,index.refresh_interval?flat_settings=true").await);
    assert_eq!(
        shown,
        json!({ "index.max_ngram_diff": "7", "index.priority": "4", "index.provided_name": "a" })
    );
    assert_eq!(api.get("/_all/_settings/index.nope").await, json!({}));
    let defaults = api.get("/a?include_defaults=true&features=settings").await["a"]["defaults"].clone();
    assert_eq!(
        (&defaults["index"]["hidden"], &defaults["index"]["priority"]),
        (&json!("false"), &Value::Null)
    );

    for (bad, reason) in [
        (json!({ "colour": 1 }), "unknown setting [index.colour]"),
        (json!({ "priority": "x" }), "Failed to parse value [x] for setting [index.priority]"),
        (json!({ "refresh_interval": "5" }), "failed to parse setting [index.refresh_interval]"),
        (
            json!({ "number_of_shards": 2, "priority": 1 }),
            "Can't update non dynamic setting(s) [[index.number_of_shards]]",
        ),
        (
            json!({ "codec": "x", "priority": 1 }),
            "Can't update non dynamic setting(s) [[index.codec]] for open",
        ),
        (json!({ "timestamp_field": "n" }), "Can't update non dynamic setting(s) [[index.timestamp_field]]"),
        (json!({}), "Validation Failed: 1: no settings to update;"),
    ] {
        let refused = api.refused("PUT", "/a,b/_settings", bad.clone()).await;
        assert!(refused.0 == 400 && refused.2.starts_with(reason), "{bad}: {refused:?}");
    }
    assert_eq!(mine(api.get("/a/_settings").await)["index"]["priority"], "4", "nothing of it was done");

    // A new analyzer needs the index to be closed, or treated as if it were.
    // Documents written from then on go through it.
    let analysis = json!({ "analysis": { "analyzer": { "x": { "type": "keyword" } } } });
    assert_eq!(api.refused("PUT", "/a/_settings", analysis.clone()).await.0, 400);
    api.ok("PUT", "/a/_settings?reopen=true", analysis).await;
    api.ok("PUT", "/a/_mapping", json!({ "properties": { "t": { "type": "text", "analyzer": "x" } } })).await;
    api.ok("PUT", "/a/_doc/3", json!({ "t": "Red Fox" })).await;
    let search = json!({ "query": { "term": { "t": "Red Fox" } } });
    assert_eq!(api.ok("POST", "/a/_search", search).await["hits"]["total"]["value"], 1);

    // Mappings of several indexes, all or none.
    let new = json!({ "properties": { "t": { "type": "text" }, "m": { "type": "long" } } });
    assert_eq!(api.refused("PUT", "/*/_mapping", new).await.0, 400);
    api.ok("PUT", "/*/_mapping", json!({ "properties": { "o.m": { "type": "long" } } })).await;
    let fields = api.get("/_all/_mapping/field/*m,_i*,nope").await;
    let m = json!({ "full_name": "o.m", "mapping": { "m": { "type": "long" } } });
    assert_eq!((&fields["a"]["mappings"]["o.m"], &fields["b"]["mappings"]["o.m"]), (&m, &m));
    assert_eq!(fields["a"]["mappings"]["_id"]["full_name"], "_id");
    assert_eq!(api.refused("PUT", "/gone*/_mapping", json!({ "properties": {} })).await.0, 404);
}

/// What has been counted for a whole split is not remembered beyond a change
/// of how queries are understood.
#[tokio::test(flavor = "multi_thread")]
async fn aggregations_follow_a_changed_analyzer() {
    let api = Api::new();
    let filter = json!({ "type": "synonym", "synonyms": ["fox, vixen"] });
    let analyzer = json!({ "tokenizer": "standard", "filter": ["lowercase", "foxes"] });
    let analysis = json!({ "filter": { "foxes": filter }, "analyzer": { "wide": analyzer } });
    let mappings = json!({ "properties": { "t": { "type": "text", "analyzer": "standard" } } });
    api.ok("PUT", "/s", json!({ "settings": { "analysis": analysis }, "mappings": mappings })).await;
    api.ok("PUT", "/s/_doc/1?refresh=true", json!({ "t": "a fox" })).await;
    api.ok("PUT", "/s/_doc/2?refresh=true", json!({ "t": "a vixen" })).await;
    let aggs = json!({ "foxes": { "filter": { "match": { "t": "fox" } } } });
    let request = json!({ "size": 0, "aggs": aggs });
    let count = async || {
        api.ok("POST", "/s/_search", request.clone()).await["aggregations"]["foxes"]["doc_count"].clone()
    };
    assert_eq!(count().await, 1);
    let field = json!({ "type": "text", "analyzer": "standard", "search_analyzer": "wide" });
    api.ok("PUT", "/s/_mapping", json!({ "properties": { "t": field } })).await;
    assert_eq!(count().await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_and_blocked_indexes() {
    let api = two_indexes().await;
    api.ok("PUT", "/a/_alias/x", Value::Null).await;
    let closed = api.ok("POST", "/x/_close", Value::Null).await;
    assert_eq!(closed["indices"], json!({ "a": { "closed": true } }));
    assert_eq!(api.ok("POST", "/a/_close", Value::Null).await["indices"], json!({}));
    for (method, path) in [
        ("POST", "/a/_search"),
        ("GET", "/a/_doc/1"),
        ("PUT", "/a/_doc/1"),
        ("POST", "/x/_count"),
        ("POST", "/a/_refresh"),
    ] {
        let body = if method == "PUT" { json!({}) } else { Value::Null };
        let refused = api.refused(method, path, body).await;
        assert_eq!((refused.0, refused.1.as_str()), (400, "index_closed_exception"), "{path}");
    }
    assert_eq!(api.found("/_all/_search").await, ["b/1", "b/2"]);
    assert_eq!(api.found("/a,b/_search?ignore_unavailable=true").await, ["b/1", "b/2"]);
    let resolved = api.get("/_resolve/index/*?expand_wildcards=all").await;
    let a = json!({ "name": "a", "aliases": ["x"], "attributes": ["closed"], "mode": "standard" });
    assert_eq!(
        (&resolved["indices"][0], &resolved["aliases"][0]),
        (&a, &json!({ "name": "x", "indices": ["a"] }))
    );
    assert_eq!(api.get("/_resolve/index/*,-x").await["indices"][0]["name"], "b");
    api.ok("PUT", "/a/_settings", json!({ "codec": "best_compression" })).await;
    api.ok("POST", "/a/_open", Value::Null).await;
    assert_eq!(api.found("/a/_search").await, ["a/1", "a/2"]);

    let blocked = api.ok("PUT", "/a/_block/write", Value::Null).await;
    assert_eq!(blocked["indices"], json!([{ "name": "a", "blocked": true }]));
    let refused = api.refused("PUT", "/a/_doc/3", json!({})).await;
    assert_eq!((refused.0, refused.1.as_str()), (403, "cluster_block_exception"));
    assert_eq!(api.found("/a/_search").await.len(), 2);
    api.ok("DELETE", "/a/_block/write", Value::Null).await;
    api.ok("PUT", "/a/_doc/3", json!({ "n": 3 })).await;

    // Whoever may not change anything can still lift that.
    api.ok("PUT", "/a/_settings", json!({ "index.blocks.read_only": true })).await;
    for (method, path) in [("PUT", "/a/_settings"), ("DELETE", "/a")] {
        assert_eq!(api.refused(method, path, json!({ "priority": 1 })).await.0, 403, "{method} {path}");
    }
    api.ok("PUT", "/a/_settings", json!({ "index.blocks.read_only": null })).await;
    for (path, status) in [("nope", 400), ("read_only_allow_delete", 400)] {
        assert_eq!(api.refused("PUT", &format!("/a/_block/{path}"), Value::Null).await.0, status, "{path}");
    }
    assert_eq!(api.refused("POST", "/*/_close", Value::Null).await.0, 400);
}

/// Writers are at it on two nodes when one of them blocks the index: what
/// has been acknowledged before is there, and nothing comes after.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_gets_past_a_block() {
    let bucket = tempfile::tempdir().unwrap();
    let uri = bucket.path().to_str().unwrap();
    let a = node_on(uri, |_| {});
    let b = node_on(uri, |config| config.search.manifest_staleness = Duration::from_secs(60));
    a.ok("PUT", "/logs/_doc/first", json!({ "n": 0 })).await;
    assert_eq!(b.found("/logs/_search").await.len(), 1);
    // Writes until it is refused, and says how often that went well.
    let both_write = tokio::sync::Barrier::new(3);
    let writing = async |node: &Api, name: &str| {
        let mut written = 0;
        loop {
            let path = format!("/logs/_doc/{name}{written}");
            let (status, answer) = node.call("PUT", &path, json!({ "n": 1 })).await;
            if status != 201 {
                assert_eq!((status, &answer["error"]["type"]), (403, &json!("cluster_block_exception")));
                return written;
            }
            written += 1;
            if written == 3 {
                both_write.wait().await;
            }
        }
    };
    let blocking = async {
        both_write.wait().await;
        a.ok("PUT", "/logs/_block/write", Value::Null).await
    };
    let count = async |node: &Api| node.get("/logs/_count").await["count"].as_u64().unwrap();
    let (by_a, by_b, _) = tokio::join!(writing(&a, "a"), writing(&b, "b"), blocking);
    assert_eq!(count(&a).await, 1 + by_a + by_b);
}

#[tokio::test(flavor = "multi_thread")]
async fn names_in_any_script() {
    let bucket = tempfile::tempdir().unwrap();
    let api = node_on(bucket.path().to_str().unwrap(), |_| {});
    let path = "/test-weird-index-%E4%B8%AD%E6%96%87";
    api.ok("PUT", &format!("{path}/_doc/1"), json!({ "n": 1 })).await;
    api.ok("PUT", "/caf%C3%A9", Value::Null).await;
    assert_eq!(api.found(&format!("{path}/_search")).await, ["test-weird-index-中文/1"]);
    assert_eq!(api.found("/test-*/_search").await, ["test-weird-index-中文/1"]);
    assert_eq!(api.get(&format!("{path}/_doc/1")).await["_index"], "test-weird-index-中文");
    // The same to a reader, but another name.
    assert_eq!(api.call("HEAD", "/cafe%CC%81", Value::Null).await.0, 404);
    for bad in ["/..%2Fx", "/%2E%2E", "/a%00", "/a%0Ab", "/%C3%89", "/a%5Cb"] {
        assert_eq!(api.refused("PUT", bad, Value::Null).await.0, 400, "{bad}");
    }
    let mut folders: Vec<_> = std::fs::read_dir(bucket.path().join("indexes")).unwrap().flatten().collect();
    folders.sort_by_key(std::fs::DirEntry::file_name);
    let folders: Vec<_> = folders.iter().map(std::fs::DirEntry::file_name).collect();
    assert_eq!(folders, ["caf=c3=a9", "test-weird-index-=e4=b8=ad=e6=96=87"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn statistics_count_what_was_done() {
    let api = Api::new();
    api.ok("PUT", "/a", json!({})).await;
    api.ok("PUT", "/b", json!({})).await;
    let all = |stats: &Value| stats["_all"]["total"].clone();
    let numbers = |stats: &Value, paths: &[&str]| -> Vec<u64> {
        paths.iter().map(|path| all(stats).pointer(path).and_then(Value::as_u64).expect(path)).collect()
    };

    api.ok("PUT", "/a/_doc/1", json!({ "t": "x" })).await;
    api.ok("PUT", "/a/_doc/1", json!({ "t": "y" })).await;
    api.ok("POST", "/a/_update/1", json!({ "doc": { "t": "y" } })).await;
    api.ok("PUT", "/a/_doc/2", json!({ "t": "z" })).await;
    api.ok("DELETE", "/a/_doc/2", Value::Null).await;
    api.refused("PUT", "/a/_create/1", json!({ "t": "z" })).await;
    api.get("/a/_doc/1").await;
    api.refused("GET", "/a/_doc/9", Value::Null).await;
    api.ok("POST", "/a/_search", json!({ "stats": ["g1", "h"] })).await;
    for _ in 0..2 {
        api.ok("POST", "/a,b/_search", json!({ "size": 0 })).await;
    }
    api.ok("POST", "/a/_refresh", Value::Null).await;

    let stats = api.get("/a/_stats").await;
    assert_eq!(stats["_shards"]["failed"], 0);
    let paths =
        ["/docs/count", "/indexing/index_total", "/indexing/noop_update_total", "/indexing/delete_total"];
    assert_eq!(numbers(&stats, &paths), [1, 3, 1, 1]);
    let paths = ["/indexing/index_failed_due_to_version_conflict", "/get/exists_total", "/get/missing_total"];
    assert_eq!(numbers(&stats, &paths), [1, 1, 1]);
    let paths =
        ["/search/query_total", "/search/query_current", "/request_cache/hit_count", "/refresh/total"];
    assert_eq!(numbers(&stats, &paths), [3, 0, 1, 1]);
    assert!(stats["indices"]["a"]["total"]["search"].get("groups").is_none(), "only for those who ask");
    let loads = ["/indexing/write_load", "/indexing/recent_write_load", "/search/recent_search_load"];
    let of = |index: &str, path: &str| stats["indices"][index]["total"].pointer(path).and_then(Value::as_f64);
    for path in loads {
        assert!(of("a", path) > Some(0.0), "{path}: {stats}");
    }

    // Groups, metrics and levels.
    let stats = api.get("/_stats/search?groups=g*&level=shards").await;
    let searches = &stats["indices"]["a"]["shards"]["0"][0]["search"];
    assert_eq!(searches["groups"]["g1"]["query_total"], 1, "{stats}");
    assert!(searches["groups"].get("h").is_none());
    assert!(all(&stats).get("docs").is_none());
    assert_eq!(api.get("/_stats?level=cluster").await.get("indices"), None);
    assert!(api.get("/_stats/docs?human").await["_all"]["total"]["docs"]["total_size"].is_string());
    for bad in ["/_stats/colour", "/_stats/_all,docs", "/_stats?level=x", "/_stats/docs?groups=x"] {
        assert_eq!(api.refused("GET", bad, Value::Null).await.1, "illegal_argument_exception", "{bad}");
    }

    // Another index of the same name is another index.
    api.ok("DELETE", "/a", Value::Null).await;
    api.ok("PUT", "/a", json!({})).await;
    let stats = api.get("/a/_stats").await;
    assert_eq!(numbers(&stats, &["/indexing/index_total", "/get/total"]), [0, 0]);
    assert_eq!(loads.map(|path| all(&stats).pointer(path).unwrap().to_string()), ["0.0"; 3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_usage_tells_what_takes_up_the_space() {
    let api = Api::new();
    let fields = json!({
        "name": { "type": "text" },
        "genre": { "type": "keyword" },
        "price": { "type": "long", "doc_values": false },
        "place": { "type": "geo_point" },
        "vector": { "type": "dense_vector", "dims": 3, "similarity": "l2_norm" },
    });
    api.ok("PUT", "/a", json!({ "mappings": { "properties": fields } })).await;
    api.ok("PUT", "/b", json!({})).await;
    let doc =
        json!({ "name": "foo bar", "genre": "rock", "price": 1, "place": [1, 2], "vector": [0.1, 0.2, 0.3] });
    for id in 1..=3 {
        api.ok("PUT", &format!("/a/_doc/{id}"), doc.clone()).await;
    }

    let usage = api.ok("POST", "/*/_disk_usage?run_expensive_tasks=true", Value::Null).await;
    assert_eq!(usage["_shards"], json!({ "total": 2, "successful": 2, "failed": 0 }));
    assert_eq!((&usage["b"]["all_fields"]["total_in_bytes"], &usage["b"]["fields"]), (&json!(0), &json!({})));
    let of = |sizes: &Value| {
        let kinds = ["inverted_index/total", "points", "doc_values", "norms", "stored_fields", "knn_vectors"];
        let bytes = |kind| sizes.pointer(&format!("/{kind}_in_bytes")).and_then(Value::as_u64).unwrap();
        let bytes = kinds.map(bytes);
        assert_eq!(sizes["total_in_bytes"], bytes.iter().sum::<u64>());
        bytes
    };
    let (fields, all) = (&usage["a"]["fields"], of(&usage["a"]["all_fields"]));
    for (name, kinds) in [
        ("name", [1, 0, 0, 1, 0, 0]),
        ("genre", [1, 0, 1, 0, 0, 0]),
        ("price", [0, 1, 0, 0, 0, 0]),
        ("place", [0, 1, 1, 0, 0, 0]),
        ("vector", [0, 0, 0, 0, 0, 1]),
        ("_id", [1, 0, 0, 0, 0, 0]),
        ("_source", [0, 0, 0, 0, 1, 0]),
    ] {
        assert_eq!(of(&fields[name]).map(|bytes| bytes.min(1)), kinds, "{name}: {}", fields[name]);
    }
    let mut sums = [0; 6];
    for sizes in fields.as_object().unwrap().values() {
        sums.iter_mut().zip(of(sizes)).for_each(|(sum, bytes)| *sum += bytes);
    }
    assert_eq!(sums, all);
    assert!(usage["a"]["store_size_in_bytes"].as_u64() > Some(all.iter().sum()));
    assert!(usage["a"]["store_size"].is_string());

    let brief = api.get("/a/_disk_usage").await;
    assert_eq!(brief["total"], all.iter().sum::<u64>());
    assert_eq!((&brief["vectors"], &brief["store"]), (&json!(all[5]), &json!(all[4])));

    for bad in ["", "?run_expensive_tasks=false", "?run_expensive_tasks=true&deep=1"] {
        let path = format!("/a/_disk_usage{bad}");
        assert_eq!(api.refused("POST", &path, Value::Null).await.1, "illegal_argument_exception", "{bad}");
    }
    // Those that are closed take up space as well.
    api.ok("POST", "/b/_close", Value::Null).await;
    let usage = api.ok("POST", "/b*/_disk_usage?run_expensive_tasks=true", Value::Null).await;
    assert_eq!((&usage["_shards"]["total"], usage["b"].is_object()), (&json!(1), true));
    let missing = api.refused("POST", "/x*/_disk_usage?run_expensive_tasks=true", Value::Null).await;
    assert_eq!(missing.1, "index_not_found_exception");
}

#[tokio::test(flavor = "multi_thread")]
async fn splits_are_the_segments_of_the_one_shard() {
    let api = Api::new();
    api.ok("PUT", "/a/_doc/1", json!({ "t": "x" })).await;
    api.ok("PUT", "/a/_doc/2", json!({ "t": "x" })).await;
    api.ok("DELETE", "/a/_doc/2", Value::Null).await;
    let answer = api.get("/a/_segments").await;
    let shard = &answer["indices"]["a"]["shards"]["0"][0];
    let docs: Vec<(u64, u64)> = shard["segments"]
        .as_object()
        .unwrap()
        .values()
        .map(|split| (split["num_docs"].as_u64().unwrap(), split["deleted_docs"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        docs.iter().map(|(docs, _)| docs).sum::<u64>() - docs.iter().map(|(_, gone)| gone).sum::<u64>(),
        1
    );
    assert_eq!(shard["num_search_segments"], docs.len());
    for path in ["/_segments", "/_recovery", "/a/_recovery", "/_shard_stores", "/a/_shard_stores"] {
        assert!(api.get(path).await.is_object(), "{path}");
    }
    for path in ["/nope/_segments", "/nope/_recovery", "/nope/_shard_stores"] {
        assert_eq!(api.refused("GET", path, Value::Null).await.1, "index_not_found_exception", "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tables_for_people_and_programs() {
    let api = Api::new();
    api.ok("PUT", "/logs", json!({ "aliases": { "all": { "filter": { "match_all": {} } }, "b": {} } })).await;
    api.ok("PUT", "/logs/_doc/1", json!({ "t": "x" })).await;
    api.ok("PUT", "/shut", json!({ "settings": { "number_of_replicas": 0 } })).await;
    api.ok("POST", "/shut/_close", Value::Null).await;
    api.ok(
        "PUT",
        "/_component_template/c",
        json!({ "template": { "mappings": { "properties": { "f": { "type": "long" } } } } }),
    )
    .await;
    api.ok(
        "PUT",
        "/_index_template/t",
        json!({ "index_patterns": ["t*", "u"], "composed_of": ["c"], "priority": 7 }),
    )
    .await;

    let table = async |path: &str| api.text("GET", path, "").await.1;
    assert_eq!(
        table("/_cat/indices?h=index,status,docs.count,rep&s=index").await,
        "logs open  1 1\nshut close   0\n"
    );
    assert_eq!(table("/_cat/indices/shut,logs?h=i,dc&s=i:desc&v").await, "i    dc\nshut   \nlogs  1\n");
    assert_eq!(table("/_cat/indices/no*").await, "");
    assert_eq!(table("/_cat/indices?health=red").await, "");
    assert_eq!(table("/_cat/aliases?s=alias").await, "all logs * - - -\nb   logs - - - -\n");
    assert_eq!(table("/_cat/aliases/*,-b?h=alias").await, "all\n");
    assert_eq!(table("/_cat/count/logs,shut?ignore_unavailable&h=count").await, "1\n");
    assert_eq!(table("/_cat/templates").await, "t [t*, u] 7  [c]\n");
    assert_eq!(table("/_cat/component_templates").await, "c  0 1 0 0 [t]\n");
    assert_eq!(table("/_cat/shards/logs?h=index,shard,prirep,state,docs").await, "logs 0 p STARTED 1\n");
    assert_eq!(table("/_cat/segments/logs?h=index,docs.count").await, "logs 1\n");
    assert_eq!(table("/_cat/health?ts=false&h=cluster,status,shards").await, "ruskdb green 2\n");

    let rows =
        api.get("/_cat/indices/logs?format=json&bytes=b&h=index,docs.count,store.size,splits,error").await;
    let row = &rows[0];
    assert_eq!(
        (&row["index"], &row["docs.count"], &row["error"]),
        (&json!("logs"), &json!("1"), &Value::Null)
    );
    assert!(row["store.size"].as_str().unwrap().parse::<u64>().unwrap() > 0);

    // Every table explains itself, and has as many cells as columns.
    let paths = table("/_cat").await;
    for path in paths.lines().filter(|path| !path.contains('{')) {
        let help = table(&format!("{path}?help")).await;
        assert!(
            !help.is_empty() && help.lines().all(|line| line.matches(" | ").count() == 2),
            "{path}: {help}"
        );
        let (status, rows) = api.call("GET", &format!("{path}?format=json&h=*"), Value::Null).await;
        assert_eq!(status, 200, "{path}: {rows}");
        for row in rows.as_array().unwrap() {
            assert_eq!(row.as_object().unwrap().len(), help.lines().count(), "{path}: {row}");
        }
    }
    let (status, ..) = api.refused("GET", "/_cat/indices/nope", Value::Null).await;
    assert_eq!(status, 404);
    for bad in ["/_cat/indices?s=nope", "/_cat/indices?health=blue", "/_cat/shards?v=maybe"] {
        assert_eq!(api.refused("GET", bad, Value::Null).await.0, 400, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn health_is_waited_for_and_truthful() {
    let api = Api::new();
    api.ok("PUT", "/a", json!({})).await;
    let health = api.get("/_cluster/health/a?level=shards&wait_for_status=yellow&timeout=1ms").await;
    assert_eq!((&health["status"], &health["timed_out"]), (&json!("green"), &json!(false)));
    assert_eq!(health["indices"]["a"]["shards"]["0"]["primary_active"], true);

    // An index that is still to come.
    let create = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        api.ok("PUT", "/later", json!({})).await
    };
    let (health, _) = tokio::join!(api.get("/_cluster/health/later?timeout=20s"), create);
    assert_eq!((&health["status"], &health["active_shards"]), (&json!("green"), &json!(1)));

    for (path, shards) in
        [("nope", 0), ("a?wait_for_nodes=2", 1), ("a,nope", 1), ("*?wait_for_active_shards=9", 2)]
    {
        let sign = if path.contains('?') { '&' } else { '?' };
        let (status, health) =
            api.call("GET", &format!("/_cluster/health/{path}{sign}timeout=1ms"), Value::Null).await;
        assert_eq!((status, &health["timed_out"]), (408, &json!(true)), "{path}: {health}");
        assert_eq!(health["active_shards"], shards, "{path}: {health}");
    }

    let manifest = "indexes/broken/manifest/00000000000000000001.json";
    api.node.storage.put(manifest, "{\"cut".into()).await.unwrap();
    api.node.metastore.names_changed();
    let health = api.get("/_cluster/health?level=indices").await;
    assert_eq!((&health["status"], &health["unassigned_shards"]), (&json!("red"), &json!(1)));
    assert_eq!(health["indices"]["broken"]["status"], "red");
    assert_eq!(api.get("/_cluster/stats").await["status"], "red");
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_of_the_cluster_reach_other_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().to_str().unwrap();
    let (a, b) = (node_on(bucket, |_| {}), node_on(bucket, |_| {}));
    let change = json!({
        "persistent": { "action": { "destructive_requires_name": false } },
        "transient": { "action.auto_create_index": "-x*,+*" },
    });
    let answer = a.ok("PUT", "/_cluster/settings?flat_settings", change).await;
    assert_eq!(answer["persistent"], json!({ "action.destructive_requires_name": "false" }));
    assert_eq!(answer["transient"], json!({ "action.auto_create_index": "-x*,+*" }));
    assert_eq!(a.refused("PUT", "/x1/_doc/1", json!({})).await.0, 404);
    a.ok("PUT", "/y1/_doc/1", json!({})).await;

    let seen = b.get("/_cluster/settings?include_defaults").await;
    assert_eq!(seen["persistent"], json!({ "action": { "destructive_requires_name": "false" } }));
    assert_eq!(
        (&seen["transient"], &seen["defaults"]["action"]),
        (&json!({}), &json!({ "auto_create_index": "true" }))
    );
    b.ok("DELETE", "/y*", Value::Null).await;
    b.ok("PUT", "/_cluster/settings", json!({ "persistent": { "action.*": null } })).await;
    assert_eq!(a.refused("DELETE", "/*", Value::Null).await.0, 400);

    for bad in [
        Value::Null,
        json!({}),
        json!({ "persistent": { "colour": 1 } }),
        json!({ "colour": {} }),
        json!({ "persistent": { "cluster.name": "x" } }),
    ] {
        assert_eq!(a.refused("PUT", "/_cluster/settings", bad.clone()).await.0, 400, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_have_as_many_buckets_as_the_cluster_allows() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().to_str().unwrap();
    let (a, b) = (node_on(bucket, |_| {}), node_on(bucket, |_| {}));
    let mapping = json!({ "properties": { "w": { "type": "keyword" }, "n": { "type": "long" } } });
    a.ok("PUT", "/words", json!({ "mappings": mapping })).await;
    for n in 0..4 {
        a.ok("PUT", &format!("/words/_doc/{n}?refresh"), json!({ "w": format!("w{n}"), "n": n / 2 })).await;
    }
    let most = async |most: Value| {
        a.ok("PUT", "/_cluster/settings", json!({ "persistent": { "search.max_buckets": most } })).await;
    };
    // Four words, and one number in each of them.
    let words = json!({ "terms": { "field": "w" }, "aggs": { "n": { "terms": { "field": "n" } } } });
    let search = json!({ "size": 0, "aggs": { "words": words, "all": { "max": { "field": "n" } } } });
    for (limit, fits) in [(json!(7), false), (json!(8), true), (json!(0), false), (json!(null), true)] {
        most(limit.clone()).await;
        let (status, answer) = b.call("POST", "/words/_search?request_cache=false", search.clone()).await;
        assert_eq!(status < 300, fits, "{limit}: {answer}");
        if !fits {
            let cause = &answer["error"]["caused_by"];
            assert_eq!(
                (&cause["type"], &cause["max_buckets"]),
                (&json!("too_many_buckets_exception"), &limit)
            );
        }
    }
    most(json!(0)).await;
    b.ok("POST", "/words/_search", json!({ "aggs": { "all": { "max": { "field": "n" } } } })).await;
    most(json!(null)).await;

    // Reading counts from the dictionary changes no answer, only the way.
    let ask = json!({ "size": 0, "profile": true, "aggs": { "words": { "terms": { "field": "w" } } } });
    let mut answers = Vec::new();
    for (allowed, way) in [
        (json!(false), "GlobalOrdinalsStringTermsAggregator"),
        (json!(null), "StringTermsAggregatorFromFilters"),
    ] {
        let settings = json!({ "search.aggs.rewrite_to_filter_by_filter": allowed });
        a.ok("PUT", "/_cluster/settings", json!({ "persistent": settings })).await;
        let answer = b.ok("POST", "/words/_search", ask.clone()).await;
        assert_eq!(answer["profile"]["shards"][0]["aggregations"][0]["type"], way);
        answers.push(answer["aggregations"].clone());
    }
    assert_eq!(answers[0], answers[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_state_shows_only_what_was_asked_for() {
    let api = Api::new();
    api.ok("PUT", "/a", json!({ "aliases": { "x": {} }, "settings": { "index.blocks.read_only": true } }))
        .await;
    api.ok("PUT", "/b", json!({ "mappings": { "properties": { "n": { "type": "long" } } } })).await;
    let state = api.get("/_cluster/state").await;
    let id = state["master_node"].as_str().unwrap();
    assert_eq!(state["nodes"][id]["name"], "ruskdb");
    assert_eq!(state["metadata"]["indices"]["a"]["aliases"], json!(["x"]));
    assert_eq!(state["metadata"]["indices"]["b"]["mappings"]["_doc"]["properties"]["n"]["type"], "long");
    let blocks = json!({ "indices": { "a": { "5": {
        "description": "index read-only (api)", "retryable": false, "levels": ["write", "metadata_write"],
    } } } });
    assert_eq!(state["blocks"], blocks);
    assert_eq!(state["routing_nodes"]["nodes"][id].as_array().unwrap().len(), 2);

    let some = api.get("/_cluster/state/routing_table,colour/b,nope").await;
    let names: Vec<&String> = some.as_object().unwrap().keys().collect();
    assert_eq!(names, ["cluster_name", "cluster_uuid", "routing_table"]);
    assert_eq!(some["routing_table"]["indices"].as_object().unwrap().len(), 1);
    assert_eq!(api.get("/_cluster/pending_tasks").await, json!({ "tasks": [] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_tells_about_itself() {
    let api = node_on("memory://", |config| config.http_address = Some("10.0.0.7:9200".into()));
    api.ok("PUT", "/a/_doc/1", json!({ "t": "x" })).await;
    let id = &api.node.identity.id;
    let info = api.get("/_nodes").await;
    assert_eq!(info["nodes"][id]["http"]["publish_address"], "10.0.0.7:9200");
    assert_eq!(info["nodes"][id]["aggregations"]["ip_range"], json!({ "types": ["ip"] }));
    let http = api.get("/_nodes/http").await;
    assert!(http["nodes"][id].get("os").is_none() && http["nodes"][id].get("http").is_some());
    assert_eq!(api.get("/_nodes/elsewhere").await["nodes"], json!({}));
    let settings = api.get("/_nodes/_local/settings?flat_settings").await;
    assert_eq!(settings["nodes"][id]["settings"]["node.name"], "ruskdb");

    let stats = api.get("/_nodes/stats/indices/docs,store?level=indices").await;
    let indices = &stats["nodes"][id]["indices"];
    assert_eq!(
        (&indices["docs"]["count"], &indices["indices"]["a"]["docs"]["count"]),
        (&json!(1), &json!(1))
    );
    assert!(indices.get("search").is_none());
    let disk = &api.get("/_nodes/stats/fs").await["nodes"][id]["fs"];
    assert_eq!(disk["data"][0]["available_in_bytes"].is_u64(), disk["total"]["free_in_bytes"].is_u64());
    assert!(disk["total"]["total_in_bytes"].as_u64() >= disk["total"]["free_in_bytes"].as_u64(), "{disk}");
    for bad in ["colour", "jvm", "os/docs", "indices/colour", "_all,os", "indices?level=x", "breaker"] {
        let path = format!("/_nodes/stats/{bad}");
        assert_eq!(api.refused("GET", &path, Value::Null).await.1, "illegal_argument_exception", "{bad}");
    }

    let all = api.get("/_nodes/stats?level=indices&human").await;
    let all = &all["nodes"][id];
    for (metric, least) in [
        ("/allocations/shards", 1),
        ("/allocations/current_disk_usage_in_bytes", 100),
        ("/indexing_pressure/memory/total/all_in_bytes", 9),
        ("/indices/mappings/total_count", 1),
        ("/indices/indices/a/mappings/total_estimated_overhead_in_bytes", 10),
        ("/process/open_file_descriptors", 1),
        ("/thread_pool/search/threads", 1),
    ] {
        assert!(all.pointer(metric).and_then(Value::as_u64) >= Some(least), "{metric}: {all}");
    }
    for (metric, expected) in [
        // Nothing is being written, and nobody waits.
        ("/indexing_pressure/memory/current/all_in_bytes", json!(0)),
        ("/thread_pool/search/queue", json!(0)),
        ("/repositories", json!({})),
        ("/transport/rx_size", json!("0b")),
    ] {
        assert_eq!(all.pointer(metric), Some(&expected), "{metric}: {all}");
    }
    let known: Vec<&String> = all["thread_pool"].as_object().unwrap().keys().collect();
    assert_eq!(known, ["search"]);
    let buffer = &api.get("/_nodes/indices?human").await["nodes"][id];
    assert!(buffer["total_indexing_buffer"].is_u64() && buffer["total_indexing_buffer_in_bytes"].is_string());
    let info = api.get("/_info/http,script").await;
    assert_eq!(info["http"], json!({ "current_open": 0, "total_opened": 0 }));
    assert!(info["script"]["compilations"].is_u64() && info.get("thread_pool").is_none());

    let mapping = json!({ "mappings": {
        "runtime": { "t": { "type": "long", "script": "emit(doc['n'].value)" } },
        "properties": { "t": { "type": "text", "analyzer": "french" } },
    } });
    api.ok("PUT", "/b", mapping).await;
    let stats = api.get("/_cluster/stats").await;
    let known = &stats["indices"]["mappings"];
    assert_eq!((&known["total_field_count"], &known["source_modes"]), (&json!(3), &json!({ "stored": 2 })));
    let runtime = &known["runtime_field_types"][0];
    assert_eq!((&runtime["shadowed_count"], &runtime["doc_total"]), (&json!(1), &json!(1)));
    let french = json!([{ "name": "french", "count": 1, "index_count": 1 }]);
    assert_eq!(stats["indices"]["analysis"]["built_in_analyzers"], french);
    assert!(stats["nodes"]["process"]["open_file_descriptors"]["max"].is_u64(), "{stats}");

    let tasks = api.get("/_tasks?group_by=none").await;
    assert_eq!(tasks["tasks"][0]["node"], id.as_str());
    assert_eq!(api.get("/_tasks?actions=*search").await["nodes"], json!({}));
    assert_eq!(api.refused("GET", "/_tasks/x:1", Value::Null).await.0, 404);
    assert_eq!(api.refused("POST", "/_tasks/x/_cancel", Value::Null).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn statistics_do_not_ask_the_bucket_about_every_index() {
    let api = node_on("memory://", |config| config.search.manifest_staleness = Duration::from_millis(200));
    for n in 0..20 {
        api.ok("PUT", &format!("/i{n}"), json!({})).await;
    }
    let ask = async || {
        for path in ["/_nodes/stats", "/_cluster/stats", "/_cat/nodes?format=json"] {
            api.get(path).await;
        }
    };
    ask().await;
    let before = api.node.storage.stats();
    tokio::time::sleep(Duration::from_millis(300)).await;
    ask().await;
    let after = api.node.storage.stats();
    assert_eq!(after.lists, before.lists);
    // What is registered for the cluster is one object.
    assert!(after.gets - before.gets < 10, "{before:?} {after:?}");
    api.ok("PUT", "/i7/_doc/1", json!({ "n": 1 })).await;
    assert_eq!(api.get("/_cluster/stats").await["indices"]["docs"]["count"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_elasticsearch_only_for_those_who_say_so() {
    for posing in [false, true] {
        let api = node_on("memory://", |config| config.es_compatible_info = posing);
        for path in ["/", "/nope"] {
            let request = Request::builder().uri(path).body(Body::empty()).unwrap();
            let response = api.router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.headers().contains_key("x-elastic-product"), posing, "{path}");
        }
        let info = api.get("/").await;
        let number = info["version"]["number"].as_str().unwrap();
        assert_eq!(number.starts_with('9'), posing, "{info}");
        assert_eq!(info["version"]["compatible_version"], "9.0.0");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_learn_nothing_from_probes() {
    let key = "a-key-for-the-admin";
    let api = node_on("memory://", |config| config.admin_key = Some(key.into()));
    let ask = async |path: &str, key: Option<&str>| {
        let mut request = Request::builder().uri(path);
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let response = api.router.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let up = json!({ "cluster_name": "ruskdb", "status": "green", "number_of_nodes": 1 });
    for key in [None, Some("wrong")] {
        assert_eq!(ask("/_cluster/health", key).await, (200, up.clone()));
        assert_eq!(ask("/_cluster/health?level=indices", key).await.0, 401);
        assert_eq!(ask("/", key).await.1.get("cluster_uuid"), None);
        for path in
            ["/_cluster/health/_all", "/_cluster/state", "/_cat/indices", "/_nodes", "/_tasks", "/_stats"]
        {
            assert_eq!(ask(path, key).await.0, 401, "{path}");
        }
    }
    assert_eq!(ask("/_cluster/health", Some(key)).await.1["active_shards"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn small_print() {
    let api = Api::new();
    // Routing for one purpose counts wherever it stands.
    for (alias, body) in
        [("a", r#"{"routing":"r","index_routing":"i"}"#), ("b", r#"{"index_routing":"i","routing":"r"}"#)]
    {
        api.call("PUT", "/x", Value::Null).await;
        let (status, answer) = api.text("PUT", &format!("/x/_alias/{alias}"), body).await;
        assert_eq!(status, 200, "{answer}");
        let known = api.get(&format!("/_alias/{alias}")).await;
        assert_eq!(known["x"]["aliases"][alias], json!({ "index_routing": "i", "search_routing": "r" }));
    }
    // Something has to be there after all.
    let path = "/nope/_mapping?ignore_unavailable=true";
    assert_eq!(api.get(path).await, json!({}));
    assert_eq!(api.refused("GET", &format!("{path}&allow_no_indices=false"), Value::Null).await.0, 404);
    for setting in ["soft_deletes.enabled", "translog.retention.age"] {
        let body = json!({ "settings": { "index": { setting: "false" } } });
        assert_eq!(api.refused("PUT", "/y", body).await.0, 400, "{setting}");
    }
    let recovery = api.get("/x/_recovery?human").await;
    assert!(recovery["x"]["shards"][0]["start_time"].as_str().unwrap().starts_with("20"), "{recovery}");
    assert_eq!(api.get("/_recovery?active_only").await, json!({}));
    // A closed index is one that a node holds, too.
    api.ok("POST", "/x/_close", Value::Null).await;
    assert!(api.get("/_recovery").await["x"].is_object());
    assert_eq!(api.get("/x*/_recovery?expand_wildcards=open").await, json!({}));
    assert_eq!(api.text("GET", "/_cat/recovery/x*?h=index", "").await.1.trim(), "x");
}

#[tokio::test(flavor = "multi_thread")]
async fn aliases_roll_over_to_new_indexes() {
    let bucket = tempfile::tempdir().unwrap();
    let on_disk = format!("file://{}", bucket.path().display());
    let (api, other) = (node_on(&on_disk, |_| {}), node_on(&on_disk, |_| {}));
    let template = json!({ "index_patterns": ["log-*"], "template": { "aliases": { "all": {} } } });
    api.ok("PUT", "/_index_template/logs", template).await;
    let filter = json!({ "term": { "level": "error" } });
    api.ok("PUT", "/log-1", json!({ "aliases": { "now": { "filter": filter } } })).await;
    api.ok("PUT", "/log-1/_doc/1?refresh=true", json!({ "level": "error" })).await;

    // Not yet, or not really.
    let answer =
        api.ok("POST", "/now/_rollover", json!({ "conditions": { "max_docs": 2, "max_age": "1d" } })).await;
    assert_eq!(answer["rolled_over"], false);
    assert_eq!(answer["conditions"], json!({ "[max_docs: 2]": false, "[max_age: 1d]": false }));
    let conditions = json!({ "conditions": { "max_docs": "1", "min_age": "7d", "max_size": "1kb" } });
    assert_eq!(api.ok("POST", "/now/_rollover", conditions).await["rolled_over"], false);
    let answer = api.ok("POST", "/now/_rollover?dry_run=true", Value::Null).await;
    assert_eq!((&answer["new_index"], &answer["rolled_over"]), (&json!("log-000002"), &json!(false)));
    assert_eq!(api.call("HEAD", "/log-000002", Value::Null).await.0, 404);

    // Several nodes at once: one of them does it.
    let conditions = json!({ "conditions": { "max_primary_shard_docs": 1, "min_docs": 1 } });
    let roll = |api: &Api| {
        let router = api.router.clone();
        let body = conditions.to_string();
        async move {
            let request = Request::post("/now/_rollover").body(Body::from(body)).unwrap();
            let response = router.oneshot(request).await.unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()["rolled_over"] == true
        }
    };
    let (a, b, c) = tokio::join!(roll(&api), roll(&other), roll(&api));
    assert_eq!([a, b, c].iter().filter(|done| **done).count(), 1);
    // The new index hides what the old one did, and has the aliases of its
    // template, which stay with the old one too.
    let expected = json!({ "log-000002": { "aliases": { "now": { "filter": filter } } } });
    assert_eq!(other.get("/_alias/now").await, expected);
    assert_eq!(other.get("/_alias/all").await.as_object().unwrap().len(), 2);
    other.ok("PUT", "/now/_doc/2?refresh=true", json!({ "level": "error" })).await;
    assert_eq!(other.found("/now/_search").await, ["log-000002/2"]);

    // With a write index the old one goes on being searched.
    let dated = "/%3Cw-%7Bnow%2Fy%7Byyyy%7D%7D-7%3E";
    let first = api.ok("PUT", dated, json!({ "aliases": { "w": { "is_write_index": true } } })).await;
    let first = first["index"].as_str().unwrap();
    let second = format!("{}-000008", first.strip_suffix("-7").unwrap());
    let answer = api.ok("POST", "/w/_rollover", json!({ "settings": { "refresh_interval": "9s" } })).await;
    assert_eq!((&answer["old_index"], &answer["new_index"]), (&json!(first), &json!(second)));
    let settings = api.get(&format!("/{second}/_settings?flat_settings")).await;
    let settings = &settings[&second]["settings"];
    assert_eq!(settings["index.provided_name"], "<w-{now/y{yyyy}}-000008>");
    assert_eq!(settings["index.refresh_interval"], "9s");
    let expected = json!({
        first: { "aliases": { "w": { "is_write_index": false } } },
        &second: { "aliases": { "w": { "is_write_index": true } } },
    });
    assert_eq!(api.get("/_alias/w").await, expected);

    api.ok("PUT", "/plain", json!({ "aliases": { "p": {}, "none": { "is_write_index": false } } })).await;
    let (max, min) = (json!({ "conditions": { "max": 1 } }), json!({ "conditions": { "min_docs": 1 } }));
    let unit = json!({ "conditions": { "max_size": "5" } });
    for (path, body, status, reason) in [
        ("/nope/_rollover", Value::Null, 404, "rollover target [nope] does not exist"),
        ("/plain/_rollover", Value::Null, 400, "[concrete index]"),
        ("/none/_rollover", Value::Null, 400, "does not point to a write index"),
        ("/p/_rollover", Value::Null, 400, "does not match pattern"),
        ("/p/_rollover/log-1", Value::Null, 400, "already exists"),
        ("/p/_rollover/all?dry_run=true", Value::Null, 400, "already exists as alias"),
        ("/p/_rollover/Bad", Value::Null, 400, "must be lowercase"),
        ("/p/_rollover/q?lazy=true", Value::Null, 400, "data stream"),
        ("/p/_rollover/q", max, 400, "failed to parse field [conditions]"),
        ("/p/_rollover/q", min, 400, "at least one max_* rollover condition"),
        ("/p/_rollover/q", unit, 400, "failed to parse field [conditions]"),
        ("/p/_rollover/q", json!({ "nope": 1 }), 400, "unknown field [nope]"),
    ] {
        let refused = api.refused("POST", path, body).await;
        assert!(refused.0 == status && refused.2.contains(reason), "{path}: {refused:?}");
    }
    assert_eq!(api.get("/_alias/p").await["plain"]["aliases"]["p"], json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_of_an_index_are_of_their_own() {
    let bucket = tempfile::tempdir().unwrap();
    let on_disk = format!("file://{}", bucket.path().display());
    let (api, other) = (node_on(&on_disk, |_| {}), node_on(&on_disk, |_| {}));
    let mappings = json!({ "properties": { "n": { "type": "long" }, "t": { "type": "text" } } });
    let settings = json!({ "number_of_shards": 4, "max_result_window": 77 });
    api.ok("PUT", "/from", json!({ "mappings": mappings, "settings": settings, "aliases": { "f": {} } }))
        .await;
    for round in 0..3 {
        let write = |id: u32| {
            let doc = json!({ "n": id + 100 * round, "t": "word" });
            format!("{}\n{doc}\n", json!({ "index": { "_id": id.to_string() } }))
        };
        let delete = json!({ "delete": { "_id": round.to_string() } });
        let lines: String = (0..20).map(write).chain([format!("{delete}\n")]).collect();
        let (status, answer) = api.text("POST", "/from/_bulk", lines).await;
        assert!(status == 200 && answer.contains("\"errors\":false"), "{answer}");
    }
    api.ok("POST", "/from/_refresh", Value::Null).await;
    let (status, kind, _) = api.refused("PUT", "/from/_clone/to", Value::Null).await;
    assert_eq!((status, kind.as_str()), (500, "illegal_state_exception"));
    api.ok("PUT", "/from/_block/write", Value::Null).await;

    // Everything about every document, and what a search finds.
    let ids: Vec<String> = (0..20).map(|id| id.to_string()).chain(["new".into()]).collect();
    let content = async |api: &Api, index: &str| -> (Vec<Value>, Vec<String>) {
        let answer = api.ok("POST", &format!("/{index}/_mget"), json!({ "ids": ids })).await;
        let part = |doc: &Value| json!([doc["_id"], doc["_version"], doc["_seq_no"], doc["_source"]]);
        let docs = answer["docs"].as_array().unwrap().iter().map(part).collect();
        let query = json!({ "query": { "match": { "t": "word" } }, "size": 77, "sort": "n" });
        let hits = api.ok("POST", &format!("/{index}/_search"), query).await["hits"]["hits"].take();
        let id = |hit: &Value| hit["_id"].as_str().unwrap().to_string();
        (docs, hits.as_array().unwrap().iter().map(id).collect())
    };
    let before = content(&api, "from").await;
    assert_eq!((before.0[7][1].as_u64(), before.1.len()), (Some(3), 19));
    let body = json!({ "aliases": { "g": {} }, "settings": { "index.blocks.write": null } });
    api.ok("PUT", "/from/_clone/to", body).await;
    let half = json!({ "settings": { "number_of_shards": 2 } });
    api.ok("POST", "/from/_shrink/half", half).await;
    api.ok("POST", "/from/_split/more", json!({ "settings": { "number_of_shards": 8 } })).await;
    let of = async |index: &str| api.get(&format!("/{index}?flat_settings")).await[index].clone();
    let copy = of("to").await;
    assert_eq!((&copy["mappings"], &copy["aliases"]), (&mappings, &json!({ "g": {} })));
    assert_eq!(copy["settings"]["index.max_result_window"], "77");
    assert_eq!(copy["settings"]["index.blocks.write"], Value::Null);
    assert_ne!(copy["settings"]["index.uuid"], of("from").await["settings"]["index.uuid"]);
    for (index, shards) in [("half", "2"), ("more", "8"), ("to", "4")] {
        assert_eq!(of(index).await["settings"]["index.number_of_shards"], shards, "{index}");
        assert_eq!(content(&other, index).await, before, "{index}");
    }
    assert_eq!(api.refused("PUT", "/half/_doc/1", json!({ "n": 1 })).await.0, 403);

    // The copy lives on without the original, and changes on its own.
    api.ok("DELETE", "/from", Value::Null).await;
    let fresh = node_on(&on_disk, |_| {});
    assert_eq!(content(&fresh, "to").await, before);
    other.ok("PUT", "/to/_doc/new", json!({ "n": -1, "t": "word" })).await;
    other.ok("DELETE", "/to/_doc/7", Value::Null).await;
    other.ok("POST", "/to/_forcemerge?max_num_segments=1", Value::Null).await;
    let after = content(&fresh, "to").await;
    assert_eq!((after.1.len(), &after.1[0]), (19, &"new".to_string()));
    assert_eq!((&after.0[7][1], &after.0[8]), (&Value::Null, &before.0[8]));
    assert_eq!(content(&fresh, "half").await, before);

    let (one, three) =
        (json!({ "settings": { "number_of_shards": 1 } }), json!({ "settings": { "number_of_shards": 3 } }));
    for (path, body, status, reason) in [
        ("/half/_clone/to", Value::Null, 400, "already exists"),
        ("/half/_clone/half", Value::Null, 400, "already exists"),
        ("/half/_clone/g", Value::Null, 400, "already exists as alias"),
        ("/half/_clone/Bad", Value::Null, 400, "must be lowercase"),
        ("/g/_clone/x", Value::Null, 404, "no such index [g]"),
        ("/half/_clone/x", one.clone(), 400, "must be the same as"),
        ("/half/_shrink/x", three.clone(), 400, "must be less that"),
        ("/half/_split/x", three, 400, "must be a factor of"),
        ("/half/_split/x", Value::Null, 400, "number_of_shards is required"),
        ("/half/_clone/x", json!({ "mappings": {} }), 400, "unknown field [mappings]"),
        ("/half/_shrink/x", json!({ "max_primary_shard_size": "1gb" }), 400, "not supported"),
        ("/half/_clone/x", json!({ "settings": { "timestamp_field": "n" } }), 400, "timestamp_field"),
    ] {
        let refused = api.refused("PUT", path, body).await;
        assert!(refused.0 == status && refused.2.contains(reason), "{path}: {refused:?}");
    }
    assert_eq!(api.call("HEAD", "/x", Value::Null).await.0, 404);
    assert_eq!(api.get("/_alias/g").await, json!({ "to": { "aliases": { "g": {} } } }));
}

#[tokio::test(flavor = "multi_thread")]
async fn names_that_start_with_a_dot() {
    let api = Api::new();
    let first = |name: &str| {
        format!(
            "Index [{name}] name begins with a dot (.), which is deprecated, and will not be allowed in a future \
             Elasticsearch version."
        )
    };
    let second = |name: &str| {
        format!(
            "index name [{name}] starts with a dot '.', in the next major version, index names starting with a \
             dot are reserved for hidden indices and system indices"
        )
    };
    let hidden = json!({ "settings": { "hidden": true } });
    let product = ("x-elastic-product-origin", "kibana");
    assert_eq!(api.warnings("PUT", "/.hidden", hidden.clone(), &[]).await, [first(".hidden")]);
    assert!(api.warnings("PUT", "/.theirs", hidden, &[product]).await.is_empty());
    let document = json!({ "a": 1 });
    let told = api.warnings("PUT", "/.shown/_doc/1", document.clone(), &[]).await;
    assert_eq!(told, [first(".shown"), second(".shown")]);
    assert!(api.warnings("PUT", "/.shown/_doc/2", document.clone(), &[]).await.is_empty());
    let lines = "{\"index\":{\"_index\":\"...\"}}\n{\"a\":1}\n";
    api.text("POST", "/_bulk", lines).await;
    api.ok("PUT", "/plain/_doc/1", document).await;

    // Only hidden ones are passed over, and patterns with a dot find these.
    for (pattern, expected) in [
        ("*", &["...", ".shown", "plain"][..]),
        (".*", &["...", ".hidden", ".shown", ".theirs"]),
        ("*h*", &[".shown"]),
        (".s*,p*", &[".shown", "plain"]),
        ("_all", &["...", ".shown", "plain"]),
    ] {
        let found = api.get(&format!("/{pattern}/_settings")).await;
        assert_eq!(found.as_object().unwrap().keys().collect::<Vec<_>>(), expected, "{pattern}");
    }
    for name in [".", "..", "%2e%2e", ".%2f..", "..%5c"] {
        assert_eq!(api.call("PUT", &format!("/{name}"), Value::Null).await.0 / 100, 4, "{name}");
    }

    // Another node finds the same, and all of it can go again.
    let folders = api.node.storage.list("indexes", None).await.unwrap();
    assert!(folders.iter().all(|object| !object.path.contains("/.")), "{folders:?}");
    for name in ["...", ".hidden", ".shown", ".theirs", "plain"] {
        assert!(api.get("/_cat/indices?expand_wildcards=all&format=json").await.to_string().contains(name));
        api.ok("DELETE", &format!("/{name}"), Value::Null).await;
    }
    assert_eq!(api.get("/*/_settings?expand_wildcards=all").await, json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_are_told_what_is_out_of_date() {
    let api = Api::new();
    let twice = json!({ "dynamic_templates": [
        { "a": { "mapping": { "type": "keyword" } } }, { "a": { "mapping": { "type": "long" } } },
    ] });
    let doubled = |place: &str| {
        format!(
            "Dynamic template [a] in {place} is defined more than once. It is not defined which of the duplicate \
             definitions takes effect. Defining multiple dynamic templates with the same name will be rejected \
             in a future version."
        )
    };
    let content = json!({ "template": { "mappings": twice } });
    let index_template = json!({ "index_patterns": ["x*", ".y*"], "template": { "mappings": twice } });
    let told = api.warnings("PUT", "/_component_template/c", content, &[]).await;
    assert_eq!(told, [doubled("template [c]")]);
    let told = api.warnings("PUT", "/_index_template/t", index_template, &[]).await;
    assert!(told.len() == 2 && told[0].starts_with("Index [.y*]"), "{told:?}");
    assert_eq!(told[1], doubled("template [t]"));
    api.ok("PUT", "/i-1", json!({ "aliases": { "w": {} } })).await;
    assert_eq!(api.warnings("PUT", "/i-1/_mapping", twice, &[]).await, [doubled("index [i-1]")]);
    for path in ["/_component_template/c", "/_index_template", "/_template/*"] {
        assert!(api.warnings("GET", path, Value::Null, &[]).await.is_empty(), "{path}");
        let told = api.warnings("GET", &format!("{path}?local=true"), Value::Null, &[]).await;
        assert!(told.len() == 1 && told[0].starts_with("the [?local] query parameter"), "{path}: {told:?}");
    }
    let conditions = json!({ "conditions": { "max_size": "1gb" } });
    let told = api.warnings("POST", "/w/_rollover?dry_run=true", conditions, &[]).await;
    assert!(told.len() == 1 && told[0].starts_with("Use of the [max_size]"), "{told:?}");
}
