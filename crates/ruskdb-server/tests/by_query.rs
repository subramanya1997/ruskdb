//! Deleting, updating and copying what a query finds, through the REST API.

use std::collections::BTreeSet;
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

fn node_on(bucket: &str) -> Api {
    trusting(bucket, Duration::ZERO)
}

/// A node that takes what it knows about an index for true for so long.
fn trusting(bucket: &str, manifest_staleness: Duration) -> Api {
    let scratch = tempfile::tempdir().unwrap();
    let mut config = NodeConfig::new(bucket);
    config.ingest.data_dir = scratch.path().into();
    config.ingest.commit_interval = Duration::from_millis(5);
    config.ingest.writer_threads = 1;
    config.ingest.writer_memory_bytes = 32 << 20;
    config.search.manifest_staleness = manifest_staleness;
    let node = Node::open(config).unwrap();
    Api { router: api::router(node.clone()), node, _scratch: scratch }
}

impl Api {
    fn new() -> Self {
        node_on("memory://")
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let method: Method = method.parse().unwrap();
        let body = match body {
            Value::Null => String::new(),
            Value::String(lines) => lines,
            body => body.to_string(),
        };
        let request = Request::builder().method(method).uri(path).body(Body::from(body)).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Calls what has to succeed.
    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    /// The status and reason of an error.
    async fn refused(&self, method: &str, path: &str, body: Value) -> (u16, String) {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status >= 400, "{method} {path}: {status} {answer}");
        (status, answer["error"]["reason"].as_str().unwrap_or_default().to_string())
    }

    /// Fills an index with documents whose id and `n` count from 0, in
    /// several splits.
    async fn fill(&self, index: &str, documents: usize) {
        let ids: Vec<usize> = (0..documents).collect();
        for part in ids.chunks(documents.div_ceil(3).max(1)) {
            let line = |n: &usize| {
                format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n},\"even\":{}}}\n", n.is_multiple_of(2))
            };
            let lines: String = part.iter().map(line).collect();
            let answer = self.ok("POST", &format!("/{index}/_bulk"), Value::String(lines)).await;
            assert_eq!(answer["errors"], false);
        }
    }

    async fn count(&self, index: &str, query: Value) -> u64 {
        let answer = self.ok("POST", &format!("/{index}/_count"), json!({ "query": query })).await;
        answer["count"].as_u64().unwrap()
    }
}

fn all() -> Value {
    json!({ "query": { "match_all": {} } })
}

/// The named counters of an answer.
fn counted<const N: usize>(answer: &Value, names: [&str; N]) -> [u64; N] {
    names.map(|name| answer[name].as_u64().unwrap_or_else(|| panic!("no {name} in {answer}")))
}

