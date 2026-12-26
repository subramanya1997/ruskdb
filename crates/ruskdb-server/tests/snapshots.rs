//! Repositories and snapshots through the REST API. What happens when
//! something goes wrong in the middle is tested in `ruskdb-snapshots`.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use common::{Api, node_on};
use ruskdb_common::index_folder;
use ruskdb_metastore::{Expired, Pin, holder_for_snapshot};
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
    slow_setup(Duration::ZERO)
}

/// Every request to the bucket takes that long.
fn slow_setup(latency: Duration) -> Setup {
    let (bucket, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let uri = format!("file://{}", bucket.path().display());
    let open = || {
        node_on(&uri, |config| {
            config.storage.simulated_latency = latency;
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
    // What is left of an attempt that nobody ended is removed when asked to,
    // once nobody can still be at it.
    let id = "01kd8f7m2q9c4v6x8z0a1b3c5d";
    let stray = folder.path().join("r/files").join(id);
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join(id), "12345").unwrap();
    let cleaned = a.ok("POST", "/_snapshot/r/_cleanup", Value::Null).await;
    assert_eq!(cleaned["results"], json!({ "deleted_bytes": 0, "deleted_blobs": 0 }));
    let file = std::fs::File::options().write(true).open(stray.join(id)).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
    let cleaned = a.ok("POST", "/_snapshot/r/_cleanup", Value::Null).await;
    assert_eq!(cleaned["results"], json!({ "deleted_bytes": 5, "deleted_blobs": 1 }));
    assert_eq!(files(folder.path()), before);
}

/// Neither within each other nor among what a cluster keeps, or one would
/// take what the other has for its own.
#[tokio::test(flavor = "multi_thread")]
async fn each_repository_has_a_place_of_its_own() {
    let setup = setup();
    let Setup { a, b, folder, .. } = &setup;
    put_repository(a, "r", "x/r").await;
    a.ok("PUT", "/shop/_doc/1?refresh=true", json!({ "n": 1 })).await;
    a.ok("PUT", "/_snapshot/r/one?wait_for_completion=true", Value::Null).await;
    let their_place = folder.path().join("theirs");
    let theirs = node_on(&format!("file://{}", their_place.display()), |_| ());
    theirs.ok("PUT", "/prod/_doc/1?refresh=true", json!({ "n": 1 })).await;
    let before = files(folder.path());
    for (location, why) in [
        ("", "location"),
        (".", "[r]"),
        ("x", "[r]"),
        ("x/r/snapshots", "[r]"),
        ("x/r/indexes/y", "[r]"),
        ("theirs", "a cluster"),
        ("theirs/indexes", "a cluster"),
    ] {
        let body = json!({ "type": "fs", "settings": { "location": location } });
        let (status, told) = b.call("PUT", "/_snapshot/other", body).await;
        assert!(status >= 400 && told.to_string().contains(why), "{location}: {told}");
    }
    assert_eq!(a.get("/_snapshot").await.as_object().unwrap().len(), 1);
    assert_eq!(files(folder.path()), before);
    // Two names for one place are fine, and so is a place beside it.
    put_repository(b, "same", "x/r").await;
    put_repository(b, "beside", "x/r2").await;
    // Nor does it help to register it unseen.
    let body = json!({ "type": "fs", "settings": { "location": "theirs" } });
    a.ok("PUT", "/_snapshot/unseen?verify=false", body).await;
    let refused = a.refused("POST", "/_snapshot/unseen/_cleanup", Value::Null).await;
    assert!(refused.2.contains("unseen"), "{refused:?}");
    let (status, _) =
        a.call("PUT", "/_snapshot/unseen/one?wait_for_completion=true", json!({ "indices": "shop" })).await;
    assert!(status >= 400);
    assert_eq!(files(folder.path()), before);
    theirs.ok("GET", "/prod/_doc/1", Value::Null).await;
}

/// Every node notices that it is another repository, though all is as before
/// but what is in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_that_is_registered_anew() {
    let setup = setup();
    let Setup { a, b, folder, .. } = &setup;
    put_repository(a, "r", "r").await;
    a.ok("PUT", "/shop/_doc/1?refresh=true", json!({ "n": 1 })).await;
    for name in ["old1", "old2", "old3"] {
        a.ok("PUT", &format!("/_snapshot/r/{name}?wait_for_completion=true"), Value::Null).await;
    }
    assert_eq!(names(b, "/_snapshot/r/_all").await.len(), 3);
    a.ok("DELETE", "/_snapshot/r", Value::Null).await;
    std::fs::remove_dir_all(folder.path().join("r")).unwrap();
    put_repository(a, "r", "r").await;
    a.ok("PUT", "/_snapshot/r/new?wait_for_completion=true", Value::Null).await;
    let made = files(folder.path());
    let cleaned = b.ok("POST", "/_snapshot/r/_cleanup", Value::Null).await;
    assert_eq!(cleaned["results"]["deleted_blobs"], 0);
    assert_eq!(names(b, "/_snapshot/r/_all").await, ["new"]);
    b.ok("PUT", "/_snapshot/r/newer?wait_for_completion=true", Value::Null).await;
    assert_eq!(names(a, "/_snapshot/r/_all").await, ["new", "newer"]);
    assert!(made.is_subset(&files(folder.path())));

    // What was found out about the place holds no longer either.
    a.ok("DELETE", "/_snapshot/r", Value::Null).await;
    std::fs::remove_dir_all(folder.path().join("r")).unwrap();
    let theirs = folder.path().join("r/indexes/prod/manifest");
    std::fs::create_dir_all(&theirs).unwrap();
    std::fs::write(theirs.join("00000000000000000001.json"), "theirs").unwrap();
    let before = files(folder.path());
    let body = json!({ "type": "fs", "settings": { "location": "r" } });
    a.ok("PUT", "/_snapshot/r?verify=false", body).await;
    for node in [a, b] {
        let (_, kind, reason) = node.refused("PUT", "/_snapshot/r/s", Value::Null).await;
        assert!(kind == "repository_verification_exception" && reason.contains("a cluster"), "{reason}");
    }
    assert_eq!(files(folder.path()), before);
}

/// Patterns with exceptions, and a deletion that nothing is meant by.
#[tokio::test(flavor = "multi_thread")]
async fn repositories_by_pattern() {
    let setup = setup();
    let Setup { a, .. } = &setup;
    assert_eq!(a.get("/_snapshot/f*,-f1").await, json!({}));
    a.ok("DELETE", "/_snapshot/*", Value::Null).await;
    for name in ["f1", "f2", "g"] {
        put_repository(a, name, name).await;
    }
    let found = a.get("/_snapshot/f*,-f1").await;
    assert_eq!(found.as_object().unwrap().keys().collect::<Vec<_>>(), ["f2"]);
    let (status, kind, reason) = a.refused("DELETE", "/_snapshot/zz*", Value::Null).await;
    assert_eq!((status, &*kind), (404, "repository_missing_exception"), "{reason}");
    a.ok("DELETE", "/_snapshot/f*", Value::Null).await;
    // Nobody means all by no name at all.
    for nothing in [",", "%20", "%20,"] {
        let (status, kind, _) = a.refused("DELETE", &format!("/_snapshot/{nothing}"), Value::Null).await;
        assert_eq!((status, &*kind), (404, "repository_missing_exception"), "{nothing}");
    }
    assert_eq!(a.get("/_snapshot").await.as_object().unwrap().len(), 1);
}

/// Whoever empties a repository by removing its folder can go on with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_whose_folder_was_removed() {
    let setup = setup();
    let Setup { a, b, folder, .. } = &setup;
    a.ok("PUT", "/shop", Value::Null).await;
    let place = folder.path().join("r");
    for (what, method, path) in [
        ("verified", "POST", "/_snapshot/r/_verify"),
        ("cleaned up", "POST", "/_snapshot/r/_cleanup"),
        ("used", "PUT", "/_snapshot/r/two?wait_for_completion=true"),
        ("registered", "PUT", "/_snapshot/r"),
    ] {
        put_repository(a, "r", "r").await;
        a.ok("PUT", "/_snapshot/r/one?wait_for_completion=true", Value::Null).await;
        std::fs::remove_dir_all(&place).unwrap();
        let body = match what {
            "registered" => json!({ "type": "fs", "settings": { "location": "r" } }),
            _ => Value::Null,
        };
        for api in [a, b] {
            let (status, told) = api.call(method, path, body.clone()).await;
            // The second one finds the snapshot of the first.
            assert!(status == 200 || (status == 400 && what == "used"), "{what}: {status} {told}");
        }
        let left = if what == "used" { vec!["two"] } else { Vec::new() };
        assert_eq!(names(a, "/_snapshot/r/_all").await, left, "{what}");
        a.ok("DELETE", "/_snapshot/r/*", Value::Null).await;
    }
}

/// What a node held that was killed is let go of as soon as no repository has
/// the snapshot any more.
#[tokio::test(flavor = "multi_thread")]
async fn indexes_that_nobody_copies_can_be_deleted() {
    let setup = setup();
    let Setup { a, b, folder, .. } = &setup;
    put_repository(a, "r", "r").await;
    let template = json!({ "index_patterns": ["logs*"], "data_stream": {}, "template": {} });
    a.ok("PUT", "/_index_template/logs", template).await;
    a.ok("POST", "/logs/_doc", json!({ "@timestamp": "2024-01-01T00:00:00Z" })).await;
    a.ok("PUT", "/shop", Value::Null).await;
    let backing = a.get("/_data_stream/logs").await["data_streams"][0]["indices"][0]["index_name"].clone();
    let hold = async || {
        let until = a.node.storage.now().await.unwrap() + 1_200_000;
        let holder = holder_for_snapshot("01kd8f7m2q9c4v6x8z0a1b3c5d");
        for index in ["shop", backing.as_str().unwrap()] {
            a.node.metastore.pin(index, &Pin { version: 1, until, holder: &holder }).await.unwrap();
        }
    };
    hold().await;
    // Somebody may be at it in a repository that does not answer.
    let place = folder.path().join("r");
    let elsewhere = folder.path().join("moved");
    std::fs::rename(&place, &elsewhere).unwrap();
    std::fs::write(&place, "no folder").unwrap();
    for path in ["/shop", "/_data_stream/logs"] {
        let (status, kind, _) = b.refused("DELETE", path, Value::Null).await;
        assert_eq!((status, &*kind), (400, "snapshot_in_progress_exception"), "{path}");
    }
    std::fs::remove_file(&place).unwrap();
    std::fs::rename(&elsewhere, &place).unwrap();
    for path in ["/shop", "/_data_stream/logs"] {
        b.ok("DELETE", path, Value::Null).await;
    }
}

/// An index that may not be deleted now has changed neither its stream nor
/// aliases that were to take its place.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_refused_has_changed_nothing() {
    let setup = setup();
    let Setup { a, folder, .. } = &setup;
    let template = json!({ "index_patterns": ["logs*"], "data_stream": {}, "template": {} });
    a.ok("PUT", "/_index_template/logs", template).await;
    a.ok("POST", "/logs/_doc", json!({ "@timestamp": "2024-01-01T00:00:00Z" })).await;
    a.ok("POST", "/logs/_rollover", Value::Null).await;
    for index in ["other", "shop"] {
        a.ok("PUT", &format!("/{index}"), Value::Null).await;
    }
    let backing = a.get("/_data_stream/logs").await["data_streams"][0]["indices"][0]["index_name"].clone();
    let backing = backing.as_str().unwrap();
    let state = async || {
        let streams = a.get("/_data_stream").await["data_streams"][0]["indices"].clone();
        (streams, a.get("/_alias").await, a.get("/*?expand_wildcards=all").await)
    };
    let alias = json!({ "actions": [
        { "add": { "index": "other", "alias": "shop" } }, { "remove_index": { "index": "shop" } },
    ] });
    let modify = json!({ "actions": [
        { "delete_backing_index": { "data_stream": "logs", "index": backing } },
    ] });
    let requests = [
        ("DELETE", "/shop".to_string(), Value::Null),
        ("DELETE", "/other,shop".to_string(), Value::Null),
        ("DELETE", format!("/{backing}"), Value::Null),
        ("DELETE", "/_data_stream/logs".to_string(), Value::Null),
        ("POST", "/_aliases".to_string(), alias),
        ("POST", "/_data_stream/_modify".to_string(), modify),
    ];
    let all_refused = async |status: u16, kind: &str| {
        let before = state().await;
        for (method, path, body) in &requests {
            let refused = a.refused(method, path, body.clone()).await;
            assert_eq!((refused.0, &*refused.1), (status, kind), "{path}: {}", refused.2);
            assert_eq!(state().await, before, "{path}");
        }
    };
    // A repository that does not answer.
    put_repository(a, "r", "r").await;
    std::fs::remove_dir_all(folder.path().join("r")).unwrap();
    std::fs::write(folder.path().join("r"), "no folder").unwrap();
    let until = a.node.storage.now().await.unwrap() + 1_200_000;
    let holder = holder_for_snapshot("01kd8f7m2q9c4v6x8z0a1b3c5d");
    let pin = Pin { version: 1, until, holder: &holder };
    for index in ["shop", backing] {
        a.node.metastore.pin(index, &pin).await.unwrap();
    }
    all_refused(400, "snapshot_in_progress_exception").await;
    for index in ["shop", backing] {
        a.node.metastore.unpin(index, &pin).await.unwrap();
    }

    let block = |is_set: bool| json!({ "index.blocks.read_only": is_set });
    let set = async |is_set: bool| {
        for index in ["shop", backing] {
            a.ok("PUT", &format!("/{index}/_settings"), block(is_set)).await;
        }
    };
    set(true).await;
    all_refused(403, "cluster_block_exception").await;
    set(false).await;
    for (method, path, body) in &requests[4..] {
        a.ok(method, path, body.clone()).await;
    }
    assert_eq!(a.get("/_alias/shop").await, json!({ "other": { "aliases": { "shop": {} } } }));
    assert_eq!(a.get("/_data_stream/logs").await["data_streams"][0]["indices"].as_array().unwrap().len(), 1);
    assert_eq!(a.call("GET", &format!("/{backing}"), Value::Null).await.0, 404);
}

