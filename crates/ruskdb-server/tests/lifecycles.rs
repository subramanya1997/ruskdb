//! Lifecycles of data streams through the REST API.

mod common;

use std::time::Duration;

use common::{Api, node_on};
use ruskdb_metastore::{Expired, Manifest};
use ruskdb_server::NodeConfig;
use serde_json::{Value, json};

const TIME: &str = "2020-12-12T00:00:00Z";
const DAY: u64 = 86_400_000;
/// More than an index waits that its stream has given up.
const WAITED: u64 = 600_000;

/// A template for streams of this name.
async fn template(api: &Api, name: &str, template: Value) {
    let body = json!({ "index_patterns": [format!("{name}*")], "data_stream": {}, "template": template });
    api.ok("PUT", &format!("/_index_template/{name}"), body).await;
}

/// The indexes of a stream, the one that is written to last.
async fn indexes(api: &Api, stream: &str) -> Vec<String> {
    let answer = api.get(&format!("/_data_stream/{stream}")).await;
    let indexes = answer["data_streams"][0]["indices"].as_array().unwrap();
    indexes.iter().map(|index| index["index_name"].as_str().unwrap().to_string()).collect()
}

/// Writes to a stream that then goes on with a new index.
async fn fill(api: &Api, stream: &str) {
    api.ok("POST", &format!("/{stream}/_doc?refresh=true"), json!({ "@timestamp": TIME })).await;
    api.ok("POST", &format!("/{stream}/_rollover"), Value::Null).await;
}

async fn keep(api: &Api, stream: &str, lifecycle: Value) {
    api.ok("PUT", &format!("/_data_stream/{stream}/_lifecycle"), lifecycle).await;
}

/// Documents are deleted some time after the last one came into their index,
/// if their stream says so, and nothing else ever is.
#[tokio::test(flavor = "multi_thread")]
async fn documents_are_kept_for_as_long_as_their_stream_says() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (a, b) = (node_on(&bucket, |_| {}), node_on(&bucket, |_| {}));
    template(&a, "logs", json!({ "lifecycle": { "data_retention": "10d" } })).await;
    template(&a, "old", json!({})).await;
    a.ok("PUT", "/plain/_doc/1", json!({ "@timestamp": TIME })).await;
    for stream in ["logs", "old"] {
        fill(&a, stream).await;
        fill(&a, stream).await;
    }
    let (logs, old) = (indexes(&a, "logs").await, indexes(&a, "old").await);
    // Those that are there already do not get what their template says now.
    template(&a, "old", json!({ "lifecycle": { "data_retention": "1d" } })).await;
    let now = a.node.storage.now().await.unwrap();
    let at = async |api: &Api, days: u64| {
        // What is too old is announced at first.
        for _ in 0..2 {
            api.node.age_streams(now + days * DAY).await.unwrap();
        }
        // Whatever happens, a stream without a lifecycle keeps everything.
        assert_eq!(indexes(api, "old").await, old);
        assert_eq!(api.call("HEAD", "/plain", Value::Null).await.0, 200);
        indexes(api, "logs").await
    };

    // The clock may have been wrong, now or then.
    a.node.age_streams(now - 400 * DAY).await.unwrap();
    assert_eq!(at(&a, 9).await, logs, "an empty index is not followed by another");

    // What the stream and the cluster say at that moment counts.
    keep(&a, "logs", json!({ "data_retention": "30d" })).await;
    assert_eq!(at(&b, 11).await, logs);
    for lifecycle in [json!({}), json!({ "enabled": false, "data_retention": "1d" })] {
        keep(&a, "logs", lifecycle).await;
        assert_eq!(at(&b, 5000).await, logs);
    }
    a.ok("DELETE", "/_data_stream/logs/_lifecycle", Value::Null).await;
    let limits = |time: Value| {
        let limits = json!({ "max": time, "default": time });
        json!({ "persistent": { "data_streams.lifecycle.retention": limits } })
    };
    a.ok("PUT", "/_cluster/settings", limits("5d".into())).await;
    assert_eq!(at(&b, 5000).await, logs, "a limit is no lifecycle");
    a.ok("PUT", "/_cluster/settings", limits(Value::Null)).await;
    keep(&a, "logs", json!({ "data_retention": "10d" })).await;

    // An index can be excepted: by a policy, by a later date, by a block.
    let (first, second) = (format!("/{}/_settings", logs[0]), format!("/{}/_settings", logs[1]));
    for (setting, value) in [
        ("index.lifecycle.name", json!("mine")),
        ("index.lifecycle.origination_date", json!(now + 5 * DAY)),
        ("index.blocks.read_only", json!(true)),
        ("index.blocks.write", json!(true)),
        ("index.blocks.read_only_allow_delete", json!(true)),
    ] {
        a.ok("PUT", &first, json!({ setting: value })).await;
        let is_block = setting.contains("blocks");
        if !is_block {
            a.ok("PUT", &second, json!({ setting: value })).await;
        }
        assert_eq!(at(&b, 11).await, logs, "{setting}");
        let health = b.get("/_health_report/data_stream_lifecycle").await;
        let stuck =
            &health["indicators"]["data_stream_lifecycle"]["details"]["total_backing_indices_in_error"];
        // The second one has a policy.
        assert_eq!(*stuck, i32::from(is_block), "{health}");
        a.ok("PUT", &first, json!({ setting: if value == true { json!(false) } else { Value::Null } })).await;
    }
    // The first one has nothing against it any more.
    assert_eq!(at(&b, 11).await, logs[1..]);
    // The other one is still to be managed by its stream, but is younger.
    a.ok("PUT", &second, json!({ "index.lifecycle.prefer_ilm": false })).await;
    assert_eq!(at(&b, 14).await, logs[1..]);
    // Two nodes at once do it once. The last one stays, however old, and is
    // followed by another as soon as there is something in it.
    let both = tokio::join!(at(&a, 5000), at(&b, 5000));
    assert_eq!(both, (logs[2..].to_vec(), logs[2..].to_vec()));
    a.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": TIME })).await;
    let followed = at(&a, 2).await;
    assert_eq!((followed.len(), &followed[0]), (2, &logs[2]));
    b.node.age_streams(now + 5000 * DAY + WAITED).await.unwrap();
    for gone in &logs[..2] {
        assert_eq!(a.call("HEAD", &format!("/{gone}"), Value::Null).await.0, 404);
    }
}