#[tokio::test(flavor = "multi_thread")]
async fn deletes_and_updates_what_a_query_finds() {
    let api = Api::new();
    api.fill("a", 100).await;
    let even = json!({ "query": { "term": { "even": true } } });
    let answer = api.ok("POST", "/a/_delete_by_query?scroll_size=7", even.clone()).await;
    assert_eq!(counted(&answer, ["total", "deleted", "version_conflicts"]), [50, 50, 0]);
    assert_eq!((&answer["failures"], &answer["requests_per_second"]), (&json!([]), &json!(-1.0)));
    assert_eq!(
        (api.count("a", all()["query"].clone()).await, api.count("a", even["query"].clone()).await),
        (50, 0)
    );

    // A field that the mapping has only now.
    let mapping =
        json!({ "properties": { "n": { "type": "long", "fields": { "k": { "type": "keyword" } } } } });
    api.ok("PUT", "/a/_mapping", mapping).await;
    let seven = json!({ "term": { "n.k": "7" } });
    assert_eq!(api.count("a", seven.clone()).await, 0);
    let answer = api.ok("POST", "/a/_update_by_query?slices=3&scroll_size=4", Value::Null).await;
    assert_eq!(counted(&answer, ["total", "updated", "deleted"]), [50, 50, 0]);
    let slices = answer["slices"].as_array().unwrap();
    assert_eq!(slices.iter().map(|slice| slice["updated"].as_u64().unwrap()).sum::<u64>(), 50);
    assert_eq!(api.count("a", seven).await, 1);
    assert_eq!(api.ok("GET", "/a/_doc/7", Value::Null).await["_version"], 2);

    // The others stay for each time there is a limit.
    for (url, deleted) in [("max_docs=3", 3), ("max_docs=5&slices=2&scroll_size=1", 5)] {
        let answer = api.ok("POST", &format!("/a/_delete_by_query?{url}"), all()).await;
        assert_eq!(counted(&answer, ["total", "deleted"]), [deleted, deleted]);
    }
    assert_eq!(api.count("a", all()["query"].clone()).await, 42);
    // Slices that are asked for one by one stay the same while the index
    // changes.
    for id in 0..3 {
        let slice = json!({ "slice": { "id": id, "max": 3 }, "query": { "match_all": {} } });
        api.ok("POST", "/a/_delete_by_query", slice).await;
    }
    assert_eq!(api.count("a", all()["query"].clone()).await, 0);

    // Only what an alias shows.
    api.fill("b", 10).await;
    let alias = json!({ "actions": [{ "add": { "index": "b", "alias": "few", "filter": { "range": { "n": { "lt": 3 } } } } }] });
    api.ok("POST", "/_aliases", alias).await;
    assert_eq!(api.ok("POST", "/few/_delete_by_query", all()).await["deleted"], 3);
    api.ok("PUT", "/b/_settings", json!({ "index.blocks.write": true })).await;
    let (status, answer) = api.call("POST", "/b/_delete_by_query", all()).await;
    assert_eq!((status, answer["failures"].as_array().unwrap().len()), (403, 7));
    assert_eq!(api.refused("POST", "/none/_delete_by_query", all()).await.0, 404);
    let nothing = api.ok("POST", "/none*/_update_by_query", Value::Null).await;
    assert_eq!(counted(&nothing, ["total", "batches"]), [0, 0]);
}

/// A least score decides what is deleted, and it is that of the search, for
/// which it matters how common a word is in the whole index.
#[tokio::test(flavor = "multi_thread")]
async fn deletes_by_the_scores_that_the_search_shows() {
    let api = Api::new();
    for split in 0..5 {
        let line = |n: usize| {
            let text = if n % 40 < 4 + 6 * split { "quick fox" } else { "slow fox" };
            format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"t\":\"{text}\"}}\n")
        };
        let lines: String = (split * 40..(split + 1) * 40).map(line).collect();
        api.ok("POST", "/a/_bulk", Value::String(lines)).await;
    }
    let least = |score: f64| {
        json!({ "query": { "function_score": {
            "query": { "match": { "t": "quick" } }, "functions": [{ "weight": 1 }], "min_score": score
        } } })
    };
    let best = api.ok("POST", "/a/_search", least(0.0)).await["hits"]["max_score"].as_f64().unwrap();
    for (least, found) in [(least(best + 0.1), 0), (least(best - 0.1), 80)] {
        let hits = api.ok("POST", "/a/_search", least.clone()).await;
        assert_eq!(hits["hits"]["total"]["value"], found);
        assert_eq!(api.count("a", least["query"].clone()).await, found);
        let answer = api.ok("POST", "/a/_delete_by_query", least).await;
        assert_eq!(counted(&answer, ["total", "deleted"]), [found, found]);
        assert_eq!(api.count("a", all()["query"].clone()).await, 200 - found);
    }
}

