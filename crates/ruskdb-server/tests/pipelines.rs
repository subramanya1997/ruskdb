//! Ingest pipelines through the REST API.

mod common;

use common::Api;
use serde_json::{Value, json};

fn reason(answer: &Value) -> &str {
    answer["error"]["reason"].as_str().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelines_are_kept_under_a_name() {
    let api = Api::new();
    let done = json!({ "acknowledged": true });
    // The answer has the members in the order in which they were written.
    let config = r#"{"version":3,"description":"d","_meta":{"z":1,"a":2},"processors":[{"drop":{}}]}"#;
    assert_eq!(api.text("PUT", "/_ingest/pipeline/one", config).await, (200, done.to_string()));
    api.ok("PUT", "/_ingest/pipeline/two", json!({ "processors": [] })).await;
    let (status, one) = api.text("GET", "/_ingest/pipeline/one", "").await;
    let expected = format!(r#"{{"one":{},"created_date_millis":"#, &config[..config.len() - 1]);
    assert_eq!((status, one.starts_with(&expected)), (200, true), "{one}");
    let names = |answer: Value| answer.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(api.ok("GET", "/_ingest/pipeline", Value::Null).await), ["one", "two"]);
    assert_eq!(names(api.ok("GET", "/_ingest/pipeline/t*,x", Value::Null).await), ["two"]);
    let summary = api.ok("GET", "/_ingest/pipeline/one?summary=true", Value::Null).await;
    assert_eq!(summary, json!({ "one": {} }));
    let nothing = (404, json!({}));
    assert_eq!(api.call("GET", "/_ingest/pipeline/three", Value::Null).await, nothing);

    // Stored again as it is, it stays what it was.
    api.text("PUT", "/_ingest/pipeline/one", config).await;
    assert_eq!(api.text("GET", "/_ingest/pipeline/one", "").await.1, one);
    let (status, answer) =
        api.call("PUT", "/_ingest/pipeline/one?if_version=2", json!({ "processors": [] })).await;
    assert_eq!(status, 400);
    assert!(reason(&answer).ends_with("current version is [3]"), "{answer}");

    for (body, why) in [
        (json!({}), "[processors] required property is missing"),
        (json!({ "processors": [], "x": 1 }), "pipeline [bad] doesn't support one or more"),
        (json!({ "processors": [{ "geoip": { "field": "a" } }] }), "processor [geoip] is not supported"),
        (json!({ "processors": [{ "nope": {} }] }), "No processor type exists with name [nope]"),
        (json!({ "processors": [], "created_date": 1 }), "Provided a pipeline property which is managed by"),
    ] {
        let (status, answer) = api.call("PUT", "/_ingest/pipeline/bad", body).await;
        assert_eq!((status, reason(&answer).starts_with(why)), (400, true), "{answer}");
    }
    let large = json!({ "description": "x".repeat(2 << 20), "processors": [] });
    let (status, answer) = api.call("PUT", "/_ingest/pipeline/bad", large).await;
    assert_eq!((status, reason(&answer).contains("maximum allowed size of [1mb]")), (400, true), "{answer}");

    assert_eq!(api.call("DELETE", "/_ingest/pipeline/one", Value::Null).await, (200, done.clone()));
    let (status, answer) = api.call("DELETE", "/_ingest/pipeline/one", Value::Null).await;
    assert_eq!((status, reason(&answer)), (404, "pipeline [one] is missing"));
    assert_eq!(api.call("DELETE", "/_ingest/pipeline/*", Value::Null).await, (200, done));
    assert_eq!(api.ok("GET", "/_ingest/pipeline", Value::Null).await, json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelines_can_be_tried_out() {
    let api = Api::new();
    let inner = json!({ "processors": [{ "uppercase": { "field": "name", "tag": "up" } }] });
    api.ok("PUT", "/_ingest/pipeline/inner", inner).await;
    let body = json!({
        "pipeline": { "processors": [
            { "drop": { "if": "ctx.name == 'none'" } },
            { "pipeline": { "name": "inner" } },
            { "set": { "field": "_routing", "value": "{{name}}" } },
        ] },
        "docs": [
            { "_index": "i", "_id": "1", "_source": { "name": "a" } },
            { "_source": { "name": "none" } },
            { "_source": { "name": 5 } },
        ],
    });
    let answer = api.ok("POST", "/_ingest/pipeline/_simulate", body.clone()).await;
    let docs = &answer["docs"];
    assert_eq!(docs[0]["doc"]["_source"], json!({ "name": "A" }));
    assert_eq!((&docs[0]["doc"]["_index"], &docs[0]["doc"]["_routing"]), (&json!("i"), &json!("A")));
    assert!(docs[0]["doc"]["_ingest"]["timestamp"].is_string());
    assert_eq!(docs[1], Value::Null);
    assert_eq!(docs[2]["error"]["type"], "illegal_argument_exception");

    let answer = api.ok("GET", "/_ingest/pipeline/_simulate?verbose=true", body.clone()).await;
    let seen = |at: usize| {
        let steps = answer["docs"][at]["processor_results"].as_array().unwrap();
        let steps = steps.iter().map(|step| {
            format!("{} {}", step["processor_type"].as_str().unwrap(), step["status"].as_str().unwrap())
        });
        steps.collect::<Vec<_>>()
    };
    assert_eq!(seen(0), ["drop skipped", "pipeline success", "uppercase success", "set success"]);
    assert_eq!(seen(1), ["drop dropped"]);
    assert_eq!(seen(2), ["drop skipped", "pipeline success", "uppercase error"]);
    assert_eq!(answer["docs"][0]["processor_results"][2]["tag"], "up");

    let named = api.ok("POST", "/_ingest/pipeline/inner/_simulate", body.clone()).await;
    assert_eq!(named["docs"][1]["doc"]["_source"], json!({ "name": "NONE" }));
    for (path, body, why) in [
        ("_simulate", json!({}), "[pipeline] required property is missing"),
        ("inner/_simulate", json!({}), "[docs] required property is missing"),
        ("inner/_simulate", json!({ "docs": [] }), "must specify at least one document in [docs]"),
        ("inner/_simulate", json!({ "docs": [{}] }), "[_source] required property is missing"),
        ("none/_simulate", body, "pipeline [none] does not exist"),
    ] {
        let (status, answer) = api.call("POST", &format!("/_ingest/pipeline/{path}"), body).await;
        assert_eq!((status, reason(&answer)), (400, why));
    }

    // Only the pipeline that is stored counts.
    let info = api.ok("GET", "/_info/ingest", Value::Null).await;
    let counted = &info["ingest"]["pipelines"]["inner"];
    assert_eq!((&counted["count"], &counted["failed"]), (&json!(7), &json!(3)), "{info}");
    let step = &counted["processors"][0]["uppercase:up"];
    assert_eq!((&step["type"], &step["stats"]["count"]), (&json!("uppercase"), &json!(7)));
}
