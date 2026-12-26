//! Data streams through the REST API.

mod common;

use std::collections::BTreeSet;

use common::{Api, node_on};
use serde_json::{Value, json};

const TIME: &str = "2020-12-12T00:00:00Z";

async fn template(api: &Api, patterns: &str, data_stream: Value) {
    let template = json!({
        "index_patterns": [patterns],
        "data_stream": data_stream,
        "template": { "mappings": { "properties": { "k": { "type": "keyword" } } } },
    });
    api.ok("PUT", "/_index_template/t", template).await;
}

async fn with_template() -> Api {
    let api = Api::new();
    template(&api, "logs*", json!({})).await;
    api
}

/// The names of the indexes of a stream, the one that is written to last.
async fn indexes(api: &Api, stream: &str) -> Vec<String> {
    let answer = api.get(&format!("/_data_stream/{stream}")).await;
    let indexes = answer["data_streams"][0]["indices"].as_array().unwrap();
    indexes.iter().map(|index| index["index_name"].as_str().unwrap().to_string()).collect()
}

/// The number at the end of the name of an index of a stream.
fn number(index: &str) -> u64 {
    index.rsplit_once('-').unwrap().1.parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_go_to_the_last_index_and_are_found_in_all() {
    let api = with_template().await;
    // The first document creates the stream.
    let first = api.ok("PUT", "/logs/_create/1", json!({ "@timestamp": TIME, "k": "a" })).await;
    let rolled = api.ok("POST", "/logs/_rollover", Value::Null).await;
    assert_eq!((&rolled["old_index"], &rolled["rolled_over"]), (&first["_index"], &json!(true)));
    let second = api.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": TIME, "k": "b" })).await;
    assert_eq!(second["_index"], rolled["new_index"]);
    let all = indexes(&api, "logs").await;
    assert_eq!(json!(all), json!([first["_index"], second["_index"]]));
    assert_eq!(all.iter().map(|index| number(index)).collect::<Vec<_>>(), [1, 2]);

    for (names, count) in [("logs", 2), ("lo*", 2), ("_all", 2), (all[0].as_str(), 1), ("x*", 0)] {
        assert_eq!(api.get(&format!("/{names}/_count")).await["count"], count, "{names}");
    }
    let stats = api.get("/_data_stream/logs/_stats").await;
    assert_eq!(stats["data_streams"][0]["maximum_timestamp"], 1_607_731_200_000_i64);
    assert_eq!(stats["backing_indices"], 2);

    // A document that would replace another, or has no time, is refused.
    let doc = json!({ "@timestamp": TIME });
    let first = &all[0];
    for (method, path, body, status) in [
        ("PUT", "/logs/_doc/1".to_string(), doc.clone(), 400),
        ("DELETE", "/logs/_doc/1".into(), Value::Null, 400),
        ("GET", "/logs/_doc/1".into(), Value::Null, 404),
        ("POST", "/logs/_update/1".into(), json!({ "doc": { "k": "c" } }), 400),
        ("POST", "/logs/_doc".into(), json!({ "k": "a" }), 400),
        ("POST", "/logs/_doc".into(), json!({ "@timestamp": [TIME, TIME] }), 400),
        ("POST", "/logs/_doc?routing=1".into(), doc.clone(), 400),
        ("PUT", format!("/{first}/_doc/1"), doc.clone(), 400),
        ("PUT", format!("/{first}/_create/5"), doc.clone(), 400),
    ] {
        assert_eq!(api.refused(method, &path, body).await.0, status, "{method} {path}");
    }
    // By the name of its index a document can be corrected.
    api.ok("PUT", &format!("/{first}/_doc/1?if_seq_no=0&if_primary_term=1"), doc.clone()).await;
    api.ok("DELETE", &format!("/{first}/_doc/1?refresh=true"), Value::Null).await;
    assert_eq!(api.get("/logs/_count").await["count"], 1);

    let lines = [
        json!({ "create": { "_index": "logs" } }),
        doc.clone(),
        json!({ "index": { "_index": "logs" } }),
        doc.clone(),
        json!({ "create": { "_index": "logs-new" } }),
        doc.clone(),
        json!({ "index": { "_index": "logs-other" } }),
        doc,
    ];
    let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
    let answer: Value = serde_json::from_str(&api.text("POST", "/_bulk", lines).await.1).unwrap();
    let items = answer["items"].as_array().unwrap();
    let statuses: Vec<&Value> =
        items.iter().map(|item| &item.as_object().unwrap().values().next().unwrap()["status"]).collect();
    assert_eq!(statuses, [201, 400, 201, 400], "{answer}");
    // The stream is there even if its first document is refused, unless there
    // was none.
    assert_eq!(indexes(&api, "logs-other").await.len(), 1);
    assert_eq!(api.refused("PUT", "/logs-put/_doc/1", json!({ "@timestamp": TIME })).await.0, 400);
    assert_eq!(api.get("/logs-put/_count").await["count"], 0);
    api.refused("DELETE", "/logs-gone/_doc/1", Value::Null).await;
    assert_eq!(api.refused("GET", "/_data_stream/logs-gone", Value::Null).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn names_are_not_used_twice() {
    let api = with_template().await;
    api.ok("PUT", "/_data_stream/logs", Value::Null).await;
    api.ok("PUT", "/i", json!({ "aliases": { "logs-alias": {} } })).await;
    for (method, path, body, status) in [
        ("PUT", "/_data_stream/logs", Value::Null, 400),
        ("PUT", "/_data_stream/other", Value::Null, 400),
        ("PUT", "/_data_stream/Logs", Value::Null, 400),
        ("PUT", "/_data_stream/logs%2Fx", Value::Null, 400),
        ("PUT", "/_data_stream/logs-alias", Value::Null, 500),
        ("PUT", "/logs", Value::Null, 400),
        ("PUT", "/logs-index", Value::Null, 400),
        ("PUT", "/j", json!({ "aliases": { "logs": {} } }), 400),
        ("PUT", "/i/_alias/logs", Value::Null, 400),
        ("DELETE", "/logs", Value::Null, 404),
        ("POST", "/logs/_close", Value::Null, 404),
        ("PUT", "/logs/_block/write", Value::Null, 404),
        // The stream could not go on without its template.
        ("DELETE", "/_index_template/t", Value::Null, 400),
        ("PUT", "/_index_template/t", json!({ "index_patterns": ["logs*"] }), 400),
        ("PUT", "/_index_template/t", json!({ "index_patterns": ["x*"], "data_stream": {} }), 400),
    ] {
        let refused = api.refused(method, path, body).await;
        assert_eq!(refused.0, status, "{method} {path}: {refused:?}");
    }
    assert_eq!(api.refused("GET", "/j", Value::Null).await.0, 404, "undone");
    let found = api.get("/_resolve/index/*").await;
    assert_eq!(found["data_streams"][0]["name"], "logs");
    assert_eq!(found["indices"].as_array().unwrap().len(), 1, "{found}");

    // The index in use can only go together with the stream.
    let index = indexes(&api, "logs").await.remove(0);
    assert_eq!(api.get(&format!("/{index}")).await[&index]["data_stream"], "logs");
    for (method, path) in [("DELETE", format!("/{index}")), ("PUT", format!("/{index}/_clone/copy"))] {
        let (status, _, reason) = api.refused(method, &path, Value::Null).await;
        assert!(status == 400 && reason.contains("write index"), "{method} {path}: {status} {reason}");
    }
    api.ok("DELETE", "/_data_stream/l*", Value::Null).await;
    for path in [format!("/{index}"), "/_data_stream/logs".into()] {
        assert_eq!(api.refused("GET", &path, Value::Null).await.0, 404, "{path}");
    }
    api.ok("DELETE", "/_index_template/t", Value::Null).await;
    api.ok("PUT", "/logs", Value::Null).await;
}

/// As in Elasticsearch 9.6, but for the last deletion: there it is enough that
/// any other template matches, with which the stream could not go on.
#[tokio::test(flavor = "multi_thread")]
async fn no_template_takes_the_place_of_that_of_a_stream() {
    let api = Api::new();
    let template = |priority: u64, streams: bool| {
        let mut template = json!({ "index_patterns": ["logs*"], "priority": priority });
        if streams {
            template["data_stream"] = json!({});
        }
        template
    };
    api.ok("PUT", "/_index_template/t", template(5, true)).await;
    api.ok("PUT", "/_data_stream/logs", Value::Null).await;
    let refused = async |method: &str, path: &str, body: Value| {
        let (status, _, reason) = api.refused(method, path, body).await;
        assert!(status == 400 && reason.contains("[logs]"), "{method} {path}: {status} {reason}");
        reason
    };
    let why = refused("PUT", "/_index_template/u", template(9000, false)).await;
    assert!(why.contains("[u] with index patterns [logs*], priority [9000] and no data stream"), "{why}");
    for path in ["_simulate", "_simulate/u", "_simulate_index/logs", "_simulate_index/x"] {
        refused("POST", &format!("/_index_template/{path}"), template(9000, false)).await;
    }
    // It may be there as long as it is not used for the stream.
    api.ok("PUT", "/_index_template/v", template(0, false)).await;
    refused("PUT", "/_index_template/v", template(9000, false)).await;
    api.ok("PUT", "/_index_template/u", template(9000, true)).await;
    refused("PUT", "/_index_template/u", template(9000, false)).await;
    api.ok("DELETE", "/_index_template/t", Value::Null).await;
    refused("DELETE", "/_index_template/u", Value::Null).await;
    api.ok("POST", "/logs/_rollover", Value::Null).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn aliases_of_streams() {
    let api = with_template().await;
    for (stream, k) in [("logs-1", "a"), ("logs-1", "b"), ("logs-2", "a"), ("logs-2", "b")] {
        api.ok("POST", &format!("/{stream}/_doc?refresh=true"), json!({ "@timestamp": TIME, "k": k })).await;
    }
    api.ok("PUT", "/i", Value::Null).await;
    let add = |index: &str, options: Value| {
        let mut add = json!({ "index": index, "alias": "both" });
        add.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "actions": [{ "add": add }] })
    };
    api.ok("POST", "/_aliases", add("logs-1", json!({ "filter": { "term": { "k": "a" } } }))).await;
    api.ok("POST", "/_aliases", add("logs-2", json!({ "is_write_index": true }))).await;
    assert_eq!(api.get("/both/_count").await["count"], 3);
    let written = api.ok("POST", "/both/_doc?refresh=true", json!({ "@timestamp": TIME })).await;
    assert!(written["_index"].as_str().unwrap().contains("logs-2"));
    // It stays with the stream when that goes on.
    api.ok("POST", "/logs-2/_rollover", Value::Null).await;
    api.ok("POST", "/both/_doc?refresh=true", json!({ "@timestamp": TIME })).await;
    assert_eq!(api.get("/both/_count").await["count"], 5);
    assert_eq!(
        api.get("/_alias/both").await,
        json!({
            "logs-1": { "aliases": { "both": { "filter": { "term": { "k": "a" } } } } },
            "logs-2": { "aliases": { "both": { "is_write_index": true } } },
        })
    );

    // To name a stream again takes nothing from it, or hidden documents would
    // turn up.
    api.ok("PUT", "/logs-1/_alias/both", Value::Null).await;
    api.ok("POST", "/_aliases", add("logs-2", json!({}))).await;
    assert_eq!(api.get("/both/_count").await["count"], 5);
    // Only one is written to: the last that was said to be.
    api.ok("POST", "/_aliases", add("logs-1", json!({ "is_write_index": true }))).await;
    let written = api.ok("POST", "/both/_doc?refresh=true", json!({ "@timestamp": TIME, "k": "a" })).await;
    assert!(written["_index"].as_str().unwrap().contains("logs-1"));
    let last = json!({ "indices": ["logs-2", "logs-1"], "alias": "both", "is_write_index": true });
    api.ok("POST", "/_aliases", json!({ "actions": [{ "add": last }] })).await;
    assert_eq!(
        api.get("/_alias/both").await,
        json!({
            "logs-1": { "aliases": { "both": { "filter": { "term": { "k": "a" } }, "is_write_index": true } } },
            "logs-2": { "aliases": { "both": { "is_write_index": false } } },
        })
    );

    let index = indexes(&api, "logs-1").await.remove(0);
    for (on, options) in [
        ("i", json!({})),
        ("*", json!({})),
        (index.as_str(), json!({})),
        ("logs-1", json!({ "routing": "1" })),
        ("logs-1", json!({ "is_hidden": true })),
    ] {
        let status = api.refused("POST", "/_aliases", add(on, options.clone())).await.0;
        assert!([400, 500].contains(&status), "{on} {options}: {status}");
    }
    api.ok("DELETE", "/_data_stream/logs-2", Value::Null).await;
    assert_eq!(api.get("/both/_count").await["count"], 2);
    // Another stream of the name does not inherit it.
    api.ok("PUT", "/_data_stream/logs-2", Value::Null).await;
    assert_eq!(api.get("/logs-2/_alias").await, json!({}));

    // A template may give every stream the same alias to write to.
    let template = json!({
        "index_patterns": ["x*"],
        "data_stream": {},
        "template": { "aliases": { "newest": { "is_write_index": true } } },
    });
    api.ok("PUT", "/_index_template/x", template).await;
    let lines = ["x1", "x2"].map(|stream| {
        format!("{}\n{}\n", json!({ "create": { "_index": stream } }), json!({ "@timestamp": TIME }))
    });
    let (_, sent) = api.text("POST", "/_bulk?refresh=true", &lines.concat()).await;
    assert!(sent.contains(r#""errors":false"#), "{sent}");
    api.ok("PUT", "/_data_stream/x3", Value::Null).await;
    let written = api.ok("POST", "/newest/_doc?refresh=true", json!({ "@timestamp": TIME })).await;
    assert!(written["_index"].as_str().unwrap().contains("x3"), "{written}");
    assert_eq!(api.get("/newest/_count").await["count"], 3);
}

/// A stream that is to roll over with the next document does not do so
/// before there is one.
#[tokio::test(flavor = "multi_thread")]
async fn only_documents_make_a_stream_roll_over() {
    let api = with_template().await;
    for id in 0..3 {
        api.ok("PUT", &format!("/logs/_create/{id}?refresh=true"), json!({ "@timestamp": TIME })).await;
    }
    api.ok("PUT", "/none", Value::Null).await;
    api.ok("POST", "/logs/_rollover?lazy=true", Value::Null).await;
    let first = indexes(&api, "logs").await;
    let line = |action: Value| format!("{action}\n");
    let copy = |from: &str| {
        let to = json!({ "index": "logs", "op_type": "create" });
        json!({ "source": { "index": from }, "dest": to }).to_string()
    };
    let field = json!({ "properties": { "new": { "type": "long" } } }).to_string();
    for (method, path, body, expected) in [
        ("DELETE", "/logs/_doc/1", String::new(), 400),
        ("POST", "/logs/_update/1", json!({ "doc": { "a": 1 } }).to_string(), 400),
        ("POST", "/_bulk", line(json!({ "delete": { "_index": "logs", "_id": "1" } })), 200),
        ("PUT", "/logs/_mapping?write_index_only=true", field, 200),
        ("POST", "/_reindex?refresh=true", copy("none"), 200),
        // Or it would have all its documents twice.
        ("POST", "/_reindex?refresh=true", copy("logs"), 400),
        ("POST", "/_reindex?refresh=true", copy(&first[0]), 400),
    ] {
        let (status, answer) = api.text(method, path, &body).await;
        assert_eq!(status, expected, "{method} {path}: {answer}");
        let stream = api.get("/_data_stream/logs").await["data_streams"][0].take();
        assert_eq!(
            (&stream["generation"], &stream["rollover_on_write"]),
            (&json!(1), &json!(true)),
            "{path}"
        );
    }
    let mappings = api.get("/logs/_mapping").await;
    assert_eq!(mappings[&first[0]]["mappings"]["properties"]["new"]["type"], "long");
    assert_eq!(api.get("/logs/_count").await["count"], 3);

    // One that is refused counts, too.
    assert_eq!(api.refused("PUT", "/logs/_doc/1", json!({ "@timestamp": TIME })).await.0, 400);
    assert_eq!(indexes(&api, "logs").await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn names_of_streams_that_are_not_there() {
    let api = with_template().await;
    api.ok("PUT", "/_data_stream/logs", Value::Null).await;
    let names = async |path: &str| {
        let found = api.get(path).await;
        let streams = found["data_streams"].as_array().unwrap_or_else(|| panic!("{path}: {found}"));
        streams.iter().map(|it| it["name"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let retention = json!({ "data_retention": "9 d" });
    for of in ["", "/_lifecycle", "/_options"] {
        let path = |names: &str, how: &str| format!("/_data_stream/{names}{of}{how}");
        assert_eq!(api.refused("GET", &path("logs,none", ""), Value::Null).await.0, 404);
        assert_eq!(names(&path("logs,none", "?ignore_unavailable=true")).await, ["logs"]);
        assert!(names(&path("none", "?ignore_unavailable=true")).await.is_empty());
        assert!(names(&path("none*", "")).await.is_empty());
        assert_eq!(api.refused("GET", &path("none*", "?allow_no_indices=false"), Value::Null).await.0, 404);
    }
    api.ok("PUT", "/_data_stream/logs,none/_lifecycle?ignore_unavailable=true", retention).await;
    assert_eq!(api.refused("DELETE", "/_data_stream/logs,none", Value::Null).await.0, 404);
    let path = "/_data_stream/none?ignore_unavailable=true";
    let (status, kind, _) = api.refused("DELETE", path, Value::Null).await;
    assert_eq!((status, &*kind), (404, "resource_not_found_exception"));
    api.ok("DELETE", "/_data_stream/logs,none?ignore_unavailable=true", Value::Null).await;
    api.ok("DELETE", "/_data_stream/logs*", Value::Null).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn indexes_join_and_leave() {
    let api = with_template().await;
    let mapping = json!({ "properties": { "@timestamp": { "type": "date" } } });
    for index in ["old-1", "old-2"] {
        let aliases = json!({ "logs-old": { "is_write_index": index == "old-1" } });
        api.ok("PUT", &format!("/{index}"), json!({ "mappings": mapping, "aliases": aliases })).await;
        api.ok("POST", &format!("/{index}/_doc?refresh=true"), json!({ "@timestamp": TIME })).await;
    }
    api.ok("POST", "/_data_stream/_migrate/logs-old", Value::Null).await;
    assert_eq!(indexes(&api, "logs-old").await, ["old-2", "old-1"], "the last one is written to");
    assert_eq!(api.get("/logs-old/_count").await["count"], 2);
    let written = api.ok("POST", "/logs-old/_doc", json!({ "@timestamp": TIME })).await;
    assert_eq!(written["_index"], "old-1");
    // From now on every document needs a time.
    assert_eq!(api.refused("POST", "/logs-old/_doc", json!({ "k": 1 })).await.0, 400);
    api.ok("POST", "/logs-old/_rollover", Value::Null).await;

    api.ok("PUT", "/plain", Value::Null).await;
    api.ok("PUT", "/_data_stream/logs", Value::Null).await;
    let modify = |kind: &str, stream: &str, index: &str| json!({ "actions": [{ kind: { "data_stream": stream, "index": index } }] });
    for (kind, stream, index) in [
        ("add_backing_index", "logs", "plain"),
        ("add_backing_index", "logs", "old-1"),
        ("add_backing_index", "logs", "none"),
        ("add_backing_index", "none", "plain"),
        ("remove_backing_index", "logs", "old-1"),
        ("replace_backing_index", "logs", "old-1"),
    ] {
        let status = api.refused("POST", "/_data_stream/_modify", modify(kind, stream, index)).await.0;
        assert!([400, 404].contains(&status), "{kind} {stream} {index}: {status}");
    }
    let both = json!({ "actions": [
        { "remove_backing_index": { "data_stream": "logs-old", "index": "old-2" } },
        { "delete_backing_index": { "data_stream": "logs-old", "index": "old-1" } },
    ] });
    api.ok("POST", "/_data_stream/_modify", both).await;
    assert_eq!(indexes(&api, "logs-old").await.len(), 1);
    assert_eq!(api.refused("GET", "/old-1", Value::Null).await.0, 404);
    assert_eq!(api.get("/old*/_count").await["count"], 1, "no longer hidden");
    api.ok("POST", "/_data_stream/_modify", modify("add_backing_index", "logs", "old-2")).await;
    assert_eq!(indexes(&api, "logs").await[0], "old-2");

    // Two streams at once: one gets it, and it is what an index of a stream
    // has to be, whatever the other has done.
    api.ok("PUT", "/_data_stream/logs-2", Value::Null).await;
    for round in 0..10 {
        let index = format!("late-{round}");
        api.ok("PUT", &format!("/{index}"), json!({ "mappings": mapping })).await;
        let join = async |stream: &str| {
            let body = modify("add_backing_index", stream, &index);
            api.call("POST", "/_data_stream/_modify", body).await.0 == 200
        };
        let (one, other) = tokio::join!(join("logs"), join("logs-2"));
        assert!(one != other, "{one} {other}");
        let settings = api.get(&format!("/{index}/_settings")).await;
        assert_eq!(settings[&index]["settings"]["index"]["hidden"], "true", "{settings}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn by_query() {
    let api = with_template().await;
    for (id, k) in [("1", "a"), ("2", "b")] {
        api.ok("PUT", &format!("/old/_doc/{id}?refresh=true"), json!({ "@timestamp": TIME, "k": k })).await;
    }
    let copy = |from: &str, to: Value| json!({ "source": { "index": from }, "dest": to });
    let to = json!({ "index": "logs", "op_type": "create" });
    let copied = api.ok("POST", "/_reindex?refresh=true", copy("old", to.clone())).await;
    assert_eq!((&copied["created"], &copied["failures"]), (&json!(2), &json!([])));
    assert_eq!(api.get("/logs/_count").await["count"], 2);
    // Documents of a stream are not replaced, nor is it copied to itself.
    let (status, refused) = api.call("POST", "/_reindex", copy("old", json!({ "index": "logs" }))).await;
    assert_eq!((status, refused["failures"].as_array().unwrap().len()), (400, 2), "{refused}");
    assert_eq!(refused["failures"][0]["index"], "logs");
    assert_eq!(api.refused("POST", "/_reindex", copy("logs", to)).await.0, 400);

    // What is in earlier indexes can be changed too.
    api.ok("POST", "/logs/_rollover", Value::Null).await;
    api.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": TIME, "k": "a" })).await;
    let all = api.ok("POST", "/logs/_update_by_query?refresh=true", Value::Null).await;
    assert_eq!(all["updated"], 3, "{all}");
    let a = json!({ "query": { "term": { "k": "a" } } });
    assert_eq!(api.ok("POST", "/logs/_delete_by_query?refresh=true", a).await["deleted"], 2);
    assert_eq!(api.get("/logs/_count").await["count"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_have_settings_of_their_own() {
    let api = with_template().await;
    api.ok("PUT", "/_data_stream/logs", Value::Null).await;
    api.ok("POST", "/logs/_rollover", Value::Null).await;
    let path = "/_data_stream/logs/_settings";
    let change = async |settings: Value, how: &str| {
        api.ok("PUT", &format!("{path}{how}"), settings).await["data_streams"][0].clone()
    };
    // Of each index of the stream.
    let of_indexes = async |setting: &str| {
        let mut found = Vec::new();
        for index in indexes(&api, "logs").await {
            let settings = api.get(&format!("/{index}/_settings?flat_settings")).await;
            found.push(settings[&index]["settings"][setting].as_str().unwrap_or("-").to_string());
        }
        found.join(" ")
    };
    let all =
        json!({ "index": { "refresh_interval": "9s", "number_of_replicas": 0, "number_of_shards": 3 } });
    let tried = change(all.clone(), "?dry_run=true").await;
    assert_eq!(change(json!({}), "").await["settings"], json!({}));
    let changed = change(all, "").await;
    assert_eq!(tried, changed);
    assert_eq!(
        changed["index_settings_results"],
        json!({
            "applied_to_data_stream_only": ["index.number_of_shards"],
            "applied_to_data_stream_and_write_indices": ["index.number_of_replicas"],
            "applied_to_data_stream_and_backing_indices": ["index.refresh_interval"],
        })
    );
    api.ok("POST", "/logs/_rollover", Value::Null).await;
    assert_eq!(of_indexes("index.refresh_interval").await, "9s 9s 9s");
    assert_eq!(of_indexes("index.number_of_replicas").await, "1 0 0");
    assert_eq!(of_indexes("index.number_of_shards").await, "1 1 3");
    let own = json!({ "index": {
        "refresh_interval": "9s", "number_of_replicas": "0", "number_of_shards": "3",
    } });
    assert_eq!(api.get("/_data_stream/logs").await["data_streams"][0]["settings"], own);

    // What is taken back is as the template has it by now.
    let new = json!({
        "index_patterns": ["logs*"], "data_stream": {},
        "template": { "settings": { "refresh_interval": "5s" } },
    });
    api.ok("PUT", "/_index_template/t", new).await;
    let old = indexes(&api, "logs").await.remove(0);
    api.ok("PUT", &format!("/{old}/_block/metadata"), Value::Null).await;
    let changed = change(json!({ "index.refresh_interval": null }), "").await;
    assert_eq!(changed["effective_settings"]["index"]["refresh_interval"], "5s");
    assert!(changed["settings"]["index"].get("refresh_interval").is_none(), "{changed}");
    assert_eq!(changed["index_settings_results"]["errors"][0]["index"], old.as_str());
    api.ok("PUT", &format!("/{old}/_settings"), json!({ "index.blocks.metadata": false })).await;
    assert_eq!(of_indexes("index.refresh_interval").await, "9s 5s 5s");

    for refused in [
        json!({ "index.max_result_window": 5 }),
        json!({ "index.hidden": false }),
        json!({ "number_of_replicas": 1 }),
        json!({ "index": { "refresh_interval": "soon", "number_of_replicas": 1 } }),
    ] {
        let answer = change(refused.clone(), "").await;
        assert!(answer["error"].is_string() && answer["applied_to_data_stream"] == false, "{answer}");
    }
    let now = &api.get(path).await["data_streams"][0];
    assert_eq!(now["settings"], json!({ "index": { "number_of_replicas": "0", "number_of_shards": "3" } }));
    for (names, status) in [("gone", 404), ("logs,gone", 404)] {
        let path = format!("/_data_stream/{names}/_settings");
        assert_eq!(api.refused("PUT", &path, json!({})).await.0, status, "{names}");
    }
    assert_eq!(api.refused("PUT", path, Value::Null).await.0, 400);
    assert_eq!(api.get("/_data_stream/x*/_settings").await, json!({ "data_streams": [] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_have_mappings_of_their_own() {
    let api = with_template().await;
    api.ok("PUT", "/_data_stream/logs", Value::Null).await;
    let path = "/_data_stream/logs/_mappings";
    let change = async |mappings: Value| api.ok("PUT", path, mappings).await["data_streams"][0].clone();
    let kind = |mappings: &Value, field: &str| mappings["properties"][field]["type"].clone();
    // Whatever the field is in the template.
    let changed = change(json!({ "properties": { "k": { "type": "long" }, "n": { "type": "date" } } })).await;
    assert_eq!(kind(&changed["effective_mappings"], "k"), "long");
    api.ok("POST", "/logs/_rollover", Value::Null).await;
    let names = indexes(&api, "logs").await;
    let of_all = api.get("/logs/_mapping").await;
    let kinds: Vec<Value> = names.iter().map(|index| kind(&of_all[index]["mappings"], "k")).collect();
    assert_eq!(kinds, ["keyword", "long"]);

    // The last ones stand alone, and what cannot be is not kept.
    let only = json!({ "properties": { "m": { "type": "ip" } } });
    change(only.clone()).await;
    for refused in [
        json!({ "properties": { "@timestamp": { "type": "keyword" } } }),
        json!({ "properties": { "z": { "type": "nope" } } }),
        json!({ "colour": 1 }),
    ] {
        let answer = change(refused).await;
        assert!(answer["error"].is_string() && answer["applied_to_data_stream"] == false, "{answer}");
    }
    let now = &api.get(path).await["data_streams"][0];
    assert_eq!((&now["mappings"], kind(&now["effective_mappings"], "k")), (&only, json!("keyword")));
    for (name, m) in [("logs", json!("ip")), ("logs2", Value::Null)] {
        let simulated =
            api.ok("POST", &format!("/_index_template/_simulate_index/{name}"), Value::Null).await;
        assert_eq!(kind(&simulated["template"]["mappings"], "m"), m, "{name}");
    }
    assert!(change(json!({})).await.get("mappings").is_none());
    assert_eq!(api.get("/_data_stream/logs").await["data_streams"][0]["mappings"], json!({}));
}

/// However many nodes create a stream, or have it go on, at the same time:
/// it is one stream, no document is lost, and no index is left over.
#[tokio::test(flavor = "multi_thread")]
async fn nodes_agree_on_streams() {
    let bucket = tempfile::tempdir().unwrap();
    let uri = format!("file://{}", bucket.path().display());
    let nodes: Vec<Api> = (0..3).map(|_| node_on(&uri, |_| {})).collect();
    template(&nodes[0], "logs*", json!({})).await;
    let write = async |n: usize| {
        let api = &nodes[n % nodes.len()];
        let written = api.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": TIME, "k": n })).await;
        written["_index"].as_str().unwrap().to_string()
    };
    futures::future::join_all((0..6).map(write)).await;
    let all = indexes(&nodes[1], "logs").await;
    assert_eq!(all.len(), 1, "{all:?}");

    nodes[0].ok("POST", "/logs/_rollover?lazy=true", Value::Null).await;
    assert_eq!(indexes(&nodes[1], "logs").await, all, "not before there is a document");
    let to: BTreeSet<String> = futures::future::join_all((6..12).map(write)).await.into_iter().collect();
    let all = indexes(&nodes[2], "logs").await;
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(to.into_iter().collect::<Vec<_>>(), all[1..]);
    for api in &nodes {
        assert_eq!(api.get("/logs/_count").await["count"], 12);
        let there = api.get("/.ds-*/_settings?expand_wildcards=all").await;
        let there: Vec<&String> = there.as_object().unwrap().keys().collect();
        assert_eq!(there, all.iter().collect::<Vec<_>>());
    }
}
