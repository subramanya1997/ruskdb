//! What the cluster says about its health and about where things are.

mod common;

use common::{Api, node_on};
use serde_json::{Value, json};

/// An index that works, and one whose manifest is damaged.
async fn half_well() -> Api {
    let api = Api::new();
    api.ok("PUT", "/well", json!({ "aliases": { "w": {} } })).await;
    let manifest = "indexes/ill/manifest/00000000000000000001.json";
    api.node.storage.put(manifest, "{\"cut".into()).await.unwrap();
    api
}

#[tokio::test(flavor = "multi_thread")]
async fn health_names_what_is_damaged() {
    let api = half_well().await;
    let report = api.get("/_health_report").await;
    assert_eq!(report["status"], "red", "{report}");
    let shards = &report["indicators"]["shards_availability"];
    assert_eq!(shards["symptom"], "This cluster has 1 unavailable primary shard.");
    assert_eq!(shards["details"]["started_primaries"], 1);
    assert_eq!(shards["diagnosis"][0]["affected_resources"], json!({ "indices": ["ill"] }));
    assert_eq!(report["indicators"]["master_is_stable"]["status"], "green");

    let one = api.get("/_health_report/shards_availability?verbose=false").await;
    assert_eq!(one["indicators"].as_object().unwrap().len(), 1);
    let shards = &one["indicators"]["shards_availability"];
    assert!(shards["details"].is_null() && shards["diagnosis"].is_null() && one["status"].is_null(), "{one}");

    api.ok("DELETE", "/ill", Value::Null).await;
    assert_eq!(api.get("/_health_report/shards_availability").await["indicators"], {
        let mut well = report["indicators"].clone();
        let details = &mut well["shards_availability"]["details"];
        details["unassigned_primaries"] = 0.into();
        let symptom = "This cluster has all shards available.";
        json!({ "shards_availability": { "status": "green", "symptom": symptom, "details": details } })
    });
    for (path, status) in [("/ilm", 404), ("?size=-1", 400), ("?size=x", 400), ("?verbose=x", 400)] {
        let path = format!("/_health_report{path}");
        assert_eq!(api.refused("GET", &path, Value::Null).await.0, status, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shards_are_where_they_are() {
    let api = half_well().await;
    let explain = "/_cluster/allocation/explain";
    let asked = json!({ "index": "well", "shard": 0, "primary": true });
    let answer = api.ok("POST", &format!("{explain}?include_disk_info"), asked.clone()).await;
    assert_eq!((&answer["index"], &answer["current_state"]), (&json!("well"), &json!("started")));
    let node = answer["current_node"]["id"].as_str().unwrap();
    assert!(answer["cluster_info"]["nodes"][node]["least_available"]["free_bytes"].as_u64().unwrap() > 0);
    assert_eq!(api.get(&format!("{explain}?index=well&shard=0&primary=true")).await["index"], "well");
    // Asked about nothing in particular it tells about one that is not well.
    let lost = api.get(explain).await;
    assert_eq!((&lost["index"], &lost["current_state"]), (&json!("ill"), &json!("unassigned")));
    api.ok("DELETE", "/ill", Value::Null).await;
    assert_eq!(api.refused("GET", explain, Value::Null).await.0, 400);
    for (field, value, status) in [
        ("shard", json!(1), 404),
        ("primary", json!(false), 400),
        ("index", json!("gone"), 404),
        ("index", json!("we*"), 404),
        ("current_node", json!("other"), 400),
    ] {
        let mut asked = asked.clone();
        asked[field] = value;
        assert_eq!(api.refused("POST", explain, asked.clone()).await.0, status, "{asked}");
    }

    let table = api.get("/_cat/allocation/_master?format=json&bytes=b").await;
    let number = |name: &str| table[0][name].as_str().unwrap().parse::<u64>().unwrap();
    assert_eq!((number("shards"), number("shards.undesired")), (1, 0));
    assert_eq!(number("disk.used") + number("disk.avail"), number("disk.total"));
    assert_eq!(api.get("/_cat/allocation/other?format=json").await, json!([]));
    let nodes = api.get("/_cat/nodes?format=json&bytes=b&h=dt,dup").await;
    assert_eq!(nodes[0]["dt"], table[0]["disk.total"]);
    assert!((0.0..=100.0).contains(&nodes[0]["dup"].as_str().unwrap().parse::<f64>().unwrap()), "{nodes}");

    let cancel = json!({ "commands": [{ "cancel": { "index": "well", "shard": 0, "node": node } }] });
    assert_eq!(api.ok("POST", "/_cluster/reroute", Value::Null).await, json!({ "acknowledged": true }));
    assert_eq!(api.refused("POST", "/_cluster/reroute", cancel.clone()).await.0, 400);
    let told = api.ok("POST", "/_cluster/reroute?explain=true&dry_run=true", cancel).await;
    assert_eq!(told["explanations"][0]["command"], "cancel");
    assert_eq!(told["explanations"][0]["decisions"][0]["decision"], "NO");
    for bad in [json!({ "colour": 1 }), json!({ "commands": 1 }), json!({ "commands": [{ "drop": {} }] })] {
        assert_eq!(api.refused("POST", "/_cluster/reroute", bad.clone()).await.0, 400, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_do_not_vote_are_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().to_str().unwrap();
    let (a, b) = (node_on(bucket, |_| {}), node_on(bucket, |_| {}));
    let path = "/_cluster/voting_config_exclusions";
    let known = async |api: &Api| {
        let state = api.get("/_cluster/state/metadata").await;
        state["metadata"]["cluster_coordination"]["voting_config_exclusions"].clone()
    };
    assert_eq!(known(&a).await, json!([]));
    assert_eq!(a.text("POST", &format!("{path}?node_names=x,x"), "").await, (200, String::new()));
    a.text("POST", &format!("{path}?node_ids=y"), "").await;
    let expected =
        json!([{ "node_id": "_absent_", "node_name": "x" }, { "node_id": "y", "node_name": "_absent_" }]);
    assert_eq!(known(&b).await, expected);
    let many = (0..9).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    for bad in ["", "?node_names=a&node_ids=b", "?node_names=a,,b", &format!("?node_names={many}")] {
        assert_eq!(b.refused("POST", &format!("{path}{bad}"), Value::Null).await.0, 400, "{bad}");
    }
    assert_eq!(b.text("DELETE", &format!("{path}?wait_for_removal=false"), "").await.0, 200);
    assert_eq!(known(&a).await, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn there_are_no_other_clusters() {
    let api = half_well().await;
    api.ok("PUT", "/shut", Value::Null).await;
    api.ok("POST", "/shut/_close", Value::Null).await;
    assert_eq!(api.get("/_remote/info").await, json!({}));
    assert_eq!(api.get("/_resolve/cluster").await, json!({}));
    assert_eq!(api.get("/_resolve/cluster/*:well").await, json!({}));
    for (names, matching) in [
        ("well", true),
        ("w", true),
        ("w*,*:x", true),
        ("shut", false),
        ("x*", false),
        ("%3Cx-%7Bnow%2Fd%7Byyyy%7C%2B12:00%7D%7D%3E*", false),
    ] {
        let answer = &api.get(&format!("/_resolve/cluster/{names}")).await["(local)"];
        assert_eq!(answer["matching_indices"], matching, "{names}: {answer}");
        assert!(answer["version"]["number"].is_string() && answer["error"].is_null(), "{names}: {answer}");
    }
    let missing = &api.get("/_resolve/cluster/well,gone").await["(local)"];
    assert_eq!(missing["error"], "no such index [gone]");
    let (status, kind, _) = api.refused("GET", "/_resolve/cluster/other:well", Value::Null).await;
    assert_eq!((status, kind.as_str()), (404, "no_such_remote_cluster_exception"));
    assert_eq!(api.refused("GET", "/_resolve/cluster?ignore_unavailable=true", Value::Null).await.0, 400);
    let told = api.warnings("GET", "/_resolve/cluster/well?ignore_throttled=true", Value::Null, &[]).await;
    assert!(told[0].starts_with("[ignore_throttled] parameter is deprecated"), "{told:?}");
}