/// What is to be deleted is announced one pass before. Whoever has made a
/// mistake can take it back until then, as often as it happens.
#[tokio::test(flavor = "multi_thread")]
async fn a_mistake_can_be_taken_back() {
    let api = Api::new();
    template(&api, "logs", json!({ "lifecycle": { "data_retention": "30d" } })).await;
    fill(&api, "logs").await;
    fill(&api, "logs").await;
    let all = indexes(&api, "logs").await;
    let now = api.node.storage.now().await.unwrap();
    let pass = async || {
        api.node.age_streams(now + 2 * DAY).await.unwrap();
        indexes(&api, "logs").await
    };
    let limit = |time: Value| json!({ "persistent": { "data_streams.lifecycle.retention.max": time } });
    let first = format!("/{}/_settings", all[0]);
    let since = |at: Value| json!({ "index.lifecycle.origination_date": at });
    let mistakes = [
        ("/_cluster/settings", limit("1d".into()), limit(Value::Null), &all[2..]),
        (&first, since(json!(now - 40 * DAY)), since(Value::Null), &all[1..]),
        (
            "/_data_stream/logs/_lifecycle",
            json!({ "data_retention": "1d" }),
            json!({ "data_retention": "30d" }),
            &all[2..],
        ),
    ];
    for (path, mistake, correction, _) in &mistakes {
        for _ in 0..2 {
            api.ok("PUT", path, mistake.clone()).await;
            assert_eq!(pass().await, all, "{path}");
            api.ok("PUT", path, correction.clone()).await;
            assert_eq!(pass().await, all, "{path}");
        }
    }
    // It was none.
    for (path, meant, back, left) in &mistakes[1..] {
        api.ok("PUT", path, meant.clone()).await;
        pass().await;
        assert_eq!(pass().await, *left, "{path}");
        if path.contains("_lifecycle") {
            api.ok("PUT", path, back.clone()).await;
        }
    }
}

