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

#[tokio::test(flavor = "multi_thread")]
async fn pipelines_can_send_documents_to_other_indexes() {
    let api = Api::new();
    const START: &str = "/logs-start-default/_doc/1";
    let marks = |name: &str| json!({ "append": { "field": "ran", "value": name } });
    let route = json!([
        { "pipeline": { "name": "inner", "if": "ctx.how == 'inner'" } },
        marks("route"),
        { "terminate": { "if": "ctx.how == 'end'" } },
        { "reroute": { "destination": "logs-start-default", "if": "ctx.how == 'back'" } },
        { "reroute": { "dataset": ["{{app}}", "none"], "tag": "t" } },
        marks("never"),
    ]);
    put(&api, "route", route).await;
    // Ends itself, or everything if the document is for another index.
    let inner = json!([
        { "terminate": { "if": "ctx.stop != null" } },
        { "reroute": { "destination": "there" } },
        marks("never"),
    ]);
    put(&api, "inner", inner).await;
    put(&api, "arrival", json!([marks("arrival")])).await;
    let settings = |pipeline: &str| json!({ "settings": { "default_pipeline": pipeline } });
    api.ok("PUT", "/logs-start-default", settings("route")).await;
    for index in ["there", "logs-my_app-default", "logs-none-default"] {
        api.ok("PUT", &format!("/{index}"), settings("arrival")).await;
    }
    for (doc, index, ran) in [
        (json!({ "how": "end" }), "logs-start-default", json!(["route"])),
        (json!({ "how": "inner" }), "there", json!(["arrival"])),
        (json!({ "how": "inner", "stop": 1 }), "logs-none-default", json!(["route", "arrival"])),
        (json!({ "how": "", "app": "My-App" }), "logs-my_app-default", json!(["route", "arrival"])),
    ] {
        let (_, written) = api.call("PUT", START, doc.clone()).await;
        assert_eq!(written["_index"], index, "{doc} {written}");
        let kept = api.ok("GET", &format!("/{index}/_doc/1"), Value::Null).await;
        assert_eq!(kept["_source"]["ran"], ran, "{doc}");
    }
    let to_itself = api.ok("PUT", START, json!({ "how": "back" })).await;
    assert_eq!(to_itself["_index"], "logs-start-default");
    let source = api.ok("GET", "/logs-my_app-default/_doc/1", Value::Null).await["_source"].take();
    let stream = json!({ "type": "logs", "dataset": "my_app", "namespace": "default" });
    assert_eq!(source["data_stream"], stream);
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_can_be_rehearsed() {
    let api = Api::new();
    put(&api, "usual", json!([{ "set": { "field": "usual", "value": 1 } }])).await;
    put(&api, "last", json!([{ "drop": { "if": "ctx.drop != null" } }])).await;
    let settings = json!({ "default_pipeline": "usual", "final_pipeline": "last" });
    let mapping = json!({ "properties": { "usual": { "type": "long" }, "word": { "type": "keyword", "ignore_above": 2 } } });
    api.ok("PUT", "/logs", json!({ "settings": settings, "mappings": mapping })).await;
    let strict = json!({ "settings": { "default_pipeline": "usual" }, "mappings": { "dynamic": "strict" } });
    let template = json!({ "index_patterns": ["new-*"], "template": strict });
    api.ok("PUT", "/_index_template/new", template).await;

    let docs = json!([
        { "_index": "logs", "_id": "1", "_source": { "word": "abc", "new": 1 } },
        { "_id": "2", "_source": { "drop": 1 } },
        { "_index": "new-1", "_id": "3", "_source": { "a": { "b": 1 } } },
        { "_index": "other", "_source": {} },
    ]);
    let rehearse = async |mut body: Value| {
        body["docs"] = docs.clone();
        let answer = api.ok("POST", "/_ingest/logs/_simulate", body).await;
        answer["docs"].as_array().unwrap().iter().map(|doc| doc["doc"].clone()).collect::<Vec<_>>()
    };
    let as_it_is = rehearse(json!({})).await;
    let expected = json!({
        "_id": "1", "_index": "logs", "_version": -3, "_source": { "word": "abc", "new": 1, "usual": 1 },
        "executed_pipelines": ["usual", "last"], "ignored_fields": [{ "field": "word" }],
        "effective_mapping": { "_doc": mapping },
    });
    assert_eq!(as_it_is[0], expected);
    assert_eq!((&as_it_is[1]["_index"], &as_it_is[1]["result"]), (&json!("logs"), &json!("noop")));
    let why = "[1:6] mapping set to strict, dynamic introduction of [a] within [_doc] is not allowed";
    assert_eq!(as_it_is[2]["error"]["reason"], why);
    assert_eq!(as_it_is[2]["executed_pipelines"], json!(["usual"]));
    let expected = json!({
        "_id": "<n/a>", "_index": "other", "_version": -3, "_source": {}, "executed_pipelines": [],
        "effective_mapping": {},
    });
    assert_eq!(as_it_is[3], expected);

    let other_pipeline =
        json!({ "usual": { "processors": [{ "remove": { "field": "a", "ignore_missing": true } }] } });
    let changed = rehearse(json!({ "pipeline_substitutions": other_pipeline })).await;
    assert_eq!((&changed[2]["error"], &changed[2]["_source"]), (&Value::Null, &json!({})));
    let words = json!({ "properties": { "new": { "type": "ip" } } });
    let changed = rehearse(json!({ "mapping_addition": words })).await;
    assert_eq!(changed[0]["error"]["type"], "document_parsing_exception");
    let open = json!({ "new": { "index_patterns": ["new-*", "logs"], "template": {} } });
    let changed = rehearse(json!({ "index_template_substitutions": open.clone() })).await;
    // Now all of them are as if they were new.
    for doc in &changed[..3] {
        assert_eq!((&doc["error"], &doc["executed_pipelines"]), (&Value::Null, &json!([])), "{doc}");
    }

    // An alias stands for an index that is there, whatever templates say.
    api.ok("POST", "/_aliases", json!({ "actions": [{ "add": { "index": "logs", "alias": "to-logs" } }] }))
        .await;
    let body = json!({ "docs": [{ "_source": {} }], "index_template_substitutions": open });
    let by_alias = api.ok("POST", "/_ingest/to-logs/_simulate", body).await;
    assert_eq!(by_alias["docs"][0]["doc"]["executed_pipelines"], json!(["usual", "last"]));

    // None of that has been written.
    assert_eq!(api.ok("GET", "/logs/_count", Value::Null).await["count"], 0);
    assert_eq!(api.call("GET", "/new-1", Value::Null).await.0, 404);
    let (status, answer) =
        api.call("POST", "/_ingest/_simulate", json!({ "docs": [{ "_source": {} }] })).await;
    assert_eq!((status, reason(&answer)), (400, "Validation Failed: 1: index is missing;"));
    let many: Vec<Value> =
        (0..101).map(|n| json!({ "_index": format!("many-{n}"), "_source": {} })).collect();
    let (status, answer) = api.call("POST", "/_ingest/_simulate", json!({ "docs": many })).await;
    assert_eq!((status, reason(&answer)), (400, "the documents are for more than 100 indexes"));
}

/// Trying something out takes no more room than its answer may have.
#[tokio::test(flavor = "multi_thread")]
async fn answers_of_trials_are_limited() {
    let api = Api::new();
    let step = json!({ "set": { "field": "n", "value": 1 } });
    let docs = json!([{ "_source": { "text": "x".repeat(2 << 20) } }]);
    let body =
        |steps: usize| json!({ "pipeline": { "processors": vec![step.clone(); steps] }, "docs": docs });
    api.ok("POST", "/_ingest/pipeline/_simulate?verbose=true", body(5)).await;
    let (status, answer) = api.call("POST", "/_ingest/pipeline/_simulate?verbose=true", body(60)).await;
    assert_eq!((status, reason(&answer).contains("more than 100 MB")), (400, true), "{status}");
}

/// Which index of a stream takes a measurement is decided by the time that
/// its pipelines leave it with.
#[tokio::test(flavor = "multi_thread")]
async fn pipelines_decide_about_the_time_of_a_document() {
    let api = Api::new();
    let moved = json!({ "set": { "field": "@timestamp", "copy_from": "when", "if": "ctx.when != null" } });
    put(&api, "time", json!([moved])).await;
    let settings = json!({
        "mode": "time_series", "routing_path": ["host"], "default_pipeline": "time",
        "look_back_time": "2h", "look_ahead_time": "30m",
    });
    let properties = json!({ "host": { "type": "keyword", "time_series_dimension": true } });
    let template = json!({
        "index_patterns": ["m"], "data_stream": {},
        "template": { "settings": settings, "mappings": { "properties": properties } },
    });
    api.ok("PUT", "/_index_template/m", template).await;
    api.ok("PUT", "/_data_stream/m", Value::Null).await;
    // The second one begins where the first ends, in half an hour.
    api.ok("POST", "/m/_rollover", Value::Null).await;

    let minutes = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 60;
    let at = |minute: u64| (minutes + minute) * 60_000;
    let docs = [
        (json!({ "@timestamp": at(0) }), "000001"),
        (json!({ "@timestamp": at(0), "when": at(45) }), "000002"),
        (json!({ "@timestamp": at(45), "when": at(0) }), "000001"),
        (json!({ "when": at(45) }), "000002"),
    ];
    let mut bulk = String::new();
    for (number, (doc, end)) in docs.iter().enumerate() {
        let mut doc = doc.clone();
        doc["host"] = format!("a{number}").into();
        let written = api.ok("POST", "/m/_doc", doc.clone()).await;
        assert!(written["_index"].as_str().unwrap().ends_with(end), "{doc} {written}");
        doc["host"] = format!("b{number}").into();
        bulk += &format!("{{\"create\":{{}}}}\n{doc}\n");
    }
    let written: Value = serde_json::from_str(&api.text("POST", "/m/_bulk", bulk).await.1).unwrap();
    for (item, (doc, end)) in written["items"].as_array().unwrap().iter().zip(&docs) {
        assert!(item["create"]["_index"].as_str().unwrap().ends_with(end), "{doc} {item}");
    }
    let source = json!({ "@timestamp": at(0), "when": at(45), "host": "c" });
    let tried = json!({ "docs": [{ "_index": "m", "_source": source }] });
    let tried = api.ok("POST", "/_ingest/_simulate", tried).await["docs"][0]["doc"].take();
    assert_eq!((&tried["error"], &tried["_source"]["@timestamp"]), (&Value::Null, &json!(at(45))));
}

/// Updates write the routing value that the pipelines leave a document with,
/// as other writes do.
#[tokio::test(flavor = "multi_thread")]
async fn pipelines_route_what_updates_write() {
    let api = Api::new();
    let by_customer = json!({ "set": { "field": "_routing", "copy_from": "customer" } });
    put(&api, "route", json!([by_customer])).await;
    let upsert = |customer: &str| json!({ "doc": { "customer": customer }, "doc_as_upsert": true });
    for (index, shards, kind) in
        [("a", 5, "default_pipeline"), ("b", 5, "final_pipeline"), ("c", 1, "final_pipeline")]
    {
        api.ok(
            "PUT",
            &format!("/{index}"),
            json!({ "settings": { "number_of_shards": shards, kind: "route" } }),
        )
        .await;
        let (doc, update) = (format!("/{index}/_doc/0"), format!("/{index}/_update/0"));
        api.ok("POST", &update, upsert("kk")).await;
        assert_eq!(api.ok("GET", &format!("{doc}?routing=kk"), Value::Null).await["_routing"], "kk");
        assert_eq!(api.call("GET", &doc, Value::Null).await.0, if shards > 1 { 404 } else { 200 });

        // On another shard there is nothing to update.
        let (status, moved) = api.call("POST", &format!("{update}?routing=kk"), upsert("zz")).await;
        let stays = if shards > 1 { "kk" } else { "zz" };
        assert_eq!(status, if shards > 1 { 409 } else { 200 }, "{moved}");
        let there = api.ok("GET", &format!("{doc}?routing={stays}"), Value::Null).await;
        assert_eq!((&there["_routing"], &there["_source"]["customer"]), (&json!(stays), &json!(stays)));
        api.ok("DELETE", &format!("{doc}?routing={stays}"), Value::Null).await;
    }
}

/// In bulk, the routing value of an item says where a document is. What it is
/// kept with changes only if pipelines say so, and if it is found all the same.
#[tokio::test(flavor = "multi_thread")]
async fn updates_in_bulk_keep_the_routing() {
    let api = Api::new();
    let by_customer =
        json!({ "set": { "field": "_routing", "copy_from": "customer", "ignore_empty_value": true } });
    put(&api, "route", json!([by_customer])).await;
    let config =
        |shards: u32| json!({ "settings": { "number_of_shards": shards, "default_pipeline": "route" } });
    api.ok("PUT", "/one", config(1)).await;
    api.ok("PUT", "/five", config(5)).await;
    let update = async |index: &str, meta: Value, body: Value| {
        let lines = format!("{}\n{body}\n", json!({ "update": meta }));
        let answer = api.text("POST", &format!("/{index}/_bulk?refresh=true"), lines).await.1;
        let answer: Value = serde_json::from_str(&answer).unwrap();
        let hits = api.ok("GET", &format!("/{index}/_search"), Value::Null).await;
        let status = answer["items"][0]["update"]["status"].as_u64().unwrap();
        (status, hits["hits"]["hits"][0]["_routing"].as_str().unwrap_or("none").to_string())
    };
    let now = |status: u64, routing: &str| (status, routing.to_string());
    // Each different, as an update that changes nothing leaves all as it was.
    let count = std::cell::Cell::new(0);
    let changes = |customer: &str| {
        count.set(count.get() + 1);
        json!({ "doc": { "customer": customer, "count": count.get() }, "doc_as_upsert": true })
    };
    let n = |n: u32| json!({ "doc": { "n": n } });

    let id = json!({ "_id": "0" });
    assert_eq!(update("one", id.clone(), changes("kk")).await, now(201, "none"));
    assert_eq!(update("one", id.clone(), changes("kk")).await, now(200, "kk"));
    assert_eq!(update("one", json!({ "_id": "0", "routing": "q" }), n(1)).await, now(200, "kk"));
    assert_eq!(update("one", id, changes("zz")).await, now(200, "zz"));

    // Which of ten values lead to the same shard follows from their hashes.
    let there = json!({ "_id": "0", "routing": "k0" });
    assert_eq!(update("five", there.clone(), changes("k1")).await, now(201, "k0"));
    let mut found = [0, 0];
    for customer in (1..10).map(|n| format!("k{n}")) {
        let (status, _) = update("five", json!({ "_id": "0", "routing": customer }), n(2)).await;
        let (_, routing) = update("five", there.clone(), changes(&customer)).await;
        assert_eq!(routing, if status == 200 { customer } else { "k0".into() });
        found[usize::from(status == 200)] += 1;
        assert_eq!(update("five", there.clone(), changes("k0")).await, now(200, "k0"));
    }
    assert!(found[0] > 0 && found[1] > 0, "{found:?}");
}

/// Versions that pipelines give hold for updates, and for what these insert.
#[tokio::test(flavor = "multi_thread")]
async fn pipelines_give_updated_documents_versions() {
    let api = Api::new();
    let version = json!({ "set": { "field": "_version", "copy_from": "v" } });
    put(&api, "version", json!([version, { "set": { "field": "_version_type", "value": "external" } }]))
        .await;
    api.ok("PUT", "/i", json!({ "settings": { "default_pipeline": "version" } })).await;
    let update = async |id: &str, v: u32| {
        let body = json!({ "doc": { "v": v }, "doc_as_upsert": true });
        let (status, answer) = api.call("POST", &format!("/i/_update/{id}"), body).await;
        (status, answer["_version"].clone())
    };
    assert_eq!(update("1", 5).await, (201, json!(5)));
    assert_eq!(update("1", 9).await, (200, json!(9)));
    assert_eq!(update("1", 7).await.0, 409);
    assert_eq!(api.ok("GET", "/i/_doc/1", Value::Null).await["_source"], json!({ "v": 9 }));
    let bulk = r#"
        {"update":{"_id":"2"}}
        {"doc":{"a":1},"upsert":{"v":9}}
        {"update":{"_id":"2"}}
        {"doc":{"a":1},"upsert":{"v":3}}
        {"index":{"_id":"2"}}
        {"v":7}
    "#;
    let answer: Value = serde_json::from_str(&api.text("POST", "/i/_bulk", bulk).await.1).unwrap();
    let items = &answer["items"];
    assert_eq!((&items[0]["update"]["_version"], &items[1]["update"]["_version"]), (&json!(9), &json!(10)));
    assert_eq!(items[2]["index"]["status"], 409);
}

/// An update cannot take a document away from where it is, but a new one goes
/// where it is sent. The answer has it as it was before all that.
#[tokio::test(flavor = "multi_thread")]
async fn updates_go_where_pipelines_send_them() {
    let api = Api::new();
    let to = |field: &str, from: &str| json!({ "set": { "field": field, "copy_from": from, "if": format!("ctx.{from} != null") } });
    let drop = json!({ "drop": { "if": "ctx.drop == true" } });
    put(
        &api,
        "to",
        json!([to("_index", "index"), to("_id", "id"), drop, { "set": { "field": "seen", "value": 1 } }]),
    )
    .await;
    api.ok("PUT", "/a", json!({ "settings": { "default_pipeline": "to" }, "aliases": { "also-a": {} } }))
        .await;
    let update = async |path: &str, doc: Value| {
        let body = json!({ "doc": doc, "doc_as_upsert": true });
        let (status, answer) = api.call("POST", &format!("/{path}?_source=true"), body).await;
        (status, [&answer["_index"], &answer["_id"], &answer["get"]["_source"]].map(Clone::clone))
    };
    let elsewhere = json!({ "index": "b" });
    assert_eq!(
        update("a/_update/1", elsewhere.clone()).await,
        (201, [json!("b"), json!("1"), elsewhere.clone()])
    );
    assert_eq!(update("a/_update/1", elsewhere).await.0, 409);
    let renamed = json!({ "id": "2x" });
    assert_eq!(update("a/_update/2", renamed.clone()).await, (201, [json!("a"), json!("2x"), renamed]));
    // Behind the alias it is where it is said to be.
    let same = json!({ "index": "a" });
    assert_eq!(update("also-a/_update/3", same.clone()).await, (201, [json!("a"), json!("3"), same]));
    let more = json!({ "index": "a", "n": 1, "seen": 1 });
    assert_eq!(update("also-a/_update/3", json!({ "n": 1 })).await, (200, [json!("a"), json!("3"), more]));
    assert_eq!(update("a/_update/3", json!({ "id": "4" })).await.0, 409);
    assert_eq!(api.call("GET", "/a/_doc/4", Value::Null).await.0, 404);

    for (id, version, source) in [
        ("3", -3, json!({ "index": "a", "seen": 1, "n": 1, "drop": true })),
        ("5", -4, json!({ "drop": true })),
    ] {
        let body = json!({ "doc": { "drop": true }, "doc_as_upsert": true });
        let dropped = api.ok("POST", &format!("/a/_update/{id}?_source=true"), body).await;
        assert_eq!((&dropped["result"], &dropped["_version"]), (&json!("noop"), &json!(version)));
        assert_eq!(dropped["get"], json!({ "found": true, "_source": source }));
    }

    // Where a name leads that no document can be written to matters only for
    // those that are still for it in the end.
    api.ok("PUT", "/c", Value::Null).await;
    let actions = json!([{ "add": { "indices": ["b", "c"], "alias": "both" } }]);
    api.ok("POST", "/_aliases", json!({ "actions": actions })).await;
    let sent = api.ok("PUT", "/both/_doc/7?pipeline=to", json!({ "index": "c" })).await;
    assert_eq!(sent["_index"], "c");
    assert_eq!(api.call("PUT", "/both/_doc/7?pipeline=to", json!({})).await.0, 400);
    let bulk = "{\"index\":{}}\n{\"index\":\"c\"}\n{\"index\":{}}\n{}\n";
    let answer = api.text("POST", "/both/_bulk?pipeline=to", bulk).await.1;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(
        ["0", "1"].map(|n| &answer["items"][n.parse::<usize>().unwrap()]["index"]["status"]),
        [201, 400]
    );
}

/// What pipelines leave alone stays as it was sent.
#[tokio::test(flavor = "multi_thread")]
async fn pipelines_keep_what_is_unusual() {
    let api = Api::new();
    put(&api, "short", json!([{ "script": "ctx.z = 1" }])).await;
    put(&api, "id", json!([{ "rename": { "field": "_id", "target_field": "was" } }])).await;
    let mapping = json!({ "mappings": { "properties": { "x": { "type": "object", "enabled": false } } } });
    api.ok("PUT", "/i", mapping).await;
    // Digits beyond 64 bits, and names that only look like metadata.
    let odd = r#"{"x":{"a":[123456789012345678901234567890,1.5e25],"b":-9223372036854775809},"_type":"t","_if_seq_no":3"#;
    let (status, answer) = api.text("PUT", "/i/_doc/1?pipeline=short", format!("{odd}}}")).await;
    assert_eq!(status, 201, "{answer}");
    let (_, source) = api.text("GET", "/i/_source/1", "").await;
    for part in [
        "[123456789012345678901234567890,1.5",
        "-9223372036854775809",
        r#""_type":"t""#,
        r#""_if_seq_no":3"#,
        r#""z":1"#,
    ] {
        assert!(source.contains(part), "{part} {source}");
    }
    let nameless = api.ok("POST", "/i/_doc?pipeline=id", json!({ "n": 1 })).await;
    let id = nameless["_id"].as_str().unwrap();
    let source = api.ok("GET", &format!("/i/_source/{id}"), Value::Null).await;
    assert_eq!(source, json!({ "n": 1, "was": null }));
}

/// Copies and changes of many documents at once.
#[tokio::test(flavor = "multi_thread")]
async fn queries_send_what_they_find_through_pipelines() {
    let api = Api::new();
    let docs: String =
        (0..250).map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n}}}\n")).collect();
    api.text("POST", "/from/_bulk?refresh=true", docs).await;
    put(
        &api,
        "drop",
        json!([{ "drop": { "if": "ctx.n < 120" } }, { "set": { "field": "seen", "value": true } }]),
    )
    .await;
    let copy = |most: u32| {
        let source = json!({ "index": "from", "sort": ["n"] });
        json!({ "source": source, "max_docs": most, "dest": { "index": format!("to-{most}"), "pipeline": "drop" } })
    };
    let counts = |answer: &Value| {
        ["total", "updated", "created", "noops"].map(|name| answer[name].as_u64().unwrap_or(0))
    };
    // Those that are dropped are done with as well.
    assert_eq!(counts(&api.ok("POST", "/_reindex?refresh=true", copy(130)).await), [130, 120, 10, 0]);
    assert_eq!(counts(&api.ok("POST", "/_reindex?refresh=true", copy(250)).await), [250, 120, 130, 0]);
    assert_eq!(api.ok("GET", "/to-250/_count?q=seen:true", Value::Null).await["count"], 130);
    let answer = api.ok("POST", "/from/_update_by_query?refresh=true&pipeline=drop", Value::Null).await;
    assert_eq!(counts(&answer), [250, 250, 0, 0]);

    // They can only be changed where they are.
    put(&api, "away", json!([{ "set": { "field": "_index", "value": "to-130" } }])).await;
    let away = "/from/_update_by_query?pipeline=away";
    assert_eq!(api.call("POST", away, Value::Null).await.0, 409);
    let answer = api.ok("POST", &format!("{away}&conflicts=proceed"), Value::Null).await;
    assert_eq!((&answer["version_conflicts"], &answer["failures"]), (&json!(250), &json!([])));

    // Nor to where they would not be found by what they were written with.
    let mapping = json!({ "settings": { "number_of_shards": 5 } });
    api.ok("PUT", "/five", mapping).await;
    let docs: String = (0..20).map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{}}\n")).collect();
    api.text("POST", "/five/_bulk?refresh=true", docs).await;
    put(&api, "route", json!([{ "set": { "field": "_routing", "value": "r" } }])).await;
    let path = "/five/_update_by_query?refresh=true&pipeline=route";
    assert_eq!(api.call("POST", path, Value::Null).await.0, 409);
    api.ok("POST", "/five/_refresh", Value::Null).await;
    let answer = api.ok("POST", &format!("{path}&conflicts=proceed"), Value::Null).await;
    let (updated, conflicts) =
        (answer["updated"].as_u64().unwrap(), answer["version_conflicts"].as_u64().unwrap());
    assert!(updated > 0 && conflicts > 0 && updated + conflicts == 20, "{answer}");
    for n in 0..20 {
        api.ok("GET", &format!("/five/_doc/{n}"), Value::Null).await;
    }
}