/// Another node changes documents all the time while they are being updated
/// and deleted. Whoever changes a document last has the last word, and
/// nobody's change is lost.
#[tokio::test(flavor = "multi_thread")]
async fn never_overwrites_what_has_changed_meanwhile() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (one, other) = (node_on(&bucket), node_on(&bucket));
    one.fill("a", 3000).await;
    let changes = async {
        let mut changed = BTreeSet::new();
        for round in 0..6 {
            let ids: Vec<usize> = (0..20).map(|n| (n * 149 + round * 37) % 3000).collect();
            let line =
                |id: &usize| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{{\"n\":{id},\"mine\":true}}\n");
            let lines: String = ids.iter().map(line).collect();
            assert_eq!(other.ok("POST", "/a/_bulk", Value::String(lines)).await["errors"], false);
            changed.extend(ids);
        }
        changed
    };
    let updates = async {
        let mut done = Vec::new();
        for slices in [1, 3] {
            let path = format!("/a/_update_by_query?conflicts=proceed&scroll_size=100&slices={slices}");
            done.push(one.ok("POST", &path, Value::Null).await);
        }
        done
    };
    let (changed, done) = tokio::join!(changes, updates);
    for answer in &done {
        let [total, updated, conflicts] = counted(answer, ["total", "updated", "version_conflicts"]);
        assert_eq!((total, updated + conflicts), (3000, 3000), "{answer}");
    }
    let mine = json!({ "term": { "mine": true } });
    assert_eq!(one.count("a", mine.clone()).await, changed.len() as u64);
    assert_eq!(one.count("a", all()["query"].clone()).await, 3000);

    // What is written again while everything is deleted stays.
    let again = async {
        let line = |n: usize| format!("{{\"index\":{{\"_id\":\"{}\"}}}}\n{{\"again\":true}}\n", n * 70);
        for ids in [0..15, 15..40] {
            let lines = Value::String(ids.map(line).collect());
            assert_eq!(other.ok("POST", "/a/_bulk", lines).await["errors"], false);
        }
    };
    let query = json!({ "query": { "bool": { "must_not": { "term": { "again": true } } } } });
    let (deleted, ()) =
        tokio::join!(one.ok("POST", "/a/_delete_by_query?conflicts=proceed&scroll_size=50", query), again);
    assert_eq!(one.count("a", json!({ "term": { "again": true } })).await, 40, "{deleted}");
    assert_eq!(one.count("a", all()["query"].clone()).await, 40);
}

