//! Repositories and snapshots through the REST API. What happens when
//! something goes wrong in the middle is tested in `ruskdb-snapshots`.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use common::{Api, node_on};
use ruskdb_metastore::Expired;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Two nodes on one bucket, and a folder that they may write snapshots to.
struct Setup {
    a: Api,
    b: Api,
    bucket: tempfile::TempDir,
    folder: tempfile::TempDir,
}

fn setup() -> Setup {
    let (bucket, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let uri = format!("file://{}", bucket.path().display());
    let open = || {
        node_on(&uri, |config| {
            config.snapshot_folders = vec![folder.path().into()];
            config.snapshot_buckets = vec!["backups/ours".into()];
        })
    };
    let (a, b) = (open(), open());
    Setup { a, b, bucket, folder }
}

/// All files below a folder, but for those that every repository has.
fn files(folder: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut open = vec![folder.to_path_buf()];
    while let Some(at) = open.pop() {
        for entry in std::fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                open.push(entry.path());
            } else {
                found.insert(entry.path().strip_prefix(folder).unwrap().to_path_buf());
            }
        }
    }
    found.retain(|path| !path.starts_with("system") && path != Path::new("clock"));
    found
}

async fn put_repository(api: &Api, name: &str, location: &str) {
    let body = json!({ "type": "fs", "settings": { "location": location } });
    assert_eq!(api.ok("PUT", &format!("/_snapshot/{name}"), body).await, json!({ "acknowledged": true }));
}