/// Old indexes stay while somebody reads them, or has blocked them.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_in_use_stays() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (a, b) = (node_on(&bucket, |_| {}), node_on(&bucket, |_| {}));
    let streams = ["free", "read", "cloned"];
    for stream in streams {
        template(&a, stream, json!({ "lifecycle": { "data_retention": "1d" } })).await;
        fill(&a, stream).await;
    }
    let mut first = Vec::new();
    for stream in streams {
        first.push(indexes(&a, stream).await[0].clone());
    }
    let pit = a.ok("POST", "/read/_pit?keep_alive=10m", Value::Null).await["id"].clone();
    let block = |on: bool| json!({ "index.blocks.write": on });
    a.ok("PUT", &format!("/{}/_settings", first[2]), block(true)).await;
    a.ok("PUT", &format!("/{}/_clone/clone", first[2]), Value::Null).await;
    let now = a.node.storage.now().await.unwrap();
    let left = async || {
        for _ in 0..3 {
            b.node.age_streams(now + 2 * DAY).await.unwrap();
        }
        let mut left = Vec::new();
        for (stream, first) in streams.iter().zip(&first) {
            if indexes(&a, stream).await.contains(first) {
                left.push(*stream);
            }
        }
        left
    };
    assert_eq!(left().await, ["read", "cloned"]);
    a.ok("DELETE", "/_pit", json!({ "id": pit })).await;
    assert_eq!(left().await, ["cloned"]);

    // Blocked at the last moment, when its stream has given it up already.
    a.ok("PUT", &format!("/{}/_settings", first[2]), block(false)).await;
    assert_eq!(left().await, Vec::<&str>::new());
    for (on, status) in [(true, 200), (false, 404)] {
        a.ok("PUT", &format!("/{}/_settings", first[2]), block(on)).await;
        b.node.age_streams(now + 2 * DAY + WAITED).await.unwrap();
        assert_eq!(a.call("HEAD", &format!("/{}", first[2]), Value::Null).await.0, status);
        let health = b.get("/_health_report/data_stream_lifecycle").await;
        let details = &health["indicators"]["data_stream_lifecycle"]["details"];
        assert_eq!(details["total_backing_indices_in_error"], i32::from(on), "{health}");
    }
}

/// All that a scroll finds, page by page, after its first page.
async fn read_on(api: &Api, mut page: Value) -> usize {
    let mut found = 0;
    loop {
        assert_eq!(page["_shards"]["failed"], 0, "{page}");
        let hits = page["hits"]["hits"].as_array().unwrap().len();
        if hits == 0 {
            return found;
        }
        found += hits;
        let next = json!({ "scroll_id": page["_scroll_id"], "scroll": "1m" });
        page = api.ok("POST", "/_search/scroll", next).await;
    }
}

