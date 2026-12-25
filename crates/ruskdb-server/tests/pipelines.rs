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

const DOC: &str = "/logs/_doc/1";

async fn put(api: &Api, id: &str, processors: Value) {
    api.ok("PUT", &format!("/_ingest/pipeline/{id}"), json!({ "processors": processors })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_go_through_the_pipelines_of_the_request_and_the_index() {
    let api = Api::new();
    let marks = |name: &str| json!([{ "append": { "field": "ran", "value": name } }]);
    for name in ["asked", "usual", "last"] {
        put(&api, name, marks(name)).await;
    }
    // The index gets its pipelines from a template, and the write that makes
    // it is the first to go through them.
    let settings = json!({ "index.default_pipeline": "usual", "index.final_pipeline": "last" });
    let template = json!({ "index_patterns": ["logs"], "template": { "settings": settings } });
    api.ok("PUT", "/_index_template/logs", template).await;
    for (query, ran) in [
        ("", json!(["usual", "last"])),
        ("?pipeline=asked", json!(["asked", "last"])),
        ("?pipeline=_none", json!(["last"])),
    ] {
        api.ok("PUT", &format!("{DOC}{query}"), json!({ "n": 1 })).await;
        assert_eq!(api.ok("GET", DOC, Value::Null).await["_source"], json!({ "n": 1, "ran": ran }));
    }
    let bulk = r#"
        {"index":{"_id":"2"}}
        {}
        {"create":{"_id":"3","pipeline":"asked"}}
        {}
        {"index":{"_id":"4","pipeline":"nope"}}
        {}
        {"update":{"_id":"5"}}
        {"doc":{},"doc_as_upsert":true}
        {"delete":{"_id":"1"}}
        "#
    .trim_start()
    .replace("        ", "");
    let path = "/logs/_bulk?list_executed_pipelines=true&refresh=true";
    let answer: Value = serde_json::from_str(&api.text("POST", path, bulk).await.1).unwrap();
    let items = &answer["items"];
    assert_eq!(items[0]["index"]["executed_pipelines"], json!(["usual", "last"]), "{answer}");
    assert_eq!(items[1]["create"]["executed_pipelines"], json!(["asked", "last"]));
    let missing = &items[2]["index"]["error"]["reason"];
    assert_eq!(
        (missing, &answer["errors"]),
        (&json!("pipeline with id [nope] does not exist"), &json!(true))
    );
    assert_eq!(
        (&items[3]["update"]["result"], &items[4]["delete"]["result"]),
        (&json!("created"), &json!("deleted"))
    );
    assert!(answer["ingest_took"].is_u64());
    let ran = async |id: &str| {
        api.ok("GET", &format!("/logs/_doc/{id}"), Value::Null).await["_source"]["ran"].take()
    };
    assert_eq!(ran("5").await, json!(["usual", "last"]));

    // An update gets them once it is known what it makes of the document.
    api.ok("POST", "/logs/_update/5", json!({ "doc": { "new": { "field": 1 } } })).await;
    assert_eq!(ran("5").await, json!(["usual", "last", "usual", "last"]));
    let info = api.ok("GET", "/_info/ingest", Value::Null).await;
    assert_eq!(info["ingest"]["pipelines"]["usual"]["count"], 4, "{info}");

    // One that an index has cannot go.
    let (status, _, why) = api.refused("DELETE", "/_ingest/pipeline/us*", Value::Null).await;
    assert_eq!(status, 400);
    assert_eq!(
        why,
        "pipeline [usual] cannot be deleted because it is the default pipeline for 1 index(es) including [logs]"
    );
    api.ok("PUT", "/logs/_settings", json!({ "default_pipeline": null })).await;
    api.ok("PUT", DOC, json!({})).await;
    assert_eq!(ran("1").await, json!(["last"]));
    api.ok("DELETE", "/_ingest/pipeline/usual", Value::Null).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelines_decide_whether_and_where_a_document_is_written() {
    let api = Api::new();
    let when = |op: &str| format!("ctx.op == '{op}'");
    let moves = json!([
        { "drop": { "if": when("drop") } },
        { "fail": { "if": when("fail"), "message": "no {{op}}" } },
        { "set": { "if": when("index"), "field": "_index", "value": "other" } },
        { "set": { "if": when("id"), "field": "_id", "value": "{{to}}" } },
        { "set": { "if": when("routing"), "field": "_routing", "value": "r" } },
        { "script": { "if": when("version"), "source": "ctx._version = 7; ctx._version_type = 'external'" } },
        { "script": { "if": when("circle"), "source": "ctx.a = ctx", "ignore_failure": true } },
    ]);
    put(&api, "moves", moves).await;
    put(&api, "away", json!([{ "set": { "field": "_index", "value": "logs" } }])).await;
    let write = async |doc: Value| api.call("PUT", &format!("{DOC}?pipeline=moves"), doc).await;

    let (status, dropped) = write(json!({ "op": "drop" })).await;
    let shards = json!({ "total": 0, "successful": 0, "failed": 0 });
    let expected = json!({
        "_index": "logs", "_id": "1", "_version": -3, "result": "noop", "_shards": shards,
        "_seq_no": -2, "_primary_term": 0,
    });
    assert_eq!((status, dropped), (200, expected));
    let (status, failed) = write(json!({ "op": "fail" })).await;
    assert_eq!((status, reason(&failed)), (500, "no fail"));
    let (status, circle) = write(json!({ "op": "circle" })).await;
    let expected = "Failed to generate the source document for ingest pipeline [moves] for document [logs/1]";
    assert_eq!((status, reason(&circle)), (400, expected));
    let (_, moved) = write(json!({ "op": "index" })).await;
    assert_eq!((&moved["_index"], &moved["_id"]), (&json!("other"), &json!("1")));
    // Nothing of this was for the index that was named.
    assert_eq!(api.call("GET", "/logs", Value::Null).await.0, 404);

    let (_, renamed) = write(json!({ "op": "id", "to": "x" })).await;
    assert_eq!((&renamed["_index"], &renamed["_id"]), (&json!("logs"), &json!("x")));
    let long = write(json!({ "op": "id", "to": "x".repeat(600) })).await;
    assert_eq!(long.0, 400);
    write(json!({ "op": "routing" })).await;
    assert_eq!(api.ok("GET", DOC, Value::Null).await["_routing"], "r");
    assert_eq!(write(json!({ "op": "version" })).await.1["_version"], 7);
    assert_eq!(write(json!({ "op": "version" })).await.0, 409);

    // The index it is sent to has a final pipeline of its own, which may not
    // send it on.
    api.ok("PUT", "/other/_settings", json!({ "final_pipeline": "away" })).await;
    let (status, twice) = write(json!({ "op": "index" })).await;
    let expected =
        "final pipeline [away] can't change the target index (from [other] to [logs]) for document [1]";
    assert_eq!((status, reason(&twice)), (500, expected));

    // Copies go through them as well.
    api.ok("POST", "/logs/_refresh", Value::Null).await;
    put(&api, "marks", json!([{ "set": { "field": "copied", "value": true } }])).await;
    let copy = json!({ "source": { "index": "logs" }, "dest": { "index": "copy", "pipeline": "marks" } });
    assert_eq!(api.ok("POST", "/_reindex?refresh=true", copy).await["created"], 2);
    assert_eq!(api.ok("GET", "/copy/_doc/1", Value::Null).await["_source"]["copied"], true);
    // Scripts can say where to through `metadata()` alone.
    let script = "metadata().id += '-' + metadata().index; metadata().routing = 'r'; \
        metadata().version = 7; metadata().index = 'moved'";
    let dest = json!({ "index": "elsewhere", "version_type": "external" });
    let moved = json!({ "source": { "index": "copy" }, "dest": dest, "script": { "source": script } });
    assert_eq!(api.ok("POST", "/_reindex?refresh=true", moved).await["created"], 2);
    let there = api.ok("GET", "/moved/_doc/1-copy?routing=r", Value::Null).await;
    assert_eq!((&there["_version"], &there["_routing"]), (&json!(7), &json!("r")));
    let again = api.ok("POST", "/logs/_update_by_query?pipeline=marks", Value::Null).await;
    assert_eq!((&again["updated"], &again["failures"]), (&json!(2), &json!([])));
    assert_eq!(api.ok("GET", DOC, Value::Null).await["_source"]["copied"], true);
}