/// Waits until nobody is making a snapshot any more.
async fn all_have_ended(api: &Api, repository: &str) {
    for _ in 0..1000 {
        let all = api.get(&format!("/_snapshot/{repository}/_all")).await;
        if all["snapshots"].as_array().unwrap().iter().all(|one| one["state"] != "IN_PROGRESS") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{}", api.get(&format!("/_snapshot/{repository}/_all")).await);
}

/// Files of a snapshot may take long, if they are large or there is a limit.
/// Whoever asks about snapshots, or deletes another one, does not wait.
#[tokio::test(flavor = "multi_thread")]
async fn files_on_their_way_hold_nobody_up() {
    let Setup { a, folder: _folder, bucket: _bucket, .. } = &setup();
    let slow = json!({ "location": "r", "max_snapshot_bytes_per_sec": "1b" });
    put_repository(a, "r", "r").await;
    a.ok("PUT", "/few/_doc/1?refresh=true", json!({ "n": 1 })).await;
    a.ok("PUT", "/_snapshot/r/done?wait_for_completion=true", Value::Null).await;
    a.ok("PUT", "/_snapshot/r", json!({ "type": "fs", "settings": slow })).await;
    for n in 0..40 {
        a.ok("PUT", &format!("/many-{}/_doc/{n}?refresh=true", n % 10), json!({ "n": n })).await;
    }
    a.ok("PUT", "/_snapshot/r/slow", Value::Null).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    for (method, path) in [
        ("GET", "/_snapshot/r/_all"),
        ("GET", "/_snapshot/r/slow/_status"),
        ("DELETE", "/_snapshot/r/done"),
        ("DELETE", "/_snapshot/r/slow"),
    ] {
        let answer = tokio::time::timeout(Duration::from_secs(20), a.ok(method, path, Value::Null)).await;
        assert!(answer.is_ok(), "{method} {path}");
    }
}

/// It is there with all its indexes or gone with them, as the answer says.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_may_be_deleted_while_a_snapshot_begins() {
    let setup = slow_setup(Duration::from_millis(2));
    let Setup { a, b, .. } = &setup;
    put_repository(a, "r", "r").await;
    let template = json!({ "index_patterns": ["logs*"], "data_stream": {}, "template": {} });
    a.ok("PUT", "/_index_template/logs", template).await;
    for round in 0..16 {
        let stream = format!("logs{round}");
        a.ok("PUT", &format!("/_data_stream/{stream}"), Value::Null).await;
        for _ in 0..3 {
            a.ok("POST", &format!("/{stream}/_rollover"), Value::Null).await;
        }
        let path = format!("/_snapshot/r/s{round}?wait_for_completion=true");
        let deleting = async {
            tokio::time::sleep(Duration::from_millis(4 * round)).await;
            b.call("DELETE", &format!("/_data_stream/{stream}"), Value::Null).await
        };
        let ((made, snapshot), (deleted, told)) =
            tokio::join!(a.call("PUT", &path, json!({ "indices": stream })), deleting);
        // There may have been no such stream any more.
        assert!(made == 200 || (made == 404 && deleted == 200), "{round}: {snapshot}");
        let left = a.get(&format!("/.ds-{stream}-*?expand_wildcards=all")).await;
        let left = left.as_object().unwrap().len();
        let (found, _) = a.call("GET", &format!("/_data_stream/{stream}"), Value::Null).await;
        assert!(matches!((deleted, found, left), (200, 404, 0) | (400, 200, 4)), "{round}: {told}, {left}");
        if made == 200 {
            let made = &snapshot["snapshot"];
            assert_eq!(made["state"], "SUCCESS", "{made}");
            let (streams, indexes) = (made["data_streams"].as_array(), made["indices"].as_array());
            assert_eq!(streams.unwrap().is_empty(), indexes.unwrap().is_empty(), "{made}");
        }
    }
}