/// An index is there for a while after its stream has given it up. So nobody
/// has to leave a trace who reads old data for a short time.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_given_up_can_be_read_to_the_end() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (a, b) = (node_on(&bucket, |_| {}), node_on(&bucket, |_| {}));
    let late = |config: &mut NodeConfig| config.search.manifest_staleness = Duration::from_secs(100);
    let late = node_on(&bucket, late);
    template(&a, "logs", json!({ "lifecycle": { "data_retention": "1d" } })).await;
    for _ in 0..3 {
        fill(&a, "logs").await;
    }
    let old = indexes(&a, "logs").await;
    let now = a.node.storage.now().await.unwrap() + 2 * DAY;
    let status = async |place: usize| a.call("HEAD", &format!("/{}", old[place]), Value::Null).await.0;
    let is_held = async |place: usize| a.node.metastore.is_held(&old[place]).await.unwrap();
    assert_eq!(late.get("/logs/_count").await["count"], 3);

    let page = json!({ "size": 1, "sort": "_doc" });
    let scroll = "/logs/_search?scroll=1m";
    b.node.age_streams(now).await.unwrap();
    let read = a.ok("POST", scroll, page.clone()).await;
    let pit = a.ok("POST", "/logs/_pit?keep_alive=1m", Value::Null).await["id"].clone();
    b.node.age_streams(now).await.unwrap();
    assert_eq!(indexes(&a, "logs").await, old[3..]);
    // This node does not know it yet.
    let read_late = late.ok("POST", scroll, page.clone()).await;
    assert_eq!(read_late["hits"]["total"]["value"], 3);
    assert!(!is_held(0).await && !is_held(1).await, "that would cost something for every search");
    b.node.age_streams(now + 299_000).await.unwrap();
    assert_eq!((read_on(&a, read).await, read_on(&late, read_late).await), (3, 3));
    let at_pit = a.ok("POST", "/_search", json!({ "pit": { "id": pit } })).await;
    assert_eq!((&at_pit["hits"]["total"]["value"], &at_pit["_shards"]["failed"]), (&json!(3), &json!(0)));

    // It is an index like others until then, but takes no documents.
    let doc = json!({ "@timestamp": TIME });
    let refused = a.refused("PUT", &format!("/{}/_doc/1", old[0]), doc).await;
    assert!(refused.0 == 403 && refused.2.contains("given it up"), "{refused:?}");
    let explained = a.get(&format!("/{}/_lifecycle/explain", old[0])).await["indices"][&old[0]].clone();
    assert_eq!(explained["managed_by_lifecycle"], false);
    assert!(explained["unmanaged_reason"].as_str().unwrap().contains("about to be deleted"), "{explained}");
    let shown = a.get("/_cat/indices?expand_wildcards=all&format=json&h=index").await;
    assert_eq!(shown.as_array().unwrap().len(), old.len());
    let shown = a.get("/*/_settings").await;
    assert!(shown.as_object().unwrap().keys().eq([&old[3]]), "the others are hidden: {shown}");

    // Whoever comes now holds on to it at once.
    let own = format!("/{}/_pit?keep_alive=1m", old[0]);
    let pit = a.ok("POST", &own, Value::Null).await["id"].clone();
    assert!(is_held(0).await);
    b.node.age_streams(now + WAITED).await.unwrap();
    assert_eq!((status(0).await, status(1).await, status(2).await), (200, 404, 404));
    // Or is too late, once somebody has begun to delete it.
    let seal = |expired: &mut Expired| {
        expired.0.values_mut().for_each(|expiry| expiry.sealed = true);
        Ok(())
    };
    a.node.metastore.registry().update(seal).await.unwrap();
    assert_eq!(a.refused("POST", &own, Value::Null).await.0, 404);
    let own = format!("/{}/_search?scroll=1m", old[0]);
    assert_eq!(a.refused("POST", &own, page).await.0, 404);
    assert_eq!(a.refused("POST", "/_data_stream/_modify", add("logs", &old[0])).await.0, 400);
    b.node.age_streams(now + WAITED).await.unwrap();
    assert_eq!(status(0).await, 200);
    a.ok("DELETE", "/_pit", json!({ "id": pit })).await;
    assert!(!is_held(0).await, "nothing is left of those that came too late");
    b.node.age_streams(now + WAITED).await.unwrap();
    assert_eq!(status(0).await, 404);
    assert!(a.node.metastore.expired(Duration::ZERO).await.unwrap().0.is_empty());
}

fn add(stream: &str, index: &str) -> Value {
    json!({ "actions": [{ "add_backing_index": { "data_stream": stream, "index": index } }] })
}

/// Whoever stops in between leaves the rest to the others.
#[tokio::test(flavor = "multi_thread")]
async fn any_node_deletes_what_another_has_given_up() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    let (a, b) = (node_on(&bucket, |_| {}), node_on(&bucket, |_| {}));
    template(&a, "logs", json!({ "lifecycle": { "data_retention": "1d" } })).await;
    for _ in 0..3 {
        fill(&a, "logs").await;
    }
    let old = indexes(&a, "logs").await;
    let now = a.node.storage.now().await.unwrap() + 2 * DAY;
    for _ in 0..2 {
        b.node.age_streams(now).await.unwrap();
    }
    drop(b);
    let metastore = &a.node.metastore;
    let left =
        async || metastore.expired(Duration::ZERO).await.unwrap().0.keys().cloned().collect::<Vec<_>>();
    assert_eq!(left().await, old[..3]);
    // One was deleted, but not the note about it, and of another it is not
    // known since when it waits.
    metastore.delete_index(&old[0]).await.unwrap();
    let forget = |expired: &mut Expired| Ok(expired.0.get_mut(&old[1]).unwrap().given_up_at_ms.take());
    metastore.registry().update(forget).await.unwrap();
    a.node.age_streams(now + WAITED).await.unwrap();
    assert_eq!(left().await, old[1..2]);
    let all = a.get("/_cat/indices?expand_wildcards=all&format=json&h=index&s=index").await;
    assert_eq!(all, json!([{ "index": old[1] }, { "index": old[3] }]));
    // The stream need not be there any more.
    a.ok("DELETE", "/_data_stream/logs", Value::Null).await;
    a.node.age_streams(now + 2 * WAITED).await.unwrap();
    assert_eq!(left().await, Vec::<String>::new());
    assert_eq!(a.get("/_cat/indices?expand_wildcards=all&format=json&h=index").await, json!([]));
}