async fn names(api: &Api, path: &str) -> Vec<String> {
    let answer = api.get(path).await;
    let snapshots = answer["snapshots"].as_array().unwrap();
    snapshots.iter().map(|snapshot| snapshot["snapshot"].as_str().unwrap().to_string()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshots_from_beginning_to_end() {
    let Setup { a, b, folder, bucket: _bucket } = setup();
    assert_eq!(a.get("/_snapshot").await, json!({}));
    assert_eq!(a.get("/_snapshot/_status").await, json!({ "snapshots": [] }));
    put_repository(&a, "daily", "daily").await;
    let known = b.get("/_snapshot/daily").await;
    assert_eq!(known, json!({ "daily": { "type": "fs", "settings": { "location": "daily" } } }));
    let verified = b.ok("POST", "/_snapshot/daily/_verify", Value::Null).await;
    assert_eq!(verified["nodes"].as_object().unwrap().len(), 1);

    let template = json!({ "index_patterns": ["logs*"], "data_stream": {}, "template": {} });
    a.ok("PUT", "/_index_template/logs", template).await;
    a.ok("POST", "/logs/_doc", json!({ "@timestamp": "2024-01-01T00:00:00Z" })).await;
    a.ok("PUT", "/shop", json!({ "aliases": { "sale": {} } })).await;
    for id in 0..3 {
        a.ok("PUT", &format!("/shop/_doc/{id}?refresh=true"), json!({ "n": id })).await;
    }
    a.ok("PUT", "/empty", Value::Null).await;

    let made = a
        .ok(
            "PUT",
            "/_snapshot/daily/first?wait_for_completion=true",
            json!({ "indices": "shop,logs,em*", "metadata": { "by": "hand" }, "include_global_state": false }),
        )
        .await;
    let first = &made["snapshot"];
    assert_eq!((&first["snapshot"], &first["state"]), (&json!("first"), &json!("SUCCESS")), "{made}");
    assert_eq!(first["data_streams"], json!(["logs"]));
    assert_eq!(first["indices"].as_array().unwrap().len(), 3);
    assert_eq!(first["shards"], json!({ "total": 3, "failed": 0, "successful": 3 }));
    assert_eq!(
        (&first["metadata"], &first["include_global_state"]),
        (&json!({ "by": "hand" }), &json!(false))
    );
    // Any node can tell, in the same words.
    let mut found = b.get("/_snapshot/daily/first").await;
    assert_eq!(found["snapshots"][0], *first);
    assert_eq!((found["total"].take(), found["remaining"].take()), (json!(1), json!(0)));
    let known = b.get("/_snapshot/daily").await;
    assert!(known["daily"]["uuid"].is_string(), "{known}");

    assert_eq!(first["feature_states"], json!([]));

    // Nothing has changed, so there is nothing to copy but the list of it.
    let before = files(&folder.path().join("daily"));
    b.ok("PUT", "/_snapshot/daily/second?wait_for_completion=true", json!({ "indices": "shop" })).await;
    let status = a.get("/_snapshot/daily/second/_status").await;
    let stats = &status["snapshots"][0]["indices"]["shop"]["stats"];
    assert_eq!(stats["incremental"]["file_count"], 1, "{status}");
    assert!(stats["total"]["file_count"].as_u64() > Some(1), "{status}");
    assert_eq!(status["snapshots"][0]["shards_stats"]["done"], 1);
    assert_eq!(files(&folder.path().join("daily")).len(), before.len() + 2);

    // Later ones do not know what has changed since, nor do they need it.
    a.ok("DELETE", "/shop", Value::Null).await;
    assert_eq!(names(&a, "/_snapshot/daily/_all").await, ["first", "second"]);
    assert_eq!(names(&a, "/_snapshot/*/*,-first").await, ["second"]);
    assert_eq!(names(&a, "/_snapshot/daily/_all?sort=name&order=desc&size=1").await, ["second"]);
    let page = a.get("/_snapshot/daily/_all?sort=name&size=1").await;
    let next = page["next"].as_str().unwrap();
    assert_eq!(names(&a, &format!("/_snapshot/daily/_all?sort=name&after={next}")).await, ["second"]);
    let table =
        a.text("GET", "/_cat/snapshots/daily?h=id,repository,status,indices,failed_shards", "").await.1;
    let rows: Vec<Vec<&str>> = table.lines().map(|line| line.split_whitespace().collect()).collect();
    assert_eq!(rows, [["first", "daily", "SUCCESS", "3", "0"], ["second", "daily", "SUCCESS", "1", "0"]]);
    assert_eq!(
        a.text("GET", "/_cat/repositories?h=id,type", "").await.1.split_whitespace().collect::<Vec<_>>(),
        ["daily", "fs"]
    );

    let (status, kind, _) = b.refused("PUT", "/_snapshot/daily/second", Value::Null).await;
    assert_eq!((status, &*kind), (400, "invalid_snapshot_name_exception"));
    b.ok("DELETE", "/_snapshot/daily/first", Value::Null).await;
    let (status, kind, reason) = a.refused("GET", "/_snapshot/daily/first", Value::Null).await;
    assert_eq!((status, &*kind, &*reason), (404, "snapshot_missing_exception", "[daily:first] is missing"));
    let ignored = a.get("/_snapshot/daily/first,second?ignore_unavailable=true").await;
    assert_eq!(ignored["snapshots"].as_array().unwrap().len(), 1);

    // A repository that is forgotten keeps what it has.
    a.ok("DELETE", "/_snapshot/daily", Value::Null).await;
    assert_eq!(b.refused("GET", "/_snapshot/daily", Value::Null).await.0, 404);
    put_repository(&b, "again", folder.path().join("daily").to_str().unwrap()).await;
    assert_eq!(names(&a, "/_snapshot/again/_all").await, ["second"]);
    a.ok("DELETE", "/_snapshot/again/*", Value::Null).await;
    assert!(files(&folder.path().join("daily")).is_empty(), "{:?}", files(&folder.path().join("daily")));
}

/// Snapshots are begun and ended, whoever still listens.
#[tokio::test(flavor = "multi_thread")]
async fn one_that_nobody_waits_for() {
    let setup = setup();
    let Setup { a, b, .. } = &setup;
    put_repository(a, "r", "r").await;
    a.ok("PUT", "/shop/_doc/1?refresh=true", json!({ "n": 1 })).await;
    let accepted = a.ok("PUT", "/_snapshot/r/later", json!({ "partial": true })).await;
    assert_eq!(accepted, json!({ "accepted": true }));
    let mut found = Value::Null;
    for _ in 0..500 {
        found = b.get("/_snapshot/r/later").await;
        match found["snapshots"][0]["state"].as_str().unwrap() {
            "SUCCESS" => break,
            state => assert_eq!(state, "IN_PROGRESS", "{found}"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(found["snapshots"][0]["indices"], json!(["shop"]));
    // One that cannot be made says why, and leaves no name behind.
    let (status, _, _) =
        a.refused("PUT", "/_snapshot/r/none?wait_for_completion=true", json!({ "indices": "nope" })).await;
    assert_eq!(status, 404);
    assert_eq!(names(b, "/_snapshot/r/_all").await, ["later"]);
}

/// Once it is restored, nothing would delete it any more.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_stream_has_given_up_is_left_out() {
    let setup = setup();
    let Setup { a, b, .. } = &setup;
    put_repository(a, "r", "r").await;
    let lifecycle = json!({ "data_retention": "1d" });
    let template =
        json!({ "index_patterns": ["logs*"], "data_stream": {}, "template": { "lifecycle": lifecycle } });
    a.ok("PUT", "/_index_template/logs", template).await;
    a.ok("POST", "/logs/_doc?refresh=true", json!({ "@timestamp": "2024-01-01T00:00:00Z" })).await;
    let old = a.ok("POST", "/logs/_rollover", Value::Null).await["old_index"].clone();
    let old = old.as_str().unwrap();
    let now = a.node.storage.now().await.unwrap() + 2 * 86_400_000;
    for _ in 0..2 {
        b.node.age_streams(now).await.unwrap();
    }
    let indexes = async |name: &str, wanted: &str| {
        let path = format!("/_snapshot/r/{name}?wait_for_completion=true");
        a.ok("PUT", &path, json!({ "indices": wanted })).await["snapshot"]["indices"].clone()
    };
    for (name, wanted) in [("all", "*"), ("stream", "logs"), ("hidden", ".ds-*")] {
        let found = indexes(name, wanted).await;
        assert!(found.as_array().unwrap().len() == 1 && found[0] != old, "{wanted}: {found}");
    }
    assert_eq!(indexes("one", old).await, json!([old]));
    let seal = |expired: &mut Expired| {
        expired.0.values_mut().for_each(|expiry| expiry.sealed = true);
        Ok(())
    };
    a.node.metastore.registry().update(seal).await.unwrap();
    assert_eq!(indexes("late", old).await, json!([]));
    assert!(!a.node.metastore.is_held(old).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn repositories_are_only_where_the_operator_says() {
    let setup = setup();
    let Setup { a, bucket, folder, .. } = &setup;
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), folder.path().join("link")).unwrap();
    std::fs::write(folder.path().join("file"), "x").unwrap();
    let refused = async |kind: &str, settings: Value| {
        let body = json!({ "type": kind, "settings": settings });
        let (status, answer) = a.call("PUT", "/_snapshot/r", body).await;
        assert!(status >= 400, "{answer}");
        assert_eq!(a.get("/_snapshot").await, json!({}));
        answer.to_string()
    };
    for location in [
        elsewhere.path().to_str().unwrap(),
        "../x",
        "a/../../x",
        "link",
        "link/x",
        "file",
        "",
        "/",
        folder.path().join("../x").to_str().unwrap(),
        bucket.path().to_str().unwrap(),
    ] {
        let why = refused("fs", json!({ "location": location })).await;
        assert!(why.contains("location"), "{location}: {why}");
    }
    assert!(std::fs::read_dir(elsewhere.path()).unwrap().next().is_none());
    assert!(!folder.path().join("x").exists());
    // No request goes out for these.
    for settings in [
        json!({ "bucket": "others" }),
        json!({ "bucket": "backups" }),
        json!({ "bucket": "backups", "base_path": "oursandmore" }),
        json!({ "bucket": "backups", "base_path": "ours/../theirs" }),
    ] {
        let why = refused("s3", settings).await;
        assert!(why.contains("base_path") && !why.contains("panic"), "{why}");
    }
    for name in ["access_key", "secret_key", "client.default.secret_key", "endpoint"] {
        let settings = json!({ "bucket": "backups", "base_path": "ours", name: "hush-hush" });
        let why = refused("s3", settings).await;
        assert!(why.contains(name) && !why.contains("hush"), "{why}");
    }
    for kind in ["url", "gcs", "azure"] {
        let why = refused(kind, json!({ "url": "http://127.0.0.1:1/" })).await;
        assert!(why.contains("not supported"), "{why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_readonly_repository_shows_what_others_write() {
    let setup = setup();
    let Setup { a, b, folder, .. } = &setup;
    put_repository(a, "r", "r").await;
    let body = json!({ "type": "fs", "settings": { "location": "r", "readonly": true } });
    a.ok("PUT", "/_snapshot/view", body).await;
    a.ok("PUT", "/shop/_doc/1?refresh=true", json!({ "n": 1 })).await;
    a.ok("PUT", "/_snapshot/r/one?wait_for_completion=true", Value::Null).await;
    assert_eq!(names(b, "/_snapshot/view/_all").await, ["one"]);
    let before = files(folder.path());
    for (method, path) in [
        ("PUT", "/_snapshot/view/two"),
        ("DELETE", "/_snapshot/view/one"),
        ("POST", "/_snapshot/view/_cleanup"),
    ] {
        let (_, kind, reason) = b.refused(method, path, Value::Null).await;
        assert_eq!(kind, "repository_exception");
        assert!(reason.contains("readonly"), "{reason}");
    }
    assert_eq!(files(folder.path()), before);
    // What is left of an attempt that nobody ended is removed when asked to.
    let stray = folder.path().join("r/files/01abc");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("01def"), "12345").unwrap();
    let cleaned = a.ok("POST", "/_snapshot/r/_cleanup", Value::Null).await;
    assert_eq!(cleaned["results"], json!({ "deleted_bytes": 5, "deleted_blobs": 1 }));
    assert_eq!(files(folder.path()), before);
}

/// They are not in an index, and those of Elasticsearch are only there as the
/// state of a feature.
#[tokio::test(flavor = "multi_thread")]
async fn sets_of_synonyms_go_with_the_state_of_the_cluster() {
    let setup = setup();
    let Setup { a, b, folder, .. } = &setup;
    put_repository(a, "r", "r").await;
    let rules = json!({ "synonyms_set": [{ "id": "1", "synonyms": "tv, telly" }] });
    a.ok("PUT", "/_synonyms/screens", rules).await;
    let features = async |name: &str, body: Value| {
        let path = format!("/_snapshot/r/{name}?wait_for_completion=true");
        let made = b.ok("PUT", &path, body).await;
        made["snapshot"]["feature_states"].clone()
    };
    let has_them = json!([{ "feature_name": "synonyms", "indices": [] }]);
    assert_eq!(features("all", Value::Null).await, has_them);
    assert_eq!(features("none", json!({ "include_global_state": false })).await, json!([]));
    let only = json!({ "include_global_state": false, "feature_states": ["synonyms"], "indices": "-*" });
    assert_eq!(features("only", only).await, has_them);
    let rules = |path: &PathBuf| {
        std::fs::read_to_string(folder.path().join("r").join(path)).unwrap().contains("telly")
    };
    let copies = files(&folder.path().join("r"));
    assert_eq!(copies.iter().filter(|path| rules(path)).count(), 1, "{copies:?}");
}

/// A key for reading goes into shops and apps. Names of repositories are not
/// for them, wherever they turn up.
#[tokio::test(flavor = "multi_thread")]
async fn readers_are_told_nothing_about_repositories() {
    let (bucket, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let admin = "a-key-for-the-admin";
    let open = |folders: Vec<PathBuf>| {
        node_on(&format!("file://{}", bucket.path().display()), |config| {
            config.admin_key = Some(admin.into());
            config.snapshot_folders = folders;
        })
    };
    // One of them may not go to the repository, which it reports.
    let (maker, other) = (open(vec![folder.path().into()]), open(Vec::new()));
    let ask_of = async |api: &Api, key: &str, method: &str, path: &str, body: Value| {
        let request =
            Request::builder().method(method).uri(path).header("authorization", format!("Bearer {key}"));
        let request = request.body(Body::from(if body.is_null() { String::new() } else { body.to_string() }));
        let response = api.router.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    };
    let ask = async |key: &str, method: &str, path: &str, body: Value| {
        ask_of(&other, key, method, path, body).await
    };
    let made = ask(admin, "POST", "/_ruskdb/keys", json!({ "name": "shop", "role": "read" })).await.1;
    let made: Value = serde_json::from_str(&made).unwrap();
    let reader = made["key"].as_str().unwrap();
    let body = json!({ "type": "fs", "settings": { "location": "hidden" } });
    assert_eq!(ask_of(&maker, admin, "PUT", "/_snapshot/hidden", body).await.0, 200);

    for path in
        ["/_nodes/stats", "/_nodes/_all/stats", "/_health_report", "/_health_report/repository_integrity"]
    {
        let (status, told) = ask(admin, "GET", path, Value::Null).await;
        assert!(status == 200 && told.contains("hidden"), "{path}: {status} {told}");
        let (status, told) = ask(reader, "GET", path, Value::Null).await;
        assert!(status == 200 && !told.contains("hidden"), "{path}: {status} {told}");
    }
    for path in [
        "/_nodes/stats/repositories",
        "/_nodes/_all/stats/os,repositories",
        "/_snapshot",
        "/_snapshot/hidden/_all",
        "/_cat/repositories",
        "/_cat/snapshots/hidden",
    ] {
        let (status, told) = ask(reader, "GET", path, Value::Null).await;
        assert_eq!(status, 403, "{path}: {told}");
        assert!(path.contains("hidden") || !told.contains("hidden"), "{path}: {told}");
    }
}