/// The new index has the same ids, with the same sequence numbers.
#[tokio::test(flavor = "multi_thread")]
async fn never_touches_an_index_made_again_through_another_node() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (one, other) = (trusting(&bucket, Duration::from_secs(60)), node_on(&bucket));
    for (index, operation) in [("a", "_delete_by_query"), ("b", "_update_by_query")] {
        one.fill(index, 6).await;
        let slowly = "wait_for_completion=false&scroll_size=1&requests_per_second=0.01&conflicts=proceed";
        let begun = one.ok("POST", &format!("/{index}/{operation}?{slowly}"), all()).await;
        let task = begun["task"].as_str().unwrap();
        while one.ok("GET", &format!("/_tasks/{task}"), Value::Null).await["task"]["status"]["batches"] == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        other.ok("DELETE", &format!("/{index}"), Value::Null).await;
        other.fill(index, 6).await;
        one.ok("POST", &format!("/_reindex/{task}/_rethrottle?requests_per_second=-1"), Value::Null).await;
        one.ok("GET", &format!("/_tasks/{task}?wait_for_completion=true"), Value::Null).await;
        for id in 0..6 {
            let now = other.call("GET", &format!("/{index}/_doc/{id}"), Value::Null).await.1;
            assert_eq!((&now["found"], &now["_version"]), (&json!(true), &json!(1)), "{operation}: {now}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_documents_between_indexes() {
    let api = Api::new();
    api.fill("a", 30).await;
    api.ok("PUT", "/a/_doc/30?routing=r&version=7&version_type=external", json!({ "n": 30, "x": 1 })).await;
    let copy = |source: Value, dest: Value| json!({ "source": source, "dest": dest });
    let from = json!({ "index": "a" });

    let body = copy(json!({ "index": "a", "size": 4 }), json!({ "index": "b" }));
    let answer = api.ok("POST", "/_reindex?slices=2", body).await;
    assert_eq!(counted(&answer, ["total", "created", "updated"]), [31, 31, 0]);
    let copied = api.ok("GET", "/b/_doc/30?routing=r", Value::Null).await;
    assert_eq!(
        (&copied["_version"], &copied["_routing"], &copied["_source"]["n"]),
        (&json!(1), &json!("r"), &json!(30))
    );
    let again = api.ok("POST", "/_reindex", copy(from.clone(), json!({ "index": "b" }))).await;
    assert_eq!(counted(&again, ["created", "updated"]), [0, 31]);

    // Only what is not there yet, and only a part of it.
    api.fill("c", 10).await;
    let mut body =
        copy(json!({ "index": "a", "_source": ["n"] }), json!({ "index": "c", "op_type": "create" }));
    let (status, answer) = api.call("POST", "/_reindex", body.clone()).await;
    assert_eq!((status, answer["failures"].as_array().unwrap().len()), (409, 10));
    assert_eq!(counted(&answer, ["created", "version_conflicts"]), [21, 10]);
    body["conflicts"] = json!("proceed");
    let answer = api.ok("POST", "/_reindex", body).await;
    assert_eq!(counted(&answer, ["created", "version_conflicts"]), [0, 31]);
    let copied = api.ok("GET", "/c/_doc/30?routing=r", Value::Null).await;
    assert_eq!(copied["_source"], json!({ "n": 30 }));

    // With their versions, and the largest first.
    let source = json!({ "index": ["a", "b"], "sort": { "n": "desc" }, "size": 1 });
    let mut body = copy(source, json!({ "index": "d", "version_type": "external", "routing": "=q" }));
    (body["max_docs"], body["conflicts"]) = (json!(2), json!("proceed"));
    let answer = api.ok("POST", "/_reindex", body).await;
    // The second is the copy of the first with a lower version.
    assert_eq!(counted(&answer, ["created", "version_conflicts"]), [2, 1], "{answer}");
    let copied = api.ok("GET", "/d/_doc/30?routing=q", Value::Null).await;
    assert_eq!((&copied["_version"], &copied["_routing"]), (&json!(7), &json!("q")));

    let alias = json!({ "actions": [{ "add": { "index": "a", "alias": "also-a" } }] });
    api.ok("POST", "/_aliases", alias).await;
    for (source, dest, status, why) in [
        ("a", json!({ "index": "also-a" }), 400, "cannot write into an index its reading from [a]"),
        ("*", json!({ "index": "a" }), 400, "cannot write into an index its reading from [a]"),
        ("none", json!({ "index": "e" }), 404, "no such index"),
    ] {
        let (found, reason) = api.refused("POST", "/_reindex", copy(json!({ "index": source }), dest)).await;
        assert!(found == status && reason.contains(why), "{found} {reason}");
    }
    let to_alias = copy(from, json!({ "index": "e" }));
    assert_eq!(api.refused("POST", "/_reindex?require_alias=true", to_alias).await.0, 404);

    // There is no task for a query that means nothing.
    let bad = json!({ "query": { "nope": {} } });
    let (status, why) = api.refused("POST", "/a/_delete_by_query?wait_for_completion=false", bad).await;
    assert_eq!((status, why.as_str()), (400, "unknown query [nope]"));
}

/// The source loses and gains documents on another node, which also merges
/// it, while it is copied slowly.
/// The same goes for documents that are written one by one.
#[tokio::test(flavor = "multi_thread")]
async fn targets_have_a_say_in_what_is_written() {
    let api = Api::new();
    let copy = |dest: Value| json!({ "source": { "index": "a" }, "dest": dest });
    for (id, routing) in [("1", ""), ("2", "?routing=r"), ("3", "?routing=other")] {
        api.ok("PUT", &format!("/a/_doc/{id}{routing}"), json!({ "n": 1 })).await;
    }

    // An alias that says how to route.
    api.ok("PUT", "/b", json!({ "aliases": { "to-b": { "index_routing": "r" } } })).await;
    let (status, answer) = api.call("POST", "/_reindex", copy(json!({ "index": "to-b" }))).await;
    assert_eq!((status, counted(&answer, ["created"])), (400, [2]), "{answer}");
    let [failure] = &answer["failures"].as_array().unwrap()[..] else { panic!("{answer}") };
    let why = "Alias [to-b] has index routing associated with it [r], and was provided with routing value \
               [other], rejecting operation";
    assert_eq!((&failure["index"], &failure["id"]), (&json!("to-b"), &json!("3")));
    assert_eq!(failure["cause"]["reason"], why);
    let lines = "{\"index\":{\"_id\":\"4\"}}\n{}\n{\"delete\":{\"_id\":\"1\",\"routing\":\"other\"}}\n";
    let answer = api.ok("POST", "/to-b/_bulk", lines.into()).await;
    assert_eq!(answer["items"][1]["delete"]["error"]["reason"], why, "{answer}");
    let lines = "{\"index\":{\"_id\":\"6\"}}\n{}\n{\"index\":{\"_id\":\"7\",\"routing\":\"r\"}}\n{}\n";
    let answer = api.ok("POST", "/to-b/_bulk?routing=other", lines.into()).await;
    assert_eq!(answer["items"][0]["index"]["error"]["reason"], why, "{answer}");
    let several = json!({ "index_routing": "r,s" });
    let refused = api.refused("PUT", "/b/_alias/to-b", several).await;
    assert_eq!(refused, (400, "alias [to-b] has several index routing values associated with it".into()));
    api.ok("POST", "/to-b/_update/5", json!({ "doc": {}, "doc_as_upsert": true })).await;
    assert_eq!(api.refused("PUT", "/to-b/_doc/6?routing=other", json!({})).await, (400, why.into()));
    for id in [1, 2, 4, 5, 7] {
        let found = api.ok("GET", &format!("/b/_doc/{id}?routing=r"), Value::Null).await;
        assert_eq!(found["_routing"], "r", "{found}");
    }
    assert_eq!(api.ok("GET", "/to-b/_doc/4", Value::Null).await["found"], true);
    for (method, path) in [("GET", "_doc/4"), ("GET", "_source/4"), ("GET", "_termvectors/4")] {
        let path = format!("/to-b/{path}?routing=other");
        assert_eq!(api.refused(method, &path, Value::Null).await, (400, why.into()), "{path}");
    }
    let all = json!({ "query": { "match_all": {} } });
    assert_eq!(api.refused("POST", "/to-b/_explain/4?routing=other", all).await, (400, why.into()));
    let docs = json!({ "docs": [{ "_id": "4" }, { "_id": "4", "routing": "other" }] });
    let answer = api.ok("POST", "/to-b/_mget", docs).await;
    assert_eq!(answer["docs"][0]["found"], true, "{answer}");
    assert_eq!(answer["docs"][1]["error"]["reason"], why, "{answer}");
    let answer = api.ok("POST", "/_reindex", copy(json!({ "index": "c", "routing": "=" }))).await;
    assert_eq!(counted(&answer, ["created"]), [3]);
    assert_eq!(api.ok("GET", "/c/_doc/3", Value::Null).await.get("_routing"), None);

    // One that leads nowhere, whether or not there is something to copy.
    let nowhere = json!({ "actions": [
        { "add": { "index": "b", "alias": "both" } }, { "add": { "index": "c", "alias": "both" } },
    ] });
    api.ok("POST", "/_aliases", nowhere).await;
    let mut body = copy(json!({ "index": "both" }));
    body["source"]["query"] = json!({ "term": { "n": 99 } });
    let (status, why) = api.refused("POST", "/_reindex", body).await;
    assert!(status == 400 && why.contains("no write index is defined for alias [both]"), "{why}");

    // An index whose mapping must stay as it is.
    let fixed = json!({
        "settings": { "index.blocks.metadata": true }, "mappings": { "properties": { "m": { "type": "long" } } },
    });
    api.ok("PUT", "/fixed", fixed).await;
    let (status, answer) = api.call("POST", "/_reindex", copy(json!({ "index": "fixed" }))).await;
    assert_eq!((status, counted(&answer, ["created"])), (403, [0]), "{answer}");
    assert_eq!(answer["failures"][0]["cause"]["type"], "cluster_block_exception", "{answer}");
    let lines = "{\"index\":{}}\n{\"m\":1}\n{\"index\":{}}\n{\"n\":1}\n{\"index\":{}}\n{\"m\":2}\n";
    let answer = api.ok("POST", "/fixed/_bulk", lines.into()).await;
    let status = |n: usize| answer["items"][n]["index"]["status"].as_u64().unwrap();
    assert_eq!([status(0), status(1), status(2)], [201, 403, 201], "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_the_source_as_it_was() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (one, other) = (node_on(&bucket), node_on(&bucket));
    one.fill("a", 120).await;
    let body = json!({ "source": { "index": "a", "size": 20 }, "dest": { "index": "b" } });
    let slowly = "/_reindex?wait_for_completion=false&requests_per_second=0.01";
    let id = one.ok("POST", slowly, body).await["task"].as_str().unwrap().to_string();
    let task = format!("/_tasks/{id}");
    while one.ok("GET", &task, Value::Null).await["task"]["status"]["created"] != 20 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let odd = json!({ "query": { "term": { "even": false } } });
    assert_eq!(other.ok("POST", "/a/_delete_by_query", odd).await["deleted"], 60);
    other.ok("PUT", "/a/_doc/new", json!({ "n": -1 })).await;
    other.ok("POST", "/a/_forcemerge", Value::Null).await;
    let faster = format!("/_reindex/{id}/_rethrottle?requests_per_second=-1");
    one.ok("POST", &faster, Value::Null).await;
    let done = one.ok("GET", &format!("{task}?wait_for_completion=true"), Value::Null).await;
    assert_eq!(counted(&done["response"], ["total", "created", "batches"]), [120, 120, 6]);
    assert!(done["response"]["throttled_millis"].as_u64().unwrap() > 0, "{done}");
    let found = [one.count("a", all()["query"].clone()).await, one.count("b", all()["query"].clone()).await];
    assert_eq!(found, [61, 120]);
}

/// Tasks can be followed, changed and ended through any node.
#[tokio::test(flavor = "multi_thread")]
async fn tasks_go_on_by_themselves() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (one, other) = (node_on(&bucket), node_on(&bucket));
    one.fill("a", 40).await;
    let slowly = "wait_for_completion=false&scroll_size=1&requests_per_second=0.01";
    let begin = async |path: &str, body: Value| {
        one.ok("POST", path, body).await["task"].as_str().unwrap().to_string()
    };
    let id = begin(&format!("/a/_update_by_query?{slowly}"), Value::Null).await;
    for node in [&one, &other] {
        let task = node.ok("GET", &format!("/_tasks/{id}"), Value::Null).await;
        assert_eq!(
            (&task["completed"], &task["task"]["description"]),
            (&json!(false), &json!("update-by-query [a]"))
        );
        let listed = node.ok("GET", "/_tasks?actions=*byquery&detailed&group_by=none", Value::Null).await;
        assert_eq!(listed["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(listed["tasks"][0]["status"]["requests_per_second"], 0.01);
    }
    let wait = format!("/_tasks/{id}?wait_for_completion=true");
    assert_eq!(other.refused("GET", &format!("{wait}&timeout=50ms"), Value::Null).await.0, 429);
    // The one that runs it hears of what is asked of the other.
    let faster = format!("/_update_by_query/{id}/_rethrottle?requests_per_second=-1");
    let changed = other.ok("POST", &faster, Value::Null).await;
    assert_eq!(changed["nodes"].as_object().unwrap().len(), 1, "{changed}");
    let done = other.ok("GET", &wait, Value::Null).await;
    assert_eq!((&done["completed"], &done["response"]["updated"]), (&json!(true), &json!(40)));
    assert_eq!(done["task"]["status"]["throttled_until_millis"], 0);
    assert_eq!(one.ok("GET", &format!("/_tasks/{id}"), Value::Null).await["response"], done["response"]);

    // Ended early, which its result says.
    let body = json!({ "source": { "index": "a", "size": 1 }, "dest": { "index": "b" } });
    let slow_copy = "/_reindex?wait_for_completion=false&requests_per_second=0.01&slices=2";
    let id = begin(slow_copy, body.clone()).await;
    let listed = other.ok("GET", "/_reindex", Value::Null).await;
    assert_eq!((listed["reindex"].as_array().unwrap().len(), &listed["reindex"][0]["id"]), (1, &json!(id)));
    let ended = one.ok("POST", &format!("/_reindex/{id}/_cancel"), Value::Null).await;
    assert_eq!((&ended["completed"], &ended["cancelled"]), (&json!(true), &json!(true)));
    let status = &ended["response"];
    assert_eq!(
        (&status["canceled"], &status["slices"][1]["slice_id"]),
        (&json!("by user request"), &json!(1))
    );
    assert!(status["created"].as_u64().unwrap() <= 2, "{ended}");
    assert_eq!(one.refused("POST", &format!("/_reindex/{id}/_cancel"), Value::Null).await.0, 404);
    let missing = one.ok("POST", &format!("/_tasks/{id}/_cancel"), Value::Null).await;
    assert_eq!(missing["node_failures"][0]["caused_by"]["type"], "resource_not_found_exception");

    // What goes wrong is told by the task.
    let nowhere = json!({ "source": { "index": "none" }, "dest": { "index": "b" } });
    let id = begin("/_reindex?wait_for_completion=false", nowhere).await;
    let failed = other.ok("GET", &format!("/_tasks/{id}?wait_for_completion"), Value::Null).await;
    assert_eq!(failed["error"]["type"], "index_not_found_exception");
    assert_eq!(other.refused("GET", "/_tasks/none:1", Value::Null).await.0, 404);
    assert_eq!(other.refused("GET", "/_tasks/none", Value::Null).await.0, 400);
    let id = begin("/a/_forcemerge?wait_for_completion=false", Value::Null).await;
    let merged = other.ok("GET", &format!("/_tasks/{id}?wait_for_completion"), Value::Null).await;
    assert_eq!(merged["response"]["acknowledged"], true);

    // A node that stops ends its tasks and says so, to those that wait too.
    let id = begin(slow_copy, body.clone()).await;
    let waiting = one.call("POST", "/_reindex?requests_per_second=0.01", body);
    let stopping = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        one.node.shutdown().await;
    };
    let ((status, answer), ()) = tokio::join!(waiting, stopping);
    assert_eq!((status, &answer["canceled"]), (200, &json!("the node is shutting down")));
    let task = other.ok("GET", &format!("/_tasks/{id}"), Value::Null).await;
    assert_eq!((&task["completed"], &task["response"]["canceled"]), (&json!(true), &answer["canceled"]));
    assert_eq!(one.call("POST", "/a/_update_by_query", Value::Null).await.0, 503);
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_decide_what_becomes_of_documents() {
    let api = Api::new();
    api.fill("a", 30).await;
    let update = |source: &str| json!({ "script": { "source": source, "params": { "add": 100 } } });
    let script = "if (ctx._source.n < 5) { ctx.op = 'delete' } else if (ctx._source.even) { ctx.op = 'noop' } \
                  else { ctx._source.n += params.add; ctx._source.v = ctx._version }";
    let answer = api.ok("POST", "/a/_update_by_query?slices=3&scroll_size=4", update(script)).await;
    assert_eq!(counted(&answer, ["total", "deleted", "noops", "updated"]), [30, 5, 12, 13]);
    let changed = api.ok("GET", "/a/_doc/7", Value::Null).await;
    assert_eq!(changed["_source"], json!({ "n": 107, "even": false, "v": -1 }));

    // One mistake, and nothing of its page is written.
    let fails = "if (ctx._source.n == 8) { throw new IllegalArgumentException('no') } ctx._source.n = 0";
    let (status, answer) = api.call("POST", "/a/_update_by_query", update(fails)).await;
    assert_eq!((status, &answer["error"]["type"]), (400, &json!("script_exception")), "{answer}");
    assert_eq!(answer["error"]["caused_by"]["reason"], "no");
    assert_eq!(api.count("a", json!({ "term": { "n": 0 } })).await, 0);
    // It is compiled for the first document, so not here.
    let mut nothing = update("a b");
    nothing["query"] = json!({ "term": { "n": 1000 } });
    assert_eq!(api.ok("POST", "/a/_update_by_query", nothing).await["total"], 0);
    assert!(api.refused("POST", "/a/_update_by_query", update("a b")).await.1.contains("compile error"));

    let stored = json!({ "script": { "lang": "painless", "source": "ctx._source.n = params.n" } });
    api.ok("PUT", "/_scripts/set", stored).await;
    let by_name = json!({ "script": { "id": "set", "params": { "n": 5 } } });
    assert_eq!(api.ok("POST", "/a/_update_by_query", by_name.clone()).await["updated"], 25);
    assert_eq!(api.count("a", json!({ "term": { "n": 5 } })).await, 25);
    api.ok("DELETE", "/_scripts/set", Value::Null).await;
    assert_eq!(api.refused("POST", "/a/_update_by_query", by_name).await.0, 404);

    // Large documents are written before there are too many of them.
    let grows = update("String s = 'x'; for (int i = 0; i < 19; i++) { s += s } ctx._source.s = s");
    assert_eq!(api.ok("POST", "/a/_update_by_query", grows).await["updated"], 25);

    // A script that does not end does so with its task.
    let endless = json!({ "script": "while (System.currentTimeMillis() > 0) {}" });
    let begun = api.ok("POST", "/a/_update_by_query?wait_for_completion=false", endless).await;
    let id = begun["task"].as_str().unwrap();
    while api.ok("GET", &format!("/_tasks/{id}"), Value::Null).await["task"]["status"]["batches"] == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    api.ok("POST", &format!("/_tasks/{id}/_cancel"), Value::Null).await;
    let ended = api.ok("GET", &format!("/_tasks/{id}?wait_for_completion=true"), Value::Null).await;
    assert_eq!(ended["error"]["type"], "task_cancelled_exception", "{ended}");
    assert_eq!(ended["task"]["status"]["canceled"], "by user request");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_decide_where_copies_go() {
    let api = Api::new();
    for n in 1..=4 {
        let path = format!("/a/_doc/{n}?version=5&version_type=external&routing=r");
        api.ok("PUT", &path, json!({ "n": n })).await;
    }
    let copy = |dest: Value, source: &str| json!({ "source": { "index": "a" }, "dest": dest, "script": { "source": source } });
    let script = "if (ctx._source.n == 1) { ctx._index = 'c'; ctx._id = 'x'; ctx._routing = null } \
                  else if (ctx._source.n == 2) { ctx._id = null; ctx._version = null } \
                  else if (ctx._source.n == 3) { ctx._version += 4 }";
    let to = json!({ "index": "b", "version_type": "external", "routing": "=q" });
    assert_eq!(api.ok("POST", "/_reindex", copy(to.clone(), script)).await["created"], 4);
    let moved = api.ok("GET", "/c/_doc/x", Value::Null).await;
    assert_eq!((&moved["_version"], moved.get("_routing")), (&json!(5), None));
    for (id, version) in [(3, 9), (4, 5)] {
        let copied = api.ok("GET", &format!("/b/_doc/{id}?routing=q"), Value::Null).await;
        assert_eq!((&copied["_version"], &copied["_routing"]), (&json!(version), &json!("q")));
    }
    assert_eq!(api.count("b", all()["query"].clone()).await, 3);
    assert_eq!(api.call("GET", "/b/_doc/2", Value::Null).await.0, 404);

    // Of copies with the same id, the last in the order that was asked for.
    api.fill("many", 12_000).await;
    for (order, last) in [("asc", 11_999), ("desc", 0)] {
        let mut body = copy(json!({ "index": "one" }), "ctx._id = 'same'");
        body["source"] = json!({ "index": "many", "sort": { "n": order } });
        let answer = api.ok("POST", "/_reindex", body).await;
        assert_eq!(counted(&answer, ["total", "batches"]), [12_000, 12]);
        assert_eq!(api.ok("GET", "/one/_doc/same", Value::Null).await["_source"]["n"], last);
    }

    let plain = json!({ "index": "b" });
    let deletes = copy(plain.clone(), "ctx.op = ctx._source.n > 2 ? 'delete' : 'noop'");
    let answer = api.ok("POST", "/_reindex", deletes).await;
    assert_eq!(counted(&answer, ["deleted", "noops"]), [2, 2]);
    let (one, long) = ("1: id is missing;2: id is missing;", "x".repeat(600));
    for (dest, script, why) in [
        (&plain, "ctx._id = null; ctx.op = 'delete'", one),
        (&plain, "ctx._version = 3", "1: internal versioning can not be used"),
        (&to, "ctx._id = null", "1: an id must be provided if version type or value are set;"),
        (&to, "ctx._version = -5", "illegal version value [-5] for version type [EXTERNAL]"),
        (&plain, "ctx._id = ''", "must not be empty"),
        (&plain, &format!("ctx._id = '{long}'"), "is too long, must be no longer than 512 bytes"),
    ] {
        let (status, reason) = api.refused("POST", "/_reindex", copy(dest.clone(), script)).await;
        assert!(status == 400 && reason.contains(why), "{script}: {status} {reason}");
    }
    let (status, answer) =
        api.call("POST", "/_reindex", copy(plain.clone(), "ctx._index = 'NO' + ctx._id")).await;
    assert_eq!((status, answer["failures"].as_array().unwrap().len()), (400, 4), "{answer}");
}