/// Until it is deleted, an index that was given up can be put into a stream
/// again. Nor is another deleted that has taken its name.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_put_back_stays() {
    let api = Api::new();
    template(&api, "logs", json!({ "lifecycle": { "data_retention": "1d" } })).await;
    template(&api, "other", json!({})).await;
    template(&api, "third", json!({})).await;
    api.ok("PUT", "/_data_stream/other", Value::Null).await;
    for _ in 0..3 {
        fill(&api, "logs").await;
    }
    let mapping = json!({ "properties": { "@timestamp": { "type": "date" } } });
    api.ok("PUT", "/mine", json!({ "mappings": mapping })).await;
    api.ok("POST", "/_data_stream/_modify", add("logs", "mine")).await;
    let old = indexes(&api, "logs").await;
    assert_eq!(old[0], "mine");
    let now = api.node.storage.now().await.unwrap() + 2 * DAY;
    // When the first of them took its last document is to be found out.
    for _ in 0..3 {
        api.node.age_streams(now).await.unwrap();
    }
    assert_eq!(indexes(&api, "logs").await, old[4..]);
    keep(&api, "logs", json!({ "enabled": false })).await;
    api.ok("POST", "/_data_stream/_modify", add("logs", &old[1])).await;
    api.ok("POST", "/_data_stream/_modify", add("other", &old[2])).await;
    api.ok("PUT", &format!("/{}/_alias/third", old[3]), Value::Null).await;
    api.ok("POST", "/_data_stream/_migrate/third", Value::Null).await;
    api.ok("DELETE", "/mine", Value::Null).await;
    assert!(api.node.metastore.expired(Duration::ZERO).await.unwrap().0.is_empty());
    api.ok("PUT", "/mine/_doc/1", json!({})).await;
    for _ in 0..3 {
        api.node.age_streams(now + 10 * DAY).await.unwrap();
    }
    for index in &old {
        assert_eq!(api.call("HEAD", &format!("/{index}"), Value::Null).await.0, 200, "{index}");
    }
    let streams = [indexes(&api, "logs").await, indexes(&api, "third").await];
    assert_eq!(streams, [vec![old[1].clone(), old[4].clone()], vec![old[3].clone()]]);
    assert_eq!(indexes(&api, "other").await[0], old[2]);
}

/// That there is no next index does not keep the old ones.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_cannot_go_on_still_gives_up_what_is_old() {
    let api = Api::new();
    let analysis = json!({ "analyzer": { "own": { "type": "custom", "tokenizer": "standard" } } });
    let lifecycle = json!({ "data_retention": "1d" });
    template(&api, "logs", json!({ "lifecycle": lifecycle, "settings": { "analysis": analysis } })).await;
    fill(&api, "logs").await;
    let field = json!({ "properties": { "text": { "type": "text", "analyzer": "own" } } });
    api.ok("PUT", "/_data_stream/logs/_mappings", field).await;
    template(&api, "logs", json!({ "lifecycle": lifecycle })).await;
    api.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": TIME })).await;
    let all = indexes(&api, "logs").await;
    let now = api.node.storage.now().await.unwrap() + 40 * DAY;
    for _ in 0..2 {
        api.node.age_streams(now).await.unwrap();
        let health = api.get("/_health_report/data_stream_lifecycle").await;
        let trouble = &health["indicators"]["data_stream_lifecycle"]["diagnosis"][0];
        assert_eq!(trouble["affected_resources"]["indices"], json!([all[1]]), "{health}");
    }
    assert_eq!(indexes(&api, "logs").await, all[1..]);
}