/// Whoever asks for a snapshot and goes away leaves none that nobody makes.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_may_go_away_at_any_moment() {
    let setup = slow_setup(Duration::from_millis(1));
    let Setup { a, .. } = &setup;
    put_repository(a, "r", "r").await;
    a.ok("PUT", "/shop", Value::Null).await;
    let began = Instant::now();
    a.ok("PUT", "/_snapshot/r/whole", Value::Null).await;
    let whole = began.elapsed();
    for round in 0..60 {
        let path = format!("/_snapshot/r/s{round}");
        let asking = a.call("PUT", &path, Value::Null);
        let _ = tokio::time::timeout(whole * round / 50, asking).await;
    }
    all_have_ended(a, "r").await;
    assert!(names(a, "/_snapshot/r/_all").await.len() > 1, "nobody has come far enough");
}

/// One index that is damaged does not keep the others from being saved.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_that_cannot_be_read_is_a_failure_of_its_own() {
    let setup = setup();
    let Setup { a, b, bucket, .. } = &setup;
    put_repository(a, "r", "r").await;
    for index in ["fine", "torn"] {
        a.ok("PUT", &format!("/{index}/_doc/1?refresh=true"), json!({ "n": 1 })).await;
    }
    let manifests = bucket.path().join("indexes/torn/manifest");
    for manifest in std::fs::read_dir(manifests).unwrap() {
        std::fs::write(manifest.unwrap().path(), "{").unwrap();
    }
    // This one has not read it before.
    for indices in ["*", "fine,torn"] {
        let body = json!({ "indices": indices });
        let (status, told) = b.call("PUT", "/_snapshot/r/whole?wait_for_completion=true", body).await;
        assert!(status == 500 && told.to_string().contains("torn"), "{told}");
        let body = json!({ "indices": indices, "partial": true });
        let made = b.ok("PUT", "/_snapshot/r/part?wait_for_completion=true", body).await;
        let made = &made["snapshot"];
        assert_eq!(made["state"], "PARTIAL", "{made}");
        assert_eq!(made["shards"], json!({ "total": 2, "failed": 1, "successful": 1 }));
        assert_eq!(made["failures"][0]["index"], "torn");
        b.ok("DELETE", "/_snapshot/r/*", Value::Null).await;
    }
}

