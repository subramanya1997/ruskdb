//! Lifecycles of data streams through the REST API.

mod common;

use std::time::Duration;

use common::{Api, node_on};
use ruskdb_metastore::{Expired, Expiry, Row, Streams};
use ruskdb_server::NodeConfig;
use serde_json::{Value, json};

const TIME: &str = "2020-12-12T00:00:00Z";
const DAY: u64 = 86_400_000;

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

/// Old indexes stay while somebody copies or reads them, or has blocked them.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_in_use_stays() {
    let bucket = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", bucket.path().display());
    // With this one, what is read for a short time only is not held.
    let long = |config: &mut NodeConfig| config.ingest.retired_grace = Duration::from_secs(300);
    let (a, b) = (node_on(&bucket, long), node_on(&bucket, long));
    let streams = ["free", "read", "copied", "cloned"];
    for stream in streams {
        template(&a, stream, json!({ "lifecycle": { "data_retention": "1d" } })).await;
        fill(&a, stream).await;
    }
    let mut first = Vec::new();
    for stream in streams {
        first.push(indexes(&a, stream).await[0].clone());
    }
    let pit = a.ok("POST", "/read/_pit?keep_alive=10m", Value::Null).await["id"].clone();
    let copy = json!({ "source": { "index": "copied" }, "dest": { "index": "copy" } });
    a.ok("POST", "/_reindex", copy).await;
    let block = |on: bool| json!({ "index.blocks.write": on });
    a.ok("PUT", &format!("/{}/_settings", first[3]), block(true)).await;
    a.ok("PUT", &format!("/{}/_clone/clone", first[3]), Value::Null).await;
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
    assert_eq!(left().await, ["read", "copied", "cloned"]);
    a.ok("DELETE", "/_pit", json!({ "id": pit })).await;
    assert_eq!(left().await, ["copied", "cloned"]);

    // Blocked at the last moment, when its stream has given it up already.
    let uuid = b.node.metastore.refresh(&first[3]).await.unwrap().uuid.clone();
    let expiry = Expiry { uuid, stream: "cloned".into(), ended_at_ms: 1, retention: "1d".into() };
    let give_up = |streams: &mut Streams, expired: &mut Expired| {
        expired.0.insert(first[3].clone(), expiry.clone());
        streams.remove_index("cloned", Row::Data, &first[3])
    };
    a.node.metastore.registry().update_both(give_up).await.unwrap();
    for (on, status) in [(true, 200), (false, 404)] {
        a.ok("PUT", &format!("/{}/_settings", first[3]), block(on)).await;
        b.node.age_streams(now).await.unwrap();
        assert_eq!(a.call("HEAD", &format!("/{}", first[3]), Value::Null).await.0, status);
    }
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
        ("/_data_stream/logs/_lifecycle", Value::Null),
        ("/_data_stream/logs,none/_lifecycle", json!({})),
        ("/_cluster/settings", json!({ "persistent": { "data_streams.lifecycle.retention.max": "1s" } })),
        ("/_cluster/settings", json!({ "transient": { "data_streams.lifecycle.retention.max": "9d" } })),
    ] {
        let status = if path.contains("none/") { 404 } else { 400 };
        assert_eq!(api.refused("PUT", path, body.clone()).await.0, status, "{path} {body}");
    }
}