/// As in Elasticsearch 9.6, except for what is said about policies.
#[tokio::test(flavor = "multi_thread")]
async fn lifecycles_are_given_and_told() {
    let api = Api::new();
    let component = |lifecycle: Value| json!({ "template": { "lifecycle": lifecycle } });
    api.ok("PUT", "/_component_template/c", component(json!({ "data_retention": "10d" }))).await;
    let index = |parts: Value, content: Value| json!({ "index_patterns": ["logs*"], "data_stream": {}, "composed_of": parts, "template": content });
    for (own, merged) in [
        (json!({}), json!({ "enabled": true, "data_retention": "10d" })),
        (json!({ "enabled": false }), json!({ "enabled": false, "data_retention": "10d" })),
        (json!({ "data_retention": null }), json!({ "enabled": true })),
        (Value::Null, json!({ "enabled": true, "data_retention": "10d" })),
    ] {
        let content = if own.is_null() { json!({}) } else { json!({ "lifecycle": own }) };
        api.ok("PUT", "/_index_template/t", index(json!(["c"]), content)).await;
        let simulated = api.ok("POST", "/_index_template/_simulate/t", Value::Null).await;
        assert_eq!(simulated["template"]["lifecycle"], merged);
    }
    let rollover = |age: &str| {
        json!({ "min_docs": 1, "max_primary_shard_docs": 200_000_000, "max_primary_shard_size": "50gb",
                "max_age": format!("{age} [automatic]") })
    };
    let shown = api.get("/_component_template/c?include_defaults=true").await;
    let shown = &shown["component_templates"][0]["component_template"]["template"]["lifecycle"];
    assert_eq!(*shown, json!({ "enabled": true, "data_retention": "10d", "rollover": rollover("1d") }));

    // A stream has what the template says when it is created.
    api.ok("PUT", "/_data_stream/logs", Value::Null).await;
    api.ok("PUT", "/_index_template/t", index(json!([]), json!({}))).await;
    api.ok("PUT", "/_data_stream/logs2", Value::Null).await;
    let ten = json!({ "enabled": true, "data_retention": "10d", "effective_retention": "10d",
                      "retention_determined_by": "data_stream_configuration" });
    let all = api.get("/_data_stream/logs*/_lifecycle").await;
    let both = json!([{ "name": "logs", "lifecycle": ten }, { "name": "logs2" }]);
    assert_eq!(all, json!({ "data_streams": both, "global_retention": {} }));
    let limits = json!({ "data_streams.lifecycle.retention": { "max": "7d", "default": "5d" } });
    api.ok("PUT", "/_cluster/settings", json!({ "persistent": limits })).await;
    keep(&api, "logs2", json!({})).await;
    let all = api.get("/_data_stream/logs*/_lifecycle?include_defaults=true").await;
    let first = json!({ "enabled": true, "data_retention": "10d", "effective_retention": "7d",
                        "retention_determined_by": "max_global_retention", "rollover": rollover("1d") });
    let second = json!({ "enabled": true, "effective_retention": "5d", "rollover": rollover("1d"),
                         "retention_determined_by": "default_global_retention" });
    let both = json!([{ "name": "logs", "lifecycle": first }, { "name": "logs2", "lifecycle": second }]);
    let limits = json!({ "max_retention": "7d", "default_retention": "5d" });
    assert_eq!(all, json!({ "data_streams": both, "global_retention": limits }));

    // What it comes to for each index.
    fill(&api, "logs").await;
    let names = indexes(&api, "logs").await;
    api.ok("PUT", &format!("/{}/_settings", names[1]), json!({ "index.lifecycle.name": "mine" })).await;
    api.ok("PUT", "/plain", Value::Null).await;
    let explained = api.get("/logs,plain/_lifecycle/explain").await;
    let of = |name: &str| explained["indices"][name].clone();
    let first = of(&names[0]);
    assert_eq!((&first["managed_by_lifecycle"], &first["index"]), (&json!(true), &json!(names[0])));
    assert_eq!(first["lifecycle"]["effective_retention"], "7d");
    assert!(first["rollover_date_millis"].is_u64() && first["generation_time"].is_string(), "{first}");
    // It ages as well if it came in another way, and whatever it says itself:
    // earlier builds took any date.
    let mapping = json!({ "properties": { "@timestamp": { "type": "date" } } });
    api.ok("PUT", "/mine", json!({ "mappings": mapping })).await;
    api.ok("POST", "/_data_stream/_modify", add("logs", "mine")).await;
    let wrong = |manifest: &mut Manifest| {
        manifest.config.settings.insert("lifecycle.origination_date".into(), json!("soon"));
        Ok(())
    };
    api.node.metastore.commit("mine", wrong).await.unwrap();
    let mine = api.get("/logs/_lifecycle/explain").await["indices"]["mine"].clone();
    assert!(mine["generation_time"].is_string() && mine.get("rollover_date_millis").is_none(), "{mine}");
    for wrong in [json!("soon"), json!(-2), json!(1.5)] {
        let settings = json!({ "index.lifecycle.origination_date": wrong });
        assert_eq!(api.refused("PUT", "/mine/_settings", settings.clone()).await.0, 400, "{wrong}");
        assert_eq!(api.refused("PUT", "/yours", json!({ "settings": settings })).await.0, 400, "{wrong}");
    }
    api.ok("DELETE", "/mine", Value::Null).await;
    for (name, why) in [(&*names[1], "policy [mine]"), ("plain", "does not belong to a data stream")] {
        let reason = of(name)["unmanaged_reason"].as_str().unwrap().to_string();
        assert!(reason.contains(why) && of(name)["managed_by_lifecycle"] == false, "{reason}");
    }
    let stream = api.get("/_data_stream/logs").await["data_streams"][0].clone();
    assert_eq!(stream["next_generation_managed_by"], "Data stream lifecycle");
    let managed = |place: usize| stream["indices"][place]["managed_by"].clone();
    assert_eq!((managed(0), managed(1)), (json!("Data stream lifecycle"), json!("Unmanaged")));
    api.ok("DELETE", "/_data_stream/logs/_lifecycle", Value::Null).await;
    assert_eq!(api.get("/_data_stream/logs").await["data_streams"][0].get("lifecycle"), None);

    // What would not happen is refused, and so is what nobody can mean.
    let round = json!([{ "after": "1d", "fixed_interval": "1h" }]);
    keep(&api, "logs", json!({ "downsampling": round, "frozen_after": "1d" })).await;
    let week = json!([{ "after": "30d", "fixed_interval": "1w" }]);
    keep(&api, "logs", json!({ "downsampling": week })).await;
    let series = json!({ "settings": { "index.mode": "time_series", "index.routing_path": "k" },
        "mappings": { "properties": { "k": { "type": "keyword", "time_series_dimension": true } } } });
    template(&api, "series", series.clone()).await;
    api.ok("PUT", "/_data_stream/series", Value::Null).await;
    let thinned = json!({ "downsampling": round });
    let refused = api.refused("PUT", "/_data_stream/series/_lifecycle", thinned.clone()).await;
    assert!(refused.0 == 400 && refused.2.contains("not supported yet"), "{refused:?}");
    let mut content = series;
    content["lifecycle"] = thinned;
    let of_series = json!({ "index_patterns": ["series*"], "data_stream": {}, "template": content });
    for (path, body) in [
        ("/_index_template/series", of_series),
        ("/_index_template/none", json!({ "index_patterns": ["n*"], "template": { "lifecycle": {} } })),
        ("/_component_template/n", component(Value::Null)),
        ("/_component_template/n", component(json!({ "data_retention": "soon" }))),
        ("/_data_stream/logs/_lifecycle", json!({ "data_retention": "-1" })),
        // Not six minutes.
        ("/_data_stream/logs/_lifecycle", json!({ "data_retention": "6M" })),
        ("/_data_stream/logs/_lifecycle", Value::Null),
        ("/_data_stream/logs,none/_lifecycle", json!({})),
        ("/_cluster/settings", json!({ "persistent": { "data_streams.lifecycle.retention.max": "1s" } })),
        ("/_cluster/settings", json!({ "transient": { "data_streams.lifecycle.retention.max": "9d" } })),
    ] {
        let status = if path.contains("none/") { 404 } else { 400 };
        assert_eq!(api.refused("PUT", path, body.clone()).await.0, status, "{path} {body}");
    }
}