/// What a stream could not take is found by looking at the stream alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_is_not_whole_without_its_failures() {
    let setup = setup();
    let Setup { a, b, bucket, .. } = &setup;
    put_repository(a, "r", "r").await;
    let template = json!({ "index_patterns": ["logs*"], "data_stream": {}, "template": {
        "mappings": { "properties": { "n": { "type": "long" } } },
        "data_stream_options": { "failure_store": { "enabled": true } },
    } });
    a.ok("PUT", "/_index_template/logs", template).await;
    a.ok("POST", "/logs/_doc", json!({ "@timestamp": "2024-01-01T00:00:00Z", "n": "none" })).await;
    let stream = a.get("/_data_stream/logs").await["data_streams"][0].clone();
    let failures = stream["failure_store"]["indices"][0]["index_name"].as_str().unwrap();
    let whole = a.ok("PUT", "/_snapshot/r/one?wait_for_completion=true", json!({ "indices": "logs" })).await;
    assert!(whole["snapshot"]["indices"].as_array().unwrap().contains(&failures.into()), "{whole}");
    let manifests = bucket.path().join(format!("indexes/{}/manifest", index_folder(failures)));
    for manifest in std::fs::read_dir(manifests).unwrap() {
        std::fs::write(manifest.unwrap().path(), "{").unwrap();
    }
    let body = json!({ "indices": "logs" });
    let (status, told) = b.call("PUT", "/_snapshot/r/two?wait_for_completion=true", body).await;
    assert!(status == 500 && told.to_string().contains(failures), "{told}");
    let body = json!({ "indices": "logs", "partial": true });
    let made = b.ok("PUT", "/_snapshot/r/three?wait_for_completion=true", body).await;
    assert_eq!(made["snapshot"]["state"], "PARTIAL", "{made}");
    assert_eq!(made["snapshot"]["failures"][0]["index"], failures);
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
    // Nor of what is going on there, which they cannot stop either.
    let made = ask(admin, "POST", "/_ruskdb/keys", json!({ "name": "app", "role": "write" })).await.1;
    let made: Value = serde_json::from_str(&made).unwrap();
    let writer = made["key"].as_str().unwrap();
    let action = "cluster:admin/snapshot/create";
    let task = json!({
        "node": "far", "id": 7, "action": action, "cancellable": true, "description": "hidden",
        "status": { "of": "hidden" }, "headers": { "X-Opaque-Id": "hidden" },
    });
    let now = other.node.storage.now().await.unwrap();
    let running = json!({ "who": {}, "task": task, "at_ms": now, "completed": false }).to_string();
    other.node.storage.put("system/tasks/running/far/7", running.into()).await.unwrap();
    let is_asked = async || other.node.storage.get("system/tasks/cancel/far/7").await.unwrap().is_some();
    assert_eq!(ask(writer, "POST", "/_tasks/far:7/_cancel", Value::Null).await.0, 403);
    assert_eq!(ask(writer, "POST", "/_reindex/far:7/_cancel", Value::Null).await.0, 404);
    assert_eq!(ask(writer, "POST", "/_tasks/_cancel", Value::Null).await.0, 403);
    assert!(!is_asked().await);
    let path = "/_reindex/far:7/_rethrottle?requests_per_second=1";
    let told = ask(writer, "POST", path, Value::Null).await.1;
    assert!(told.contains("is missing") && !told.contains("hidden"), "{told}");
    for path in ["/_tasks?detailed", "/_cat/tasks?detailed", "/_tasks/far:7"] {
        assert!(ask(admin, "GET", path, Value::Null).await.1.contains("hidden"), "{path}");
        for key in [reader, writer] {
            let (status, told) = ask(key, "GET", path, Value::Null).await;
            assert!(status == 200 && told.contains(action) && !told.contains("hidden"), "{path}: {told}");
        }
    }
    assert_eq!(ask(admin, "POST", "/_tasks/far:7/_cancel", Value::Null).await.0, 200);
    assert!(is_asked().await);
    let done = json!({
        "who": {}, "task": task, "at_ms": now, "completed": true, "response": { "snapshot": "hidden" },
        "error": { "type": "repository_exception", "reason": "[hidden] is gone" },
    });
    other.node.storage.put("system/tasks/done/far/8", done.to_string().into()).await.unwrap();
    assert!(ask(admin, "GET", "/_tasks/far:8", Value::Null).await.1.contains("hidden"));
    let (status, told) = ask(writer, "GET", "/_tasks/far:8", Value::Null).await;
    assert!(status == 200 && told.contains("repository_exception") && !told.contains("hidden"), "{told}");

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
