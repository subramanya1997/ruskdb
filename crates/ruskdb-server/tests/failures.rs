//! Failure stores of data streams through the REST API.

mod common;

use common::{Api, node_on};
use ruskdb_metastore::{Expired, Expiry};
use serde_json::{Value, json};

const TIME: &str = "2020-12-12T00:00:00Z";
const DAY: u64 = 86_400_000;
/// More than an index waits that its stream has given up.
const WAITED: u64 = 600_000;

/// Streams named `logs*` whose pipeline refuses documents with a field `bad`,
/// and whose mapping wants numbers in `n`.
async fn prepare(api: &Api, options: Value) {
    let fail = json!({ "fail": { "message": "no {{bad}}", "if": "ctx.bad != null", "tag": "judge" } });
    api.ok("PUT", "/_ingest/pipeline/judge", json!({ "processors": [fail] })).await;
    let mut template = json!({
        "settings": { "index.default_pipeline": "judge" },
        "mappings": { "properties": { "n": { "type": "long" } } },
    });
    if !options.is_null() {
        template["data_stream_options"] = options;
    }
    let template = json!({ "index_patterns": ["logs*"], "data_stream": {}, "template": template });
    api.ok("PUT", "/_index_template/t", template).await;
}

async fn with_failures(options: Value) -> Api {
    let api = Api::new();
    prepare(&api, options).await;
    api
}

fn enabled() -> Value {
    json!({ "failure_store": { "enabled": true } })
}

/// What a stream keeps failures in, the one that is written to last.
async fn stores(api: &Api, stream: &str) -> Vec<String> {
    let answer = api.get(&format!("/_data_stream/{stream}")).await;
    let indexes = answer["data_streams"][0]["failure_store"]["indices"].as_array().unwrap();
    indexes.iter().map(|index| index["index_name"].as_str().unwrap().to_string()).collect()
}

/// Sends a document that is refused, and returns the index it is kept in.
async fn fail(api: &Api, stream: &str) -> String {
    let doc = json!({ "@timestamp": TIME, "bad": 1 });
    let kept = api.ok("POST", &format!("/{stream}/_doc?refresh=true"), doc).await;
    assert_eq!(kept["failure_store"], "used", "{kept}");
    kept["_index"].as_str().unwrap().into()
}

async fn count(api: &Api, names: &str) -> u64 {
    api.get(&format!("/{names}/_count")).await["count"].as_u64().unwrap()
}

async fn bulk(api: &Api, index: &str, docs: &[&str]) -> Vec<Value> {
    let lines = docs.iter().map(|doc| format!("{{\"create\":{{\"_index\":\"{index}\"}}}}\n{doc}\n"));
    let (_, answer) = api.text("POST", "/_bulk?refresh=true", lines.collect::<String>()).await;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    answer["items"].as_array().unwrap().iter().map(|item| item["create"].clone()).collect()
}

