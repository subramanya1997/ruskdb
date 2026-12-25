//! Indexes for logs. The answers are those of Elasticsearch 9.6.

mod common;

use common::Api;
use serde_json::{Value, json};

async fn refused(api: &Api, method: &str, path: &str, body: Value) -> (u16, String) {
    let (status, answer) = api.call(method, path, body).await;
    let reason = answer["error"]["reason"].as_str().unwrap_or_else(|| panic!("{path}: {answer}"));
    (status, reason.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_field_does_not_keep_a_line_of_a_log_out() {
    let api = Api::new();
    let properties = json!({ "l": { "type": "long" }, "i": { "type": "ip" }, "k": { "type": "keyword" } });
    let body = json!({ "settings": { "mode": "logsdb" }, "mappings": { "properties": properties } });
    api.ok("PUT", "/l", body).await;
    let mapping = &api.get("/l/_mapping").await["l"]["mappings"].clone();
    assert_eq!(mapping["_data_stream_timestamp"], json!({ "enabled": true }));
    assert_eq!(mapping["properties"]["@timestamp"], json!({ "type": "date", "ignore_malformed": false }));

    let long = "é".repeat(8192);
    let time = "2024-01-01T00:00:00.000Z";
    let line = json!({ "@timestamp": time, "l": "x", "i": ["::1", "y"], "k": [long, "short"] });
    api.ok("PUT", "/l/_doc/1?refresh", line.clone()).await;
    let body = json!({ "query": { "term": { "_index_mode": "logsdb" } }, "docvalue_fields": ["i", "k"] });
    let hit = &api.ok("POST", "/l/_search", body).await["hits"]["hits"][0];
    assert_eq!(hit["_ignored"], json!(["i", "k", "l"]));
    assert_eq!(hit["fields"], json!({ "i": ["::1"], "k": ["short"] }));
    assert_eq!(hit["_source"], line);

    let again = json!({ "properties": { "@timestamp": { "type": "date" } } });
    api.ok("PUT", "/l/_mapping", again).await;
    assert_eq!(&api.get("/l/_mapping").await["l"]["mappings"], mapping);
    // These are documents like others, but for their time.
    api.ok("POST", "/l/_update/1?refresh", json!({ "doc": { "l": 5 } })).await;
    assert_eq!(api.ok("POST", "/l/_count", json!({ "query": { "term": { "l": 5 } } })).await["count"], 1);
    for (document, expected) in [
        (json!({ "l": 1 }), "data stream timestamp field [@timestamp] is missing"),
        (
            json!({ "@timestamp": [1, 2] }),
            "data stream timestamp field [@timestamp] encountered multiple values",
        ),
        (
            json!({ "@timestamp": "x" }),
            "failed to parse field [@timestamp] of type [date] in document with id '2'",
        ),
    ] {
        let (status, answer) = api.call("PUT", "/l/_doc/2", document).await;
        assert!(status == 400 && answer.to_string().contains(expected), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mode_says_what_is_usual() {
    let api = Api::new();
    let index = "index.mapping.total_fields";
    let few = json!({ "mode": "logsdb", "mapping.total_fields.limit": 3 });
    api.ok("PUT", "/few", json!({ "settings": few })).await;
    api.ok("PUT", "/few/_doc/1?refresh", json!({ "@timestamp": 0, "a": 1, "b": 2, "c": 3, "d": 4 })).await;
    let shown = api.get("/few/_settings?flat_settings&include_defaults").await["few"].clone();
    assert_eq!(shown["settings"]["index.mode"], "logsdb");
    for (name, expected) in [
        (format!("{index}.ignore_dynamic_beyond_limit"), "true"),
        ("index.mapping.ignore_malformed".into(), "true"),
        ("index.mapping.ignore_above".into(), "8191"),
        ("index.mapping.synthetic_source_keep".into(), "arrays"),
        ("index.mapping.synthetic_id".into(), "false"),
    ] {
        assert_eq!(shown["defaults"][&name], expected, "{name}");
    }

    // What is given goes before that.
    let settings = json!({ "mode": "logsdb", "mapping.ignore_malformed": false, "mapping.ignore_above": 2 });
    api.ok("PUT", "/own", json!({ "settings": settings })).await;
    let time = &api.get("/own/_mapping").await["own"]["mappings"]["properties"]["@timestamp"];
    assert_eq!(*time, json!({ "type": "date" }));
    api.ok("PUT", "/own/_mapping", json!({ "properties": { "l": { "type": "long" } } })).await;
    assert_eq!(refused(&api, "PUT", "/own/_doc/1", json!({ "@timestamp": 0, "l": "x" })).await.0, 400);

    let excludes = json!({ "_source": { "excludes": ["a"] } });
    for (settings, mappings, expected) in [
        (
            json!({}),
            json!({ "_source": { "enabled": false } }),
            "_source can not be disabled in index using [logsdb]",
        ),
        (
            json!({ "mapping.source.mode": "disabled" }),
            json!({}),
            "_source can not be disabled in index using [logsdb]",
        ),
        (json!({}), excludes.clone(), "filtering the stored _source is incompatible with synthetic source"),
        (json!({ "sort.field": "a" }), json!({}), "setting [index.sort.field] is not supported yet"),
        (
            json!({ "sort.order": "asc" }),
            json!({}),
            "[index.sort.order] requires [index.sort.field] to be configured",
        ),
        (
            json!({ "logsdb.route_on_sort_fields": true }),
            json!({}),
            "route_on_sort_fields] is not supported yet",
        ),
        (json!({ "routing_path": "a" }), json!({}), "routing_path"),
        (json!({ "mapping.synthetic_id": true }), json!({}), "synthetic_id"),
    ] {
        let mut settings = settings;
        settings["mode"] = "logsdb".into();
        let body = json!({ "settings": settings, "mappings": mappings });
        let (status, reason) = refused(&api, "PUT", "/no", body.clone()).await;
        assert!(status == 400 && reason.contains(expected), "{body}: {reason}");
    }
    let stored = json!({ "mode": "logsdb", "mapping.source.mode": "stored" });
    api.ok("PUT", "/part", json!({ "settings": stored, "mappings": excludes })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_of_logs_takes_every_time() {
    let api = Api::new();
    let settings = json!({ "index": { "mode": "logsdb" } });
    let template =
        json!({ "index_patterns": ["logs-*"], "data_stream": {}, "template": { "settings": settings } });
    api.ok("PUT", "/_index_template/logs", template).await;
    let shown = &api.ok("POST", "/_index_template/_simulate_index/logs-a", Value::Null).await["template"];
    assert_eq!(shown["mappings"]["properties"]["@timestamp"]["ignore_malformed"], false);
    for time in ["1999-12-31", "2024-01-01", "2199-01-01"] {
        api.ok("POST", "/logs-a/_doc?refresh", json!({ "@timestamp": time })).await;
    }
    assert_eq!(api.get("/logs-a/_count").await["count"], 3);
    let stream = &api.get("/_data_stream/logs-a").await["data_streams"][0];
    assert_eq!((&stream["index_mode"], stream.get("time_series")), (&"logsdb".into(), None));
}
