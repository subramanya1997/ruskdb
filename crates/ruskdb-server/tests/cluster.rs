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

const DESIRED: &str = "/_internal/desired_nodes";

fn wanted(names: &[&str]) -> Value {
    let node = |name: &&str| {
        let processors = json!({ "min": 1, "max": 2.5 });
        let settings = json!({ "node.name": name });
        json!({ "settings": settings, "processors_range": processors, "memory": "64gb", "storage": "1024gb" })
    };
    json!({ "nodes": names.iter().map(node).collect::<Vec<_>>() })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orchestrator_keeps_its_plan() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().to_str().unwrap();
    let named = |name: &'static str| node_on(bucket, |config| config.name = name.into());
    let (a, b) = (named("a"), named("b"));
    let latest = format!("{DESIRED}/_latest");
    let missing = (404, "resource_not_found_exception".into(), "Desired nodes not found".into());
    assert_eq!(a.refused("GET", &latest, Value::Null).await, missing);

    let path = |history: &str, version: i64| format!("{DESIRED}/{history}/{version}");
    let answer = |replaced: bool, dry_run: bool| json!({ "replaced_existing_history_id": replaced, "dry_run": dry_run });
    let trial = format!("{}?dry_run", path("h", 2));
    assert_eq!(a.ok("PUT", &trial, wanted(&["b"])).await, answer(false, true));
    assert_eq!(a.refused("GET", &latest, Value::Null).await, missing, "a trial leaves nothing behind");
    // Whatever the order, it is the same.
    assert_eq!(a.ok("PUT", &path("h", 2), wanted(&["c", "a"])).await, answer(false, false));
    assert_eq!(b.ok("PUT", &path("h", 2), wanted(&["a", "c"])).await, answer(false, false));
    let node = |name: &str| {
        let processors = json!({ "min": 1.0, "max": 2.5 });
        let settings = json!({ "node": { "name": name } });
        json!({ "settings": settings, "processors_range": processors, "memory": "64gb", "storage": "1tb" })
    };
    let expected = json!({ "history_id": "h", "version": 2, "nodes": [node("a"), node("c")] });
    assert_eq!(b.get(&latest).await, expected);
    assert_eq!(named("d").get(&latest).await, expected, "also after a restart");

    for (history, version, names, status, why) in [
        ("h", 1, &["a", "c"][..], 409, "version [1] has been superseded by version [2] for history [h]"),
        ("h", 2, &["a"][..], 400, "history [h] and version [2] already exists with a different definition"),
        (
            "%20",
            -1,
            &[][..],
            400,
            "1: historyID should not be empty;2: version must be positive;3: nodes must",
        ),
    ] {
        for query in ["", "?dry_run=true"] {
            let path = path(history, version) + query;
            let (refused, _, reason) = b.refused("PUT", &path, wanted(names)).await;
            assert!(refused == status && reason.contains(why), "{path}: {refused} {reason}");
        }
    }
    for (method, path, body) in [
        ("PUT", format!("{DESIRED}/h/x"), wanted(&["a"])),
        ("PUT", format!("{DESIRED}/h/3?diy_run=true"), wanted(&["a"])),
        ("PUT", format!("{DESIRED}/h/3?dry_run=maybe"), wanted(&["a"])),
        ("PUT", format!("{DESIRED}/h/3?timeout=1x"), wanted(&["a"])),
        ("PUT", format!("{DESIRED}/h/3"), Value::Null),
        ("GET", format!("{latest}?x"), Value::Null),
        ("DELETE", format!("{DESIRED}?x"), Value::Null),
    ] {
        assert_eq!(b.refused(method, &path, body).await.0, 400, "{method} {path}");
    }
    let large = json!({ "nodes": [], "x": "x".repeat(1 << 20) });
    assert_eq!(b.refused("PUT", &path("h", 3), large).await.0, 413);
    assert_eq!(b.get(&latest).await, expected);

    // The state tells which of them have been seen, whoever is asked.
    let status = async |api: &Api| {
        let state = api.get("/_cluster/state/metadata").await;
        let nodes = &state["metadata"]["desired_nodes"]["latest"]["nodes"];
        nodes.as_array().unwrap().iter().map(|node| node["status"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(status(&b).await, [1, 0]);
    assert_eq!(b.ok("PUT", &path("i", 1), wanted(&["a", "b"])).await, answer(true, false));
    let every = std::time::Duration::from_millis(5);
    let telling = tokio::spawn(ruskdb_server::tell_when_wanted(a.node.clone(), every));
    for _ in 0..1000 {
        a.node.metastore.registry().refresh().await.unwrap();
        if status(&b).await == [1, 1] {
            break;
        }
        tokio::time::sleep(every).await;
    }
    assert_eq!(status(&b).await, [1, 1]);
    telling.abort();

    assert_eq!(b.text("DELETE", DESIRED, "").await, (200, String::new()));
    assert_eq!(a.refused("GET", &latest, Value::Null).await, missing);
    assert!(a.get("/_cluster/state/metadata").await["metadata"]["desired_nodes"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn any_node_can_be_taken_away() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().to_str().unwrap();
    let named = |name: &'static str| node_on(bucket, |config| config.name = name.into());
    let (a, b) = (named("a"), named("b"));
    let path = "/_internal/prevalidate_node_removal";
    let id = |api: &Api| api.node.identity.id.clone();
    let found = async |query: String| {
        let answer = a.ok("POST", &format!("{path}?{query}"), Value::Null).await;
        assert_eq!(answer["is_safe"], true, "{answer}");
        let nodes = answer["nodes"].as_array().unwrap().clone();
        for node in &nodes {
            assert_eq!(node["result"], json!({ "is_safe": true, "reason": "no_problems", "message": "" }));
            assert_eq!(node["external_id"], node["name"]);
        }
        nodes.iter().map(|node| node["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    for query in ["names=a".into(), "external_ids=a,a&ids=".into(), format!("ids={}", id(&a))] {
        assert_eq!(found(query).await, [id(&a)]);
    }
    let (status, _, reason) = a.refused("POST", &format!("{path}?names=z,a,b"), Value::Null).await;
    assert_eq!((status, reason.as_str()), (404, "could not resolve node names [b, z]"));
    // Others are known once they have said that they are there.
    b.ok("PUT", &format!("{DESIRED}/h/1"), wanted(&["a", "b", "z"])).await;
    assert_eq!(found("names=b,a".into()).await, [id(&a), id(&b)]);
    assert_eq!(found(format!("ids={}", id(&b))).await, [id(&b)]);
    for (query, status) in [
        ("", 400),
        ("?names=", 400),
        ("?names=a&ids=x", 400),
        ("?names=a&x=1", 400),
        ("?names=a&timeout=x", 400),
        ("?names=z", 404),
        ("?names=*", 404),
        ("?ids=a", 404),
        ("?external_ids=x", 404),
    ] {
        assert_eq!(a.refused("POST", &format!("{path}{query}"), Value::Null).await.0, status, "{query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shards_are_where_they_should_be() {
    let api = Api::new();
    let path = "/_internal/desired_balance";
    assert_eq!(api.get(path).await["routing_table"], json!({}));
    let api = half_well().await;
    api.ok("PUT", "/well/_doc/1?refresh=true", json!({ "a": 1 })).await;
    let balance = api.get(path).await;
    let shard = |name: &str| &balance["routing_table"][name]["0"];
    let state = &api.get("/_cluster/state/routing_table").await["routing_table"]["indices"]["well"];
    let (well, ill) = (&shard("well")["current"][0], &shard("ill")["current"][0]);
    for name in ["state", "node", "primary", "index", "relocating_node"] {
        assert_eq!(well[name], state["shards"]["0"][0][name], "{name}");
    }
    let desired = json!({ "node_ids": [well["node"]], "total": 1, "unassigned": 0, "ignored": 0 });
    assert_eq!((&well["node_is_desired"], &shard("well")["desired"]), (&json!(true), &desired));
    assert_eq!((&ill["state"], &ill["node"]), (&json!("UNASSIGNED"), &Value::Null));
    assert_eq!(shard("ill")["desired"]["unassigned"], 1);
    let stats = &balance["stats"];
    assert_eq!((&stats["unassigned_shards"], &stats["total_allocations"]), (&json!(1), &json!(1)));

    let table = &api.get("/_cat/allocation?format=json&bytes=b").await[0];
    let all = &balance["cluster_balance_stats"];
    let node = &all["nodes"][table["node"].as_str().unwrap()];
    let bytes = node["actual_disk_usage_bytes"].as_u64().unwrap();
    assert!(bytes > 0 && all["tiers"]["data_content"]["actual_disk_usage"]["max"] == bytes as f64, "{all}");
    assert_eq!(table["disk.indices"], bytes.to_string());
    assert_eq!(table["shards"], node["shard_count"].to_string());

    assert_eq!(api.text("DELETE", path, "").await, (200, String::new()));
    for (method, query) in [("GET", "?x"), ("DELETE", "?x"), ("GET", "?master_timeout=x")] {
        assert_eq!(api.refused(method, &format!("{path}{query}"), Value::Null).await.0, 400, "{method}");
    }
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