/// As in Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_stream_refuses_is_kept() {
    let api = with_failures(enabled()).await;
    // The first document creates the stream, though it is not in it.
    let kept = api.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": TIME, "bad": "x" })).await;
    assert_eq!((&kept["result"], &kept["failure_store"]), (&json!("created"), &json!("used")));
    assert_eq!(json!(stores(&api, "logs").await), json!([kept["_index"]]));
    let hits = &api.get("/logs::failures/_search").await["hits"]["hits"];
    let failure = &hits[0]["_source"];
    let document = json!({ "index": "logs", "source": { "@timestamp": TIME, "bad": "x" } });
    assert_eq!(failure["document"], document, "{hits}");
    assert_ne!(failure["@timestamp"], TIME);
    for (name, value) in [
        ("type", json!("fail_processor_exception")),
        ("message", json!("no x")),
        ("pipeline", json!("judge")),
        ("pipeline_trace", json!(["judge"])),
        ("processor_tag", json!("judge")),
        // The one that it is in, if it has a condition.
        ("processor_type", json!("conditional")),
    ] {
        assert_eq!(failure["error"][name], value, "{name}");
    }

    let items = bulk(
        &api,
        "logs",
        &[
            r#"{"@timestamp":1,"n":1}"#,
            r#"{"@timestamp":1,"n":"x"}"#,
            r#"{"@timestamp":1,"bad":2}"#,
            r#"{"n":1}"#,
        ],
    )
    .await;
    for (item, used) in items.iter().zip([false, true, true, true]) {
        assert_eq!(item["status"], 201, "{item}");
        assert_eq!(item["failure_store"] == "used", used, "{item}");
        assert_eq!(item["_index"].as_str().unwrap().starts_with(".fs-logs-"), used, "{item}");
    }
    assert_eq!((count(&api, "logs").await, count(&api, "logs::failures").await), (1, 4));
    assert_eq!((count(&api, "logs,logs::failures").await, count(&api, "*").await), (5, 1));
    // As a new document in any case.
    let lines = "{\"index\":{\"_index\":\"logs-2\"}}\n{\"@timestamp\":1,\"bad\":1}\n";
    let answer = api.text("POST", "/_bulk", lines).await.1;
    assert!(answer.contains(r#"[{"create":{"_index":".fs-logs-2-"#), "{answer}");
    // The pipeline is no longer to blame once it has let a document pass.
    let query = "/logs::failures/_search?q=error.type:document_parsing_exception";
    let hits = &api.get(query).await["hits"]["hits"];
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert!(hits[0]["_source"]["error"]["pipeline"].is_null(), "{hits}");

    // What is the fault of the request is not kept.
    for (path, body) in [
        ("/logs/_doc", ""),
        ("/logs/_doc?op_type=index", r#"{"@timestamp":1}"#),
        ("/logs/_doc?routing=1", r#"{"@timestamp":1}"#),
        ("/logs/_doc?require_alias=true", r#"{"@timestamp":1,"n":"x"}"#),
    ] {
        let method = if path.contains("op_type") { "PUT" } else { "POST" };
        let path = path.replace("_doc?op_type", "_doc/1?op_type");
        let (status, answer) = api.text(method, &path, body).await;
        assert!(status >= 400 && !answer.contains("failure_store"), "{path}: {answer}");
    }
    let created = bulk(&api, "logs", &[r#"{"@timestamp":1,"n":1}"#]).await.remove(0);
    let again = format!("/{}/_create/{}", "logs", created["_id"].as_str().unwrap());
    assert_eq!(api.refused("PUT", &again, json!({ "@timestamp": 1 })).await.0, 409);
    assert_eq!(count(&api, "logs::failures").await, 4);

    // If it cannot be kept, the answer has both reasons.
    let (status, answer) = api.text("POST", "/logs/_doc", r#"{"@timestamp":"#).await;
    assert!(status == 400 && answer.contains(r#""failure_store":"failed""#), "{answer}");
    let store = stores(&api, "logs").await.remove(0);
    api.ok("PUT", &format!("/{store}/_settings"), json!({ "index.blocks.write": true })).await;
    let item = bulk(&api, "logs", &[r#"{"@timestamp":1,"n":"x"}"#]).await.remove(0);
    assert_eq!((&item["status"], &item["failure_store"]), (&json!(400), &json!("failed")), "{item}");
    assert_eq!(item["error"]["type"], "document_parsing_exception");
    assert_eq!(item["error"]["suppressed"][0]["type"], "cluster_block_exception", "{item}");

    // Without a store there is a hint that there could be one.
    api.ok("PUT", "/_data_stream/logs/_options", json!({ "failure_store": { "enabled": false } })).await;
    let item = bulk(&api, "logs", &[r#"{"@timestamp":1,"n":"x"}"#]).await.remove(0);
    assert_eq!((&item["status"], &item["failure_store"]), (&json!(400), &json!("not_enabled")), "{item}");
    let (_, answer) = api.call("POST", "/logs/_doc", json!({ "@timestamp": 1, "bad": 1 })).await;
    assert_eq!(answer["error"]["failure_store"], "not_enabled", "{answer}");
    // An index of its own has none.
    api.ok("PUT", "/i", json!({ "mappings": { "properties": { "n": { "type": "long" } } } })).await;
    let item = bulk(&api, "i", &[r#"{"n":"x"}"#]).await.remove(0);
    assert_eq!((&item["status"], &item["failure_store"]), (&json!(400), &Value::Null), "{item}");

    // With the streams their failures are gone.
    api.ok("DELETE", "/_data_stream/logs*", Value::Null).await;
    assert_eq!(count(&api, ".fs-*").await, 0);
}

/// Whoever may have to send a document again is not told that all is well.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_not_wrong_with_a_document_is_returned() {
    let api = with_failures(enabled()).await;
    assert_eq!(api.text("POST", "/logs-2/_doc", "").await.0, 400);
    assert_eq!(api.call("HEAD", "/logs-2", Value::Null).await.0, 404, "nothing was sent");

    let first = api.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": TIME, "n": 1 })).await;
    let (index, id) = (first["_index"].as_str().unwrap(), first["_id"].as_str().unwrap());
    // A change of a document that is there.
    let current = format!("if_seq_no={}&if_primary_term={}", first["_seq_no"], first["_primary_term"]);
    let bad = json!({ "@timestamp": TIME, "bad": 1 });
    let wrong = json!({ "@timestamp": TIME, "n": "x" });
    for (condition, doc, status) in [
        ("if_seq_no=99&if_primary_term=1", json!({ "@timestamp": TIME, "n": 2 }), 409),
        (&*current, wrong, 400),
        (&*current, bad, 500),
    ] {
        let path = format!("/{index}/_doc/{id}?{condition}");
        let (answered, answer) = api.call("PUT", &path, doc.clone()).await;
        assert_eq!((answered, answer.get("failure_store")), (status, None), "{doc}: {answer}");
        assert!(answer["error"].get("failure_store").is_none(), "{answer}");

        let numbers: Vec<u64> = condition.split(['=', '&']).filter_map(|part| part.parse().ok()).collect();
        let about = json!({
            "_index": index, "_id": id, "if_seq_no": numbers[0], "if_primary_term": numbers[1],
        });
        let lines = format!("{}\n{doc}\n", json!({ "index": about }));
        let answer: Value = serde_json::from_str(&api.text("POST", "/_bulk", lines).await.1).unwrap();
        let item = &answer["items"][0]["index"];
        assert_eq!((&item["status"], item.get("failure_store")), (&json!(status), None), "{answer}");
    }
    assert_eq!(api.get(&format!("/{index}/_doc/{id}")).await["_source"]["n"], 1);
    assert_eq!(count(&api, "logs::failures").await, 0);

    // No room is left on the disk, or somebody wants no more documents.
    let block = async |name: &str, on: bool| {
        let settings = json!({ "index.blocks": { name: on } });
        api.ok("PUT", &format!("/{index}/_settings"), settings).await;
    };
    for (name, status, kept) in [("read_only_allow_delete", 429, 0), ("write", 201, 2)] {
        block(name, true).await;
        let doc = json!({ "@timestamp": TIME, "n": 3 });
        assert_eq!(api.call("POST", "/logs/_doc", doc.clone()).await.0, status, "{name}");
        let item = bulk(&api, "logs", &[&doc.to_string()]).await.remove(0);
        assert_eq!(item["status"], status, "{item}");
        block(name, false).await;
        assert_eq!(count(&api, "logs::failures").await, kept, "{name}");
    }

    let lines = |flag: Value| {
        let about = json!({ "create": { "_index": "logs", "require_alias": flag } });
        format!("{about}\n{{\"@timestamp\":1}}\n")
    };
    let answer = api.text("POST", "/_bulk", lines(json!("true"))).await.1;
    assert!(answer.contains(r#""status":404"#), "{answer}");
    assert_eq!(api.text("POST", "/_bulk", lines(json!("maybe"))).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_that_a_stream_refuses_are_kept() {
    let api = with_failures(enabled()).await;
    api.ok("PUT", "/from", json!({ "mappings": { "properties": { "n": { "type": "keyword" } } } })).await;
    for (id, doc) in [
        json!({ "@timestamp": TIME, "n": 1 }),
        json!({ "@timestamp": TIME, "n": "x" }),
        json!({ "@timestamp": TIME, "bad": 1 }),
        json!({ "n": 1 }),
    ]
    .into_iter()
    .enumerate()
    {
        api.ok("PUT", &format!("/from/_doc/{id}?refresh=true"), doc).await;
    }
    let copy = |to: &str| {
        let to = json!({ "index": to, "op_type": "create" });
        json!({ "conflicts": "proceed", "source": { "index": "from" }, "dest": to })
    };
    let done = api.ok("POST", "/_reindex?refresh=true", copy("logs")).await;
    assert_eq!((&done["created"], &done["failures"]), (&json!(4), &json!([])), "{done}");
    assert_eq!((count(&api, "logs").await, count(&api, "logs::failures").await), (1, 3));
    let hits = &api.get("/logs::failures/_search").await["hits"]["hits"];
    for hit in hits.as_array().unwrap() {
        assert_eq!(hit["_source"]["document"]["index"], "logs", "{hit}");
        assert!(hit["_source"]["document"]["id"].is_string(), "{hit}");
    }
    // One that is there already is a conflict.
    let done = api.ok("POST", "/_reindex?refresh=true", copy("logs")).await;
    assert_eq!((&done["created"], &done["version_conflicts"]), (&json!(3), &json!(1)), "{done}");
    assert_eq!((count(&api, "logs").await, count(&api, "logs::failures").await), (1, 6));

    prepare(&api, json!({ "failure_store": { "enabled": false } })).await;
    let (status, done) = api.call("POST", "/_reindex?refresh=true", copy("logs-2")).await;
    let failures = done["failures"].as_array().unwrap();
    assert!(status >= 400 && !failures.is_empty(), "{done}");
    assert_eq!(done["created"].as_u64().unwrap() + failures.len() as u64, 4, "{done}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whether_a_stream_has_a_failure_store() {
    let api = with_failures(Value::Null).await;
    let is_on = async |stream: &str| {
        let doc = json!({ "@timestamp": TIME, "bad": 1 });
        let kept = api.call("POST", &format!("/{stream}/_doc"), doc).await.0 == 201;
        let told = api.get(&format!("/_data_stream/{stream}")).await;
        assert_eq!(told["data_streams"][0]["failure_store"]["enabled"], kept, "{told}");
        kept
    };
    api.ok("PUT", "/_data_stream/logs-1", Value::Null).await;
    assert!(!is_on("logs-1").await);
    // The cluster says so by name, unless the stream does itself.
    let setting = |names: Value| json!({ "persistent": { "data_streams.failure_store.enabled": names } });
    api.ok("PUT", "/_cluster/settings", setting(json!("logs-1,x*"))).await;
    assert!(is_on("logs-1").await);
    api.ok("PUT", "/_data_stream/logs-2", Value::Null).await;
    assert!(!is_on("logs-2").await);
    api.ok("PUT", "/_data_stream/logs-*/_options", json!({ "failure_store": { "enabled": false } })).await;
    assert!(!is_on("logs-1").await);
    api.ok("DELETE", "/_data_stream/logs-1/_options", Value::Null).await;
    assert!(is_on("logs-1").await);
    // Then the template has a say for new streams only.
    prepare(&api, enabled()).await;
    assert!(is_on("logs-3").await && !is_on("logs-2").await);

    let options = json!({ "failure_store": { "enabled": true, "lifecycle": { "data_retention": "3d" } } });
    api.ok("PUT", "/_data_stream/logs-3/_options", options).await;
    let told = api.get("/_data_stream/logs-3/_options").await;
    let options = json!({
        "enabled": true, "lifecycle": { "enabled": true, "data_retention": "3d" },
    });
    let expected = json!({ "data_streams": [{ "name": "logs-3", "options": { "failure_store": options } }] });
    assert_eq!(told, expected);
    for body in [
        json!({}),
        json!({ "failure_store": {} }),
        json!({ "failure_store": { "enabled": 5 } }),
        json!({ "failure_store": { "enabled": true, "x": 1 } }),
        json!({ "failure_store": { "lifecycle": { "data_retention": "soon" } } }),
        json!({ "x": {} }),
    ] {
        assert_eq!(api.refused("PUT", "/_data_stream/logs-3/_options", body.clone()).await.0, 400, "{body}");
    }
    assert_eq!(api.refused("GET", "/_data_stream/gone/_options", Value::Null).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_are_only_found_if_asked_for() {
    let api = with_failures(enabled()).await;
    let first = fail(&api, "logs").await;
    api.ok("PUT", "/logs/_alias/a", Value::Null).await;
    for (names, found) in
        [("logs", 0), ("a", 0), ("logs::data", 0), ("a::failures", 1), ("l*::failures", 1), ("*", 0)]
    {
        assert_eq!(count(&api, names).await, found, "{names}");
    }
    let rolled = api.ok("POST", "/logs::failures/_rollover", Value::Null).await;
    assert_eq!(rolled["old_index"], first);
    assert_eq!(rolled["new_index"], fail(&api, "logs").await);
    let resolved = api.get("/_resolve/index/lo*::failures").await;
    assert_eq!(resolved["data_streams"][0]["backing_indices"], json!([first, rolled["new_index"]]));
    // The name of the stream means what it has taken.
    for (index, found) in [("logs", 0), ("a", 0), (&*first, 1), (".fs-logs*", 2)] {
        let query = json!({ "query": { "wildcard": { "_index": index } } });
        let answer = api.ok("POST", "/logs::failures/_count", query).await;
        assert_eq!(answer["count"], found, "{index}");
    }
    // The age of a stream is that of all it keeps.
    let stats = api.get("/_data_stream/logs/_stats").await;
    assert!(stats["data_streams"][0]["maximum_timestamp"].as_u64() > Some(1_600_000_000_000), "{stats}");
    // Only its own index can say what is in a failure, by a query as well.
    let script = json!({ "script": { "source": "ctx._source.seen = true" } });
    let changed = api.ok("POST", "/logs::failures/_update_by_query?refresh=true", script).await;
    assert_eq!(changed["updated"], 2);
    assert_eq!(count(&api, "logs::failures").await, 2);

    let unsupported = "unsupported_selector_exception";
    let invalid = "invalid_index_name_exception";
    for (method, path, body, kind) in [
        ("GET", "/logs::x/_search", Value::Null, invalid),
        ("GET", "/logs::failures::data/_count", Value::Null, invalid),
        ("GET", "/logs::failures/_doc/1", Value::Null, unsupported),
        ("PUT", "/logs::failures/_mapping", json!({ "properties": {} }), unsupported),
        ("PUT", "/logs::failures/_alias/b", Value::Null, unsupported),
        ("GET", "/logs::failures/_alias", Value::Null, unsupported),
        ("DELETE", "/logs::failures", Value::Null, unsupported),
        ("GET", "/_data_stream/logs::failures", Value::Null, unsupported),
        ("DELETE", "/_data_stream/logs::failures", Value::Null, unsupported),
        ("POST", "/logs::failures/_doc", json!({ "@timestamp": 1 }), "illegal_argument_exception"),
        ("GET", "/none::failures/_count", Value::Null, "index_not_found_exception"),
    ] {
        assert_eq!(api.refused(method, path, body).await.1, kind, "{method} {path}");
    }

    // Indexes can be taken out and put in, the last one, too.
    let last = rolled["new_index"].as_str().unwrap();
    let change = |kind: &str, index: &str| {
        let about = json!({ "data_stream": "logs", "index": index, "failure_store": true });
        json!({ "actions": [{ kind: about }] })
    };
    for index in [&*first, last] {
        api.ok("POST", "/_data_stream/_modify", change("remove_backing_index", index)).await;
    }
    assert_eq!((stores(&api, "logs").await.len(), count(&api, &first).await), (0, 1));
    api.ok("POST", "/_data_stream/_modify", change("add_backing_index", &first)).await;
    assert_eq!(stores(&api, "logs").await, [&*first]);
    // It is not for new ones, whose fields it may not take.
    let next = fail(&api, "logs").await;
    assert_eq!(stores(&api, "logs").await, [&*first, &next]);
    api.ok("POST", "/_data_stream/_modify", change("remove_backing_index", &next)).await;
    let store = |answer: Value| answer["data_streams"][0]["failure_store"].clone();
    assert_eq!(store(api.get("/_data_stream/logs").await)["rollover_on_write"], true);
    let next = fail(&api, "logs").await;
    assert_eq!(stores(&api, "logs").await, [&*first, &next]);
    // An index that does not get in stays as it is.
    api.ok("PUT", "/other", json!({ "mappings": { "properties": { "@timestamp": { "type": "date" } } } }))
        .await;
    let before = api.node.metastore.refresh("other").await.unwrap();
    let about =
        |failures: bool| json!({ "data_stream": "logs", "index": "other", "failure_store": failures });
    for actions in [
        json!([{ "add_backing_index": about(true) }, { "add_backing_index": about(false) }]),
        json!([
            { "add_backing_index": about(false) },
            { "remove_backing_index": about(false) },
            { "remove_backing_index": about(false) },
        ]),
    ] {
        let body = json!({ "actions": actions });
        assert_eq!(api.refused("POST", "/_data_stream/_modify", body).await.0, 400);
        assert_eq!(api.node.metastore.refresh("other").await.unwrap(), before);
    }
    // One that a stream has given up does not come back by another request.
    api.ok("DELETE", &format!("/{last}"), Value::Null).await;
}

/// What was refused is deleted some time after the last document came into
/// its index, and nothing else ever is.
#[tokio::test(flavor = "multi_thread")]
async fn failures_are_not_kept_for_ever() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (a, b) = (node_on(&bucket, |_| {}), node_on(&bucket, |_| {}));
    let kept_for =
        |time: &str| json!({ "failure_store": { "enabled": true, "lifecycle": { "data_retention": time } } });
    prepare(&a, kept_for("10d")).await;
    a.ok("PUT", "/plain/_doc/1?refresh=true", json!({ "@timestamp": TIME })).await;
    let first = fail(&a, "logs").await;
    a.ok("POST", "/logs/_doc", json!({ "@timestamp": TIME })).await;
    a.ok("POST", "/logs/_rollover", Value::Null).await;
    a.ok("POST", "/logs::failures/_rollover", Value::Null).await;
    let second = fail(&a, "logs").await;
    let now = a.node.storage.now().await.unwrap();
    let at = async |api: &Api, days: u64| {
        // What is too old is announced at first.
        for _ in 0..2 {
            api.node.age_streams(now + days * DAY).await.unwrap();
        }
        stores(api, "logs").await
    };

    // The clock may have been wrong, now or then.
    a.node.age_streams(now - 400 * DAY).await.unwrap();
    assert_eq!(at(&a, 0).await, [&*first, &second]);
    // With 10 days there is a new index every day. This counts from when the
    // document before came in, which is not known to be the last.
    let three = at(&b, 9).await;
    assert_eq!((three.len(), &three[..2]), (3, &[first.clone(), second.clone()][..]));
    assert_eq!(at(&a, 9).await, three, "there is nothing in the last one");

    // What the stream says at that moment counts.
    a.ok("PUT", "/_data_stream/logs/_options", kept_for("30d")).await;
    assert_eq!(at(&b, 11).await, three);
    let off = json!({ "failure_store": { "enabled": true, "lifecycle": { "enabled": false } } });
    a.ok("PUT", "/_data_stream/logs/_options", off).await;
    assert_eq!(at(&b, 1000).await, three);
    a.ok("PUT", "/_data_stream/logs/_options", kept_for("10d")).await;
    // One that must not be deleted does not hold up the others.
    a.ok("PUT", &format!("/{first}/_settings"), json!({ "index.blocks.read_only": true })).await;
    assert_eq!(at(&b, 11).await, [&*first, &three[2]]);
    a.ok("PUT", &format!("/{first}/_settings"), json!({ "index.blocks.read_only": false })).await;
    // Two nodes at once do it once. The last one stays, however old.
    let both = tokio::join!(at(&a, 1000), at(&b, 1000));
    assert_eq!(both, (vec![three[2].clone()], vec![three[2].clone()]));
    // They wait for a while for those who may still read them.
    let given_up = async |after: u64| {
        a.node.age_streams(now + 1000 * DAY + after).await.unwrap();
        let there = [&first, &second].map(|index| format!("/{index}"));
        (a.call("HEAD", &there[0], Value::Null).await.0, a.call("HEAD", &there[1], Value::Null).await.0)
    };
    assert_eq!(given_up(299_000).await, (200, 404), "the second one went long before");
    assert_eq!(given_up(WAITED).await, (404, 404));

    // An index that joined is not known to be old until its age was looked
    // at once.
    fail(&a, "logs").await;
    let about = json!({ "data_stream": "logs", "index": "plain", "failure_store": true });
    a.ok("POST", "/_data_stream/_modify", json!({ "actions": [{ "add_backing_index": about }] })).await;
    let joined = at(&a, 11).await;
    assert_eq!(joined.len(), 3, "a new one follows, as there is a document in the last: {joined:?}");
    assert_eq!(at(&a, 11).await, joined[2..]);
    a.node.age_streams(now + 11 * DAY + WAITED).await.unwrap();
    assert_eq!(a.call("HEAD", "/plain", Value::Null).await.0, 404);

    // Data has no such limit, nor have indexes of their own.
    let data = a.get("/_data_stream/logs").await;
    assert_eq!(data["data_streams"][0]["indices"].as_array().unwrap().len(), 2);
    assert_eq!(count(&a, "logs").await, 1);
    // What is left of a deletion does not hit another index of that name.
    a.ok("PUT", "/plain/_doc/1?refresh=true", json!({ "k": 1 })).await;
    let gone = |uuid: &str| Expiry {
        uuid: uuid.into(),
        stream: "logs".into(),
        ended_at_ms: 1,
        retention: "10d".into(),
        given_up_at_ms: Some(1),
        sealed: true,
    };
    for (uuid, left) in [("earlier".to_string(), 200), (uuid(&a, "plain").await, 404)] {
        let note = |expired: &mut Expired| {
            expired.0.insert("plain".into(), gone(&uuid));
            Ok(())
        };
        a.node.metastore.registry().update(note).await.unwrap();
        // Once that has begun it cannot be put into a stream again.
        let about = json!({ "data_stream": "logs", "index": "plain", "failure_store": true });
        let actions = json!({ "actions": [{ "add_backing_index": about }] });
        if left == 404 {
            assert_eq!(b.refused("POST", "/_data_stream/_modify", actions).await.0, 400);
        }
        b.node.age_streams(now).await.unwrap();
        assert_eq!(a.call("HEAD", "/plain", Value::Null).await.0, left);
    }
}

async fn uuid(api: &Api, index: &str) -> String {
    let settings = api.get(&format!("/{index}/_settings")).await;
    settings[index]["settings"]["index"]["uuid"].as_str().unwrap().into()
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_for_logs_only_get_documents_from_above() {
    let api = Api::new();
    let doc = json!({ "@timestamp": TIME, "message": "x" });
    api.ok("POST", "/logs.a/_doc", doc.clone()).await;
    let (status, _, reason) = api.refused("POST", "/_streams/logs/_enable", Value::Null).await;
    assert_eq!(status, 409, "{reason}");
    api.ok("DELETE", "/logs.a", Value::Null).await;
    api.ok("POST", "/_streams/logs/_enable", Value::Null).await;
    assert_eq!(api.get("/_streams/status").await["logs"]["enabled"], true);
    let to = |name: &str| json!({ "processors": [{ "reroute": { "destination": name } }] });
    api.ok("PUT", "/_ingest/pipeline/down", to("logs.a")).await;
    for path in ["/logs.a/_doc", "/logs/_doc?routing=1", "/logs/_doc?pipeline=down"] {
        assert_eq!(api.refused("POST", path, doc.clone()).await.0, 400, "{path}");
    }
    api.ok("PUT", "/logs", json!({ "settings": { "index.default_pipeline": "down" } })).await;
    assert_eq!(api.ok("POST", "/logs/_doc", doc.clone()).await["_index"], "logs.a");
    api.ok("POST", "/_streams/logs/_disable", Value::Null).await;
    api.ok("POST", "/logs.a/_doc", doc).await;
    assert_eq!(api.refused("POST", "/_streams/other/_enable", Value::Null).await.0, 400);
}
