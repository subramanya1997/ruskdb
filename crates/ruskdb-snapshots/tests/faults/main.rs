//! Snapshots on stores that stop, lose answers or are slow, and with many at
//! work at once. Whatever happens, what is called complete is all there.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use parking_lot::Mutex;
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};
use ruskdb_common::IndexConfig;
use ruskdb_ingest::collect_garbage;
use ruskdb_metastore::synonyms::rules_key;
use ruskdb_metastore::{
    Backing, Manifest, Metastore, Registry, RetiredSplit, Stream, Streams, VersionsMeta, deletes_key,
    split_key,
};
use ruskdb_snapshots::{Allowed, Id, Order, Patience, Record, Repository, State, Surroundings, Terms};
use ruskdb_split::Versions;
use ruskdb_storage::{Storage, StorageOptions};

use world::{Fault, Faults, World, terms};

mod world;

/// Two snapshots with a change in between, the first deleted, and a cleaning
/// up, on a store that fails at one place. Returns whether it got that far.
async fn with_fault(is_beside: bool, fault: Fault, at: usize) -> bool {
    let about = format!("{fault:?} at {at}, beside {is_beside}");
    let world = World::new(is_beside);
    let before = world.healthy();
    before.create("a", &["s1", "s22", "s333"]).await;
    before.create("b", &["t1"]).await;
    before.create("empty", &[]).await;
    before.put_synonyms("s", &["i, j"]).await;
    before.put_synonyms("t", &["k, l"]).await;
    before.delete_from("a", 1).await;
    let all = ["a", "b", "empty"];
    before.make("one", &all).await.unwrap();
    before.delete_from("a", 2).await;
    before.add_split("a", "s4444", false).await;
    let drop_first = |m: &mut Manifest| {
        m.splits.remove(1);
        Ok(())
    };
    before.metastore.commit("a", drop_first).await.unwrap();
    before.put_synonyms("s", &["i, j", "m, n"]).await;

    let faults = Faults::new(fault, at);
    let shaky = world.node(&faults, Duration::from_secs(600));
    let made = shaky.make("two", &all).await;
    let deleted = shaky.delete("one").await;
    let cleaned = shaky.repository.clean_up().await;
    let reached = faults.was_reached();
    assert!(reached || (made.is_ok() && deleted.is_ok() && cleaned.is_ok()), "{about}: {made:?} {deleted:?}");

    // For this one, whoever says nothing at the moment is dead.
    let after = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
    after.check(&about).await;
    let names = after.names().await;
    assert!(made.is_err() || names.contains(&"two".to_string()), "{about}: {names:?}");
    assert!(deleted.is_err() || !names.contains(&"one".to_string()), "{about}: {names:?}");
    after.make("three", &all).await.unwrap_or_else(|e| panic!("{about}: {e}"));
    after.repository.clean_up().await.unwrap_or_else(|e| panic!("{about}: {e}"));
    let needed = after.needed(&about).await;
    let there = world.keys().await;
    assert_eq!(there, needed, "{about}");
    // Nothing more to be done.
    let nothing = after.repository.clean_up().await.unwrap();
    assert_eq!(nothing, Default::default(), "{about}");
    // Whoever has been taken for dead cannot come back.
    after.delete_all().await;
    assert!(world.keys().await.is_empty(), "{about}");
    reached
}

#[tokio::test(flavor = "multi_thread")]
async fn whatever_request_fails() {
    for is_beside in [false, true] {
        for fault in [Fault::Stop, Fault::StopAfter, Fault::Fail, Fault::Lose] {
            let mut at = 0;
            loop {
                let some = (at..at + 16).map(|at| tokio::spawn(with_fault(is_beside, fault, at)));
                let reached = futures::future::try_join_all(some).await.unwrap();
                at += 16;
                if reached.contains(&false) {
                    break;
                }
            }
            assert!(at > 60, "{at} requests are too few for what is done");
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Work {
    Make,
    Delete,
    CleanUp,
}

/// While a node is just about to make its request number `at`, another one
/// makes a snapshot, and deletes that whose files it refers to. Returns
/// whether there was such a request.
async fn with_others(work: Work, at: usize) -> bool {
    let about = format!("{work:?} at {at}");
    let world = World::new(false);
    let others = world.healthy();
    others.create("a", &["s1", "s22"]).await;
    others.make("one", &["a"]).await.unwrap();
    others.make("two", &["a"]).await.unwrap();
    let faults = Faults::new(Fault::Wait, at);
    let node = world.node(&faults, Duration::from_secs(600));
    let mut working = tokio::spawn(async move {
        match work {
            Work::Make => node.make("four", &["a"]).await,
            Work::Delete => node.delete("one").await,
            Work::CleanUp => node.repository.clean_up().await.map(|_| ()),
        }
    });
    let is_waiting = tokio::select! {
        done = &mut working => {
            done.unwrap().unwrap();
            false
        }
        () = faults.is_waiting() => true,
    };
    if is_waiting {
        others.make("three", &["a"]).await.unwrap_or_else(|e| panic!("{about}: {e}"));
        for name in ["one", "two"] {
            others.delete(name).await.unwrap_or_else(|e| panic!("{about}: {e}"));
        }
        faults.go_on();
        working.await.unwrap().unwrap_or_else(|e| panic!("{about}: {e}"));
        assert!(others.names().await.contains(&"three".to_string()), "{about}");
    }
    others.check(&about).await;
    others.repository.clean_up().await.unwrap();
    assert_eq!(world.keys().await, others.check(&about).await, "{about}");
    is_waiting
}

#[tokio::test(flavor = "multi_thread")]
async fn whatever_others_do_in_between() {
    for work in [Work::Make, Work::Delete, Work::CleanUp] {
        let mut at = 0;
        while with_others(work, at).await {
            at += 1;
        }
        assert!(at > 10, "{at} requests are too few for {work:?}");
    }
}

/// A request goes on for a while after nobody waits for it any more.
#[tokio::test(flavor = "multi_thread")]
async fn signs_of_life_do_not_come_too_late() {
    let world = World::new(false);
    let healthy = world.healthy();
    healthy.create("a", &["s1"]).await;
    healthy.create("lost", &["t1"]).await;
    healthy.cluster.delete(&split_key("lost", "t1")).await.unwrap();
    let lateness = Duration::from_millis(30);
    let node = world.node(&Faults::late(lateness), Duration::from_secs(600));
    for round in 0..10 {
        let index = if round % 2 == 0 { "a" } else { "lost" };
        let attempt = node.repository.begin(&round.to_string()).await.unwrap();
        let order = Order {
            indexes: vec![index.into()],
            partial: false,
            synonyms: false,
            around: Surroundings::default(),
        };
        let made = attempt.make(&node.cluster, &node.metastore, order, &Mutex::default()).await;
        assert_eq!(made.is_ok(), index == "a");
        tokio::time::sleep(2 * lateness).await;
        let signs = world.keys().await.into_iter().filter(|key| key.starts_with("alive/")).count();
        assert_eq!(signs, 0, "in round {round}");
    }
}

/// The same for the record, which nobody would clean up: it would be taken for
/// one that the catalogue has lost.
#[tokio::test(flavor = "multi_thread")]
async fn records_do_not_come_too_late() {
    let world = World::new(false);
    let healthy = world.healthy();
    healthy.create("a", &["s1"]).await;
    let lateness = Duration::from_millis(60);
    for round in 0..8 {
        let node = Arc::new(world.node(&Faults::late(lateness), Duration::from_secs(600)));
        let making = tokio::spawn({
            let node = node.clone();
            async move { node.make("one", &["a"]).await }
        });
        while !world.keys().await.iter().any(|key| key.starts_with("indexes/")) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(lateness / 8 * round).await;
        node.delete("one").await.unwrap();
        // It may have been faster.
        let _ = making.await.unwrap();
        tokio::time::sleep(2 * lateness).await;
        world.node(&Faults::new(Fault::None, 0), Duration::ZERO).repository.clean_up().await.unwrap();
        assert!(world.keys().await.is_empty(), "in round {round}: {:?}", world.keys().await);
    }
}

/// A node makes a snapshot, and one of its requests is done without an answer.
/// Before it makes the next one others refer to the same files, and delete that
/// snapshot. Returns whether it was complete at that moment, and whether there
/// was such a request.
async fn with_lost_answer(at: usize) -> (bool, bool) {
    let world = World::new(false);
    let others = world.healthy();
    others.create("a", &["s1", "s22"]).await;
    let faults = Faults::new(Fault::LoseAndWait, at);
    let node = world.node(&faults, Duration::from_secs(600));
    let mut making = tokio::spawn(async move { node.make("one", &["a"]).await });
    tokio::select! {
        // It may have given up right away.
        _ = &mut making => return (false, faults.was_reached()),
        () = faults.is_waiting() => {}
    }
    let is_complete = others.names().await == ["one"];
    if is_complete {
        others.make("two", &["a"]).await.unwrap();
        others.delete("one").await.unwrap();
    }
    faults.go_on();
    let _ = making.await.unwrap();
    if is_complete {
        let needed = others.check_one(&others.id_of("two").await).await;
        assert_eq!(needed, Ok(world.keys().await), "at {at}");
    }
    (is_complete, true)
}

#[tokio::test(flavor = "multi_thread")]
async fn others_may_need_files_of_who_did_not_hear_that_it_was_done() {
    let (mut complete, mut at) = (0, 0);
    loop {
        let (is_complete, is_reached) = with_lost_answer(at).await;
        complete += usize::from(is_complete);
        if !is_reached {
            break;
        }
        at += 1;
    }
    assert!(complete > 0 && at > 30, "{complete} of {at}");
}

/// Several nodes that make, delete and clean up at the same time, with
/// requests that take very different times. Some of them take others for dead
/// although they are not.
#[tokio::test(flavor = "multi_thread")]
async fn many_at_once() {
    let runs = (0..24).map(|seed| tokio::spawn(crowd(seed)));
    let made = futures::future::try_join_all(runs).await.unwrap();
    let (made, failed) = made.into_iter().fold((0, 0), |all, one| (all.0 + one.0, all.1 + one.1));
    assert!(made > 100 && failed > 10, "{made} were made and {failed} were not");
}

async fn crowd(seed: u64) -> (usize, usize) {
    let world = World::new(seed.is_multiple_of(2));
    let healthy = Arc::new(world.healthy());
    healthy.create("a", &["s0"]).await;
    healthy.create("b", &["t0"]).await;
    let slowness = Duration::from_millis(8);
    let (made, failed) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut all = Vec::new();
    for number in 0..5_u64 {
        let world = world.clone();
        let healthy = healthy.clone();
        let (made, failed) = (made.clone(), failed.clone());
        all.push(tokio::spawn(async move {
            let mut rng = StdRng::seed_from_u64(seed * 100 + number);
            let faults = Faults::slow(slowness, seed * 1000 + number);
            // Two have no patience at all.
            let dead_after = Duration::from_millis(if number < 2 { 0 } else { 600_000 });
            let node = world.node(&faults, dead_after);
            for round in 0..8 {
                match rng.random_range(0..10) {
                    0..5 => {
                        let index = if rng.random_bool(0.5) { "a" } else { "b" };
                        healthy.add_split(index, &format!("n{number}-{round}"), rng.random_bool(0.5)).await;
                        let count = if node.make(&format!("s{number}-{round}"), &["a", "b"]).await.is_ok() {
                            &made
                        } else {
                            &failed
                        };
                        count.fetch_add(1, Relaxed);
                    }
                    5..9 => {
                        let names = healthy.names().await;
                        if let Some(name) = names.choose(&mut rng) {
                            // Somebody else may be at the same.
                            let _ = node.delete(name).await;
                        }
                    }
                    _ => {
                        let _ = node.repository.clean_up().await;
                    }
                }
                healthy.check(&format!("seed {seed}, node {number}, round {round}")).await;
            }
        }));
    }
    futures::future::try_join_all(all).await.unwrap();
    let last = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
    last.repository.clean_up().await.unwrap();
    let needed = last.needed(&format!("seed {seed}, in the end")).await;
    assert_eq!(world.keys().await, needed, "seed {seed}");
    (made.load(Relaxed), failed.load(Relaxed))
}

/// A store that knows nothing of conditions, as some that call themselves
/// compatible do not.
#[derive(Debug)]
struct Careless(InMemory);

impl std::fmt::Display for Careless {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Careless")
    }
}

#[async_trait]
impl ObjectStore for Careless {
    async fn put_opts(
        &self,
        path: &Path,
        data: PutPayload,
        _: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.0.put_opts(path, data, PutOptions::default()).await
    }

    async fn put_multipart_opts(
        &self,
        path: &Path,
        options: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.0.put_multipart_opts(path, options).await
    }

    async fn get_opts(&self, path: &Path, options: GetOptions) -> object_store::Result<GetResult> {
        self.0.get_opts(path, options).await
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.0.delete_stream(paths)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.0.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.0.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> object_store::Result<()> {
        self.0.copy_opts(from, to, options).await
    }
}

#[tokio::test]
async fn a_store_without_conditions_is_refused() {
    let storage = Storage::new(Arc::new(Careless(InMemory::new())), "", StorageOptions::default());
    let repository = Repository::new("repo", storage.clone(), terms(Patience::default()));
    let refused = repository.verify().await.unwrap_err().to_string();
    assert!(refused.contains("If-None-Match"), "{refused}");
    // Also if nobody has asked, and then nothing is written.
    let refused = repository.begin("one").await.map(|_| ()).unwrap_err().to_string();
    assert!(refused.contains("If-None-Match"), "{refused}");
    assert!(storage.list("", None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_readonly_repository_is_only_read() {
    let world = World::new(false);
    let node = world.healthy();
    node.create("a", &["s1"]).await;
    node.make("one", &["a"]).await.unwrap();
    let before = world.keys().await;
    let storage = Storage::new(world.repository.clone(), "r", StorageOptions::default());
    let readonly = Terms { readonly: true, ..terms(Patience::default()) };
    let repository = Repository::new("repo", storage, readonly);
    repository.verify().await.unwrap();
    let id = repository.catalogue(Duration::ZERO).await.unwrap().complete().remove(0);
    assert_eq!(repository.record(&id).await.unwrap().indexes.len(), 1);
    let refusals = [
        repository.begin("two").await.map(|_| ()),
        repository.delete(&[id]).await,
        repository.clean_up().await.map(|_| ()),
    ];
    for refused in refusals {
        assert!(refused.unwrap_err().to_string().contains("readonly"));
    }
    assert_eq!(world.keys().await, before);
}

#[tokio::test]
async fn only_what_is_new_is_copied() {
    let world = World::new(false);
    let node = world.healthy();
    node.create("a", &["s1", "s22"]).await;
    let new_files = async |name: &str| {
        node.make(name, &["a"]).await.unwrap();
        let catalogue = node.repository.catalogue(Duration::ZERO).await.unwrap();
        let id = catalogue.find(name).unwrap().0.clone();
        let index = node.repository.record(&id).await.unwrap().indexes[0].clone();
        (index.files, index.new_files)
    };
    // One of them lists the others.
    assert_eq!(new_files("one").await, (3, 3));
    assert_eq!(new_files("two").await, (3, 1));
    node.add_split("a", "s333", true).await;
    node.delete_from("a", 1).await;
    assert_eq!(new_files("three").await, (5, 3));
    // Files stay as long as one of those that share them.
    node.delete("one").await.unwrap();
    node.delete("two").await.unwrap();
    node.check("after deleting").await;
    assert_eq!(new_files("four").await, (5, 1));
    // An index that has got the name since shares nothing.
    node.metastore.delete_index("a").await.unwrap();
    node.create("a", &["s1"]).await;
    assert_eq!(new_files("five").await, (2, 2));
}

#[tokio::test]
async fn damage_is_noticed_and_does_not_spread() {
    let world = World::new(false);
    let node = world.healthy();
    // The first is known by its checksum.
    node.create("a", &["s1"]).await;
    node.create("b", &["t1"]).await;
    node.cluster
        .put(&split_key("a", "s1"), Bytes::from("content of s1 ".repeat(3).replace("s1", "s2")))
        .await
        .unwrap();
    let refused = node.make("one", &["a", "b"]).await.unwrap_err().to_string();
    assert!(refused.contains("damaged") && refused.contains("[a]"), "{refused}");
    assert!(world.keys().await.is_empty(), "{:?}", world.keys().await);
    let failed = node.repository.catalogue(Duration::ZERO).await.unwrap();
    assert!(matches!(failed.find("one").unwrap().1.state, State::Failed { .. }));

    // Without that index the others can be saved.
    let attempt = node.repository.begin("two").await.unwrap();
    let order = Order {
        indexes: vec!["a".into(), "b".into(), "gone".into()],
        partial: true,
        synonyms: false,
        around: Surroundings::default(),
    };
    let record = attempt.make(&node.cluster, &node.metastore, order, &Mutex::default()).await.unwrap();
    assert_eq!((record.indexes.len(), record.failures.len()), (1, 1));
    assert_eq!((&*record.indexes[0].name, &*record.failures[0].index), ("b", "a"));
    node.delete("two").await.unwrap();
    node.delete("one").await.unwrap();
    node.repository.clean_up().await.unwrap();
    assert!(world.keys().await.is_empty(), "{:?}", world.keys().await);
}

/// Lists have no checksum that says so, and whoever restores them would find
/// out too late.
#[tokio::test]
async fn damaged_lists_are_not_copied() {
    let node = World::new(false).healthy();
    node.create("a", &["s1"]).await;
    node.create("b", &["t1"]).await;
    node.delete_from("a", 3).await;
    let versions = Versions::from_runs(&[(0, 4, 2)]).to_bytes();
    let id = node.metastore.write_list("a", versions.into()).await.unwrap();
    let refer = |m: &mut Manifest| {
        m.splits[0].versions = Some(VersionsMeta::Listed(id.clone()));
        Ok(())
    };
    node.metastore.commit("a", refer).await.unwrap();
    node.put_synonyms("s", &["i, j", "k, l"]).await;
    let manifest = node.metastore.manifest("a", Duration::ZERO).await.unwrap();
    let rules = node.metastore.synonym_sets(Duration::ZERO).await.unwrap().sets["s"].newest.object.clone();
    let of_index = manifest.splits[0].lists().map(|list| ("a", deletes_key("a", list)));
    for (what, key) in of_index.chain([("synonyms", rules_key(&rules))]) {
        let whole = node.cluster.get(&key).await.unwrap().unwrap();
        let empty =
            if what == "a" { Bytes::new() } else { Bytes::from_static(br#"{"format":1,"rules":[]}"#) };
        for damaged in [Some(whole.slice(..whole.len() - 4)), Some(empty), None] {
            match damaged {
                Some(damaged) => node.cluster.put(&key, damaged).await.unwrap(),
                None => node.cluster.delete(&key).await.unwrap(),
            }
            let refused = node.make("one", &["a", "b"]).await.unwrap_err().to_string();
            assert!(refused.contains(what) && refused.contains(&key), "{refused}");
            let order = Order {
                indexes: vec!["a".into(), "b".into()],
                partial: true,
                synonyms: true,
                around: Surroundings::default(),
            };
            let attempt = node.repository.begin("two").await.unwrap();
            let record =
                attempt.make(&node.cluster, &node.metastore, order, &Mutex::default()).await.unwrap();
            let failed: Vec<&str> = record.failures.iter().map(|failure| &*failure.index).collect();
            assert_eq!((failed, record.synonyms.is_some()), (vec![what], what == "a"), "{key}");
            node.delete_all().await;
        }
        node.cluster.put(&key, whole).await.unwrap();
    }
    node.make("one", &["a", "b"]).await.unwrap();
    assert_eq!(node.check("whole").await.iter().filter(|key| key.starts_with("files/")).count(), 5);
}

/// What says which indexes a stream has goes with those that are saved.
#[tokio::test]
async fn a_stream_has_no_indexes_that_are_not_there() {
    let node = World::new(false).healthy();
    let stream = serde_json::json!({ "id": "x", "generation": 3, "indexes": [] });
    let mut stream: Stream = serde_json::from_value(stream).unwrap();
    for index in ["a1", "a2", "a3", "b"] {
        node.create(index, &["s1"]).await;
        let manifest = node.metastore.manifest(index, Duration::ZERO).await.unwrap();
        if index != "b" {
            stream.indexes.push(Backing::of(&manifest));
        }
    }
    let around = Surroundings {
        streams: [("a".to_string(), stream.clone())].into(),
        aliases: ["a", "a1", "b"].map(|owner| (owner.to_string(), Default::default())).into(),
        ..Surroundings::default()
    };
    let make = async |name| {
        let order = Order {
            indexes: ["a1", "a2", "a3", "b"].map(String::from).to_vec(),
            partial: false,
            synonyms: false,
            around: around.clone(),
        };
        let attempt = node.repository.begin(name).await.unwrap();
        attempt.make(&node.cluster, &node.metastore, order, &Mutex::default()).await.unwrap()
    };
    let indexes = |record: &Record| record.indexes.iter().map(|index| index.name.clone()).collect::<Vec<_>>();
    let owners = |record: &Record| record.around.aliases.keys().cloned().collect::<Vec<_>>();
    let create = |streams: &mut Streams| streams.create("a", stream.clone());
    node.metastore.registry().update(create).await.unwrap();
    // One that is too old goes first.
    node.metastore.delete_index("a1").await.unwrap();
    let record = make("one").await;
    assert_eq!(indexes(&record), ["a2", "a3", "b"]);
    assert_eq!(owners(&record), ["a", "b"]);
    assert_eq!(record.around.streams["a"].indexes, stream.indexes[1..]);
    // The stream goes before its indexes, one after the other.
    let delete = |streams: &mut Streams| {
        streams.delete("a");
        Ok(())
    };
    node.metastore.registry().update(delete).await.unwrap();
    let record = make("two").await;
    assert_eq!((indexes(&record), owners(&record)), (vec!["b".to_string()], vec!["b".to_string()]));
    assert!(record.around.streams.is_empty());
    let all = ["a2", "a3"].map(String::from);
    node.metastore.check_not_copied(&all).await.unwrap();
}

/// Nobody keeps the rules of a set that has been replaced, so whoever copies
/// them takes those that are new.
#[tokio::test(flavor = "multi_thread")]
async fn sets_of_synonyms_may_change_meanwhile() {
    let world = World::new(false);
    let healthy = world.healthy();
    for set in 10..99 {
        healthy.put_synonyms(&format!("s{set}"), &["old, older"]).await;
    }
    let last =
        async || healthy.metastore.synonym_sets(Duration::ZERO).await.unwrap().sets["s98"].newest.clone();
    let before = last().await;
    let slow = world.node(&Faults::slow(Duration::from_millis(40), 1), Duration::from_secs(600));
    let making = tokio::spawn(async move { slow.make("one", &[]).await });
    // The first of them have been copied.
    while !world.keys().await.iter().any(|key| key.starts_with("files/")) {
        assert!(!making.is_finished());
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    healthy.put_synonyms("s98", &["new, newer"]).await;
    healthy.metastore.sweep_synonyms(Duration::ZERO).await.unwrap();
    assert!(!world.keys().await.iter().any(|key| key.ends_with(&before.object)), "it was copied too early");
    making.await.unwrap().unwrap();
    healthy.check("changed meanwhile").await;
    let id = healthy.repository.catalogue(Duration::ZERO).await.unwrap().complete().remove(0);
    let kept = healthy.repository.record(&id).await.unwrap().synonyms.clone().unwrap();
    let sets = healthy.repository.kept(&kept, &id).await.unwrap().synonyms().unwrap();
    assert_eq!(sets.sets["s98"].newest, last().await);

    // If they are the same as before, only the list of them is new.
    healthy.make("two", &[]).await.unwrap();
    let id = healthy.repository.catalogue(Duration::ZERO).await.unwrap().find("two").unwrap().0.clone();
    let kept = healthy.repository.record(&id).await.unwrap().synonyms.clone().unwrap();
    assert_eq!((kept.docs, kept.files, kept.new_files), (89, 90, 1));

    // One that has got lost is an error.
    let object = &sets.sets["s17"].newest.object;
    healthy.cluster.delete(&rules_key(object)).await.unwrap();
    healthy.delete("one").await.unwrap();
    healthy.make("three", &[]).await.unwrap();
    healthy.delete("two").await.unwrap();
    healthy.delete("three").await.unwrap();
    let refused = healthy.make("four", &[]).await.unwrap_err().to_string();
    assert!(refused.contains("synonyms") && refused.contains(object.as_str()), "{refused}");
}

/// Nothing but what has been written here, and for long enough.
#[tokio::test]
async fn what_others_have_in_the_same_place_stays() {
    let world = World::new(false);
    let (young, old) = (world.healthy(), world.node(&Faults::new(Fault::None, 0), Duration::ZERO));
    young.create("a", &["s1"]).await;
    young.make("one", &["a"]).await.unwrap();
    let before = world.keys().await;
    let (s, index) = (Id::new(), "AZTZ3mLeHTyeYqOyAgT-_w");
    let left = [
        format!("indexes/{index}/{s}.json"),
        format!("files/{s}/{s}"),
        format!("plans/{s}.json"),
        format!("alive/{s}"),
        format!("verify/{s}/one"),
    ];
    let mut foreign = vec![
        "snapshots/2026/db-dump".to_string(),
        "snapshots/dump".to_string(),
        "indexes/prod/manifest/00000000000000000001.json".to_string(),
        "indexes/prod/pins/1".to_string(),
        format!("files/2026/{s}"),
        "alive/2026".to_string(),
    ];
    // Other repositories.
    for at in ["snapshots", "indexes/x", "files", &format!("files/{s}")] {
        foreign.extend(left.iter().map(|key| format!("{at}/{key}")));
        foreign.push(format!("{at}/snapshots/{s}.json"));
    }
    for key in left.iter().chain(&foreign) {
        world.overwrite(key, Some(Bytes::from_static(b"x"))).await;
    }
    assert_eq!(young.repository.clean_up().await.unwrap().files, 0);
    let cleared = old.repository.clean_up().await.unwrap();
    assert_eq!((cleared.files, cleared.bytes), (left.len(), left.len() as u64));
    let expected: BTreeSet<String> = before.into_iter().chain(foreign).collect();
    assert_eq!(world.keys().await, expected);
}

/// It may be whole: somebody has put an older catalogue back, or two nodes
/// have gone on with one each.
#[tokio::test]
async fn a_snapshot_that_the_catalogue_does_not_know_stays() {
    let world = World::new(false);
    let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
    node.create("a", &["s1", "s22"]).await;
    node.make("one", &["a"]).await.unwrap();
    let version = Registry::new(node.place.clone()).version(Duration::ZERO).await.unwrap();
    node.add_split("a", "s333", true).await;
    node.make("two", &["a"]).await.unwrap();
    let id = node.id_of("two").await;
    let whole = node.check_one(&id).await.unwrap();
    for later in node.place.list("system/registry", None).await.unwrap() {
        if later.path > format!("system/registry/{version:020}.json") {
            node.place.delete(&later.path).await.unwrap();
        }
    }
    assert_eq!(node.names().await, ["one"]);
    assert_eq!(node.repository.clean_up().await.unwrap().files, 0);
    node.delete("one").await.unwrap();
    node.repository.clean_up().await.unwrap();
    assert_eq!(node.check_one(&id).await, Ok(whole.clone()));
    assert_eq!(world.keys().await, whole);
}

/// The same with one from when a snapshot was still being made, which nobody
/// gives a sign of any more.
#[tokio::test]
async fn a_snapshot_that_only_seems_to_be_unfinished_stays() {
    let world = World::new(false);
    let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
    node.create("a", &["s1", "s22"]).await;
    let attempt = node.repository.begin("one").await.unwrap();
    let mut before = Vec::new();
    for version in node.place.list("system/registry", None).await.unwrap() {
        before.push((version.path.clone(), node.place.get(&version.path).await.unwrap().unwrap()));
    }
    let order =
        Order { indexes: vec!["a".into()], partial: false, synonyms: false, around: Surroundings::default() };
    attempt.make(&node.cluster, &node.metastore, order, &Mutex::default()).await.unwrap();
    node.add_split("a", "s333", true).await;
    node.make("two", &["a"]).await.unwrap();
    let (one, two) = (node.id_of("one").await, node.id_of("two").await);
    let of_two = node.check_one(&two).await.unwrap();
    let all = world.keys().await;
    for version in node.place.list("system/registry", None).await.unwrap() {
        node.place.delete(&version.path).await.unwrap();
    }
    for (path, bytes) in before {
        node.place.put(&path, bytes).await.unwrap();
    }

    let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
    assert_eq!(node.repository.clean_up().await.unwrap().files, 0);
    assert_eq!(world.keys().await, all);
    let lines = node.repository.catalogue(Duration::ZERO).await.unwrap();
    assert!(matches!(lines.line(&one).unwrap().state, State::Failed { .. }));
    assert!(node.check_one(&one).await.is_ok());
    // It can be deleted, but not what the one shares with it that the
    // catalogue does not know.
    node.delete("one").await.unwrap();
    node.repository.clean_up().await.unwrap();
    assert_eq!(world.keys().await, of_two);
    assert_eq!(node.check_one(&two).await, Ok(of_two));
}

/// Somebody empties the place of a repository and begins again. Whoever knew
/// what was there before must not go by that.
#[tokio::test]
async fn a_repository_that_was_begun_anew() {
    for is_told in [true, false] {
        let world = World::new(false);
        let (a, b) = (world.healthy(), world.node(&Faults::new(Fault::None, 0), Duration::ZERO));
        a.create("a", &["s1", "s22"]).await;
        for name in ["old1", "old2", "old3"] {
            a.make(name, &["a"]).await.unwrap();
        }
        assert_eq!(b.names().await.len(), 3);
        world.empty().await;
        let a = if is_told { world.healthy() } else { a };
        a.make("new", &["a"]).await.unwrap();
        b.repository.clean_up().await.unwrap();
        assert_eq!(a.check("cleaned up").await, world.keys().await);
        assert_eq!((b.names().await, a.names().await), (vec!["new".to_string()], vec!["new".to_string()]));
        // They go on with one catalogue.
        b.make("newer", &["a"]).await.unwrap();
        assert_eq!(a.names().await, ["new", "newer"]);
    }
}

/// One node stops at some request. Meanwhile others empty the place and begin
/// anew there, and the first one goes on when they have come to a request of
/// theirs. Returns whether there were such requests.
async fn with_new_beginning(what: usize, at: usize, making: usize) -> (bool, bool) {
    let about = format!("doing {what}, waiting at {at}, making at {making}");
    let world = World::new(false);
    let healthy = world.healthy();
    healthy.create("a", &["s1", "s22"]).await;
    for name in ["old1", "old2", "old3"] {
        healthy.make(name, &["a"]).await.unwrap();
    }
    let (of_slow, of_new) = (Faults::new(Fault::Wait, at), Faults::new(Fault::Wait, making));
    let (slow, anew) = (world.node(&of_slow, Duration::ZERO), world.node(&of_new, Duration::from_secs(600)));
    let mut doing = tokio::spawn(async move {
        // It fails if what it works on is gone.
        match what {
            0 => drop(slow.repository.clean_up().await),
            1 => drop(slow.delete("old1").await),
            2 => drop(slow.make("other", &["a"]).await),
            _ => drop(Registry::watchful(slow.place).purge(Duration::ZERO).await),
        }
    });
    tokio::select! {
        _ = &mut doing => return (false, false),
        () = of_slow.is_waiting() => {}
    }
    // Numbers of versions go by the time, and no real store has several of them
    // in a millisecond.
    tokio::time::sleep(Duration::from_millis(20)).await;
    world.empty().await;
    let mut snapshot = tokio::spawn(async move { anew.make("new", &["a"]).await });
    let (is_first, mut made) = tokio::select! {
        made = &mut snapshot => (true, Some(made.unwrap())),
        () = of_new.is_waiting() => (false, None),
    };
    of_slow.go_on();
    doing.await.unwrap();
    if !is_first {
        of_new.go_on();
        made = Some(snapshot.await.unwrap());
    }
    // Files that the slow one was writing at that moment may be in the way.
    let made = made.unwrap();
    assert!(made.is_ok() || !is_first || what == 2, "{about}: {made:?}");
    for node in [&healthy, &world.node(&Faults::new(Fault::None, 0), Duration::ZERO)] {
        let cleaned = node.repository.clean_up().await;
        if made.is_ok() {
            assert!(cleaned.is_ok(), "{about}: {cleaned:?}");
            assert!(node.names().await.contains(&"new".to_string()), "{about}");
            let found = node.check_one(&node.id_of("new").await).await;
            assert!(found.is_ok(), "{about}: {found:?}");
        }
    }
    (true, !is_first)
}

/// Whoever hears that a snapshot is made has it, whatever others remember. (The
/// old ones can turn up in the catalogue again, if the slow node was about to
/// write one and nobody had begun anew yet.)
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_may_be_begun_anew_at_any_moment() {
    for what in 0..4 {
        for at in 0.. {
            let (mut making, mut slow_waits) = (0, true);
            loop {
                // A third of all, others each time.
                let some = (making..making + 16).map(|n| 3 * n + at % 3);
                let some = some.map(|making| tokio::spawn(with_new_beginning(what, at, making)));
                let waited = futures::future::try_join_all(some).await.unwrap();
                slow_waits &= waited.iter().all(|(slow, _)| *slow);
                making += 16;
                if waited.iter().any(|(_, new)| !new) {
                    break;
                }
            }
            if !slow_waits {
                assert!(at > 2, "{at} requests are too few for {what}");
                break;
            }
        }
    }
}

/// Without a catalogue nobody knows what is complete.
#[tokio::test]
async fn files_without_a_catalogue_are_not_touched() {
    let world = World::new(false);
    world.healthy().create("a", &["s1"]).await;
    world.healthy().make("one", &["a"]).await.unwrap();
    let whole = world.keys().await;
    let catalogue = Storage::new(world.repository.clone(), "r", StorageOptions::default());
    let versions = catalogue.list("system/registry", None).await.unwrap();
    catalogue.delete_all(versions.into_iter().map(|version| version.path).collect()).await.unwrap();
    // Neither by who has seen it before nor by others.
    let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
    for _ in 0..2 {
        assert!(node.repository.clean_up().await.is_err());
        let refused = node.make("two", &["a"]).await.unwrap_err().to_string();
        assert!(refused.contains("catalogue"), "{refused}");
        assert_eq!(world.keys().await, whole);
    }
}

#[tokio::test]
async fn the_data_of_a_cluster_is_no_place_for_a_repository() {
    let store = Arc::new(InMemory::new());
    let at = |prefix: &str| Storage::new(store.clone(), prefix, StorageOptions::default());
    let cluster = Metastore::new(at("their/cluster"));
    let refused = async |prefix: &str| {
        let repository = Repository::new("repo", at(prefix), terms(Patience::default()));
        let begun = repository.begin("one").await.map(|_| ()).unwrap_err().to_string();
        let verified = repository.verify().await.unwrap_err().to_string();
        assert!(verified.contains("a cluster") && begun.contains("a cluster"), "{prefix}: {verified}");
        assert!(repository.clean_up().await.is_err(), "{prefix}");
    };
    // By nothing but an index, and by what it knows about itself.
    let config = IndexConfig { name: "logs".into(), ..IndexConfig::default() };
    cluster.create_index(config).await.unwrap();
    let before = at("").list("", None).await.unwrap().len();
    refused("their/cluster").await;
    refused("their").await;
    cluster.delete_index("logs").await.unwrap();
    cluster.purge("logs", Duration::ZERO).await.unwrap();
    cluster.secret().await.unwrap();
    refused("their/cluster").await;
    refused("").await;
    assert!(at("").list("", None).await.unwrap().len() <= before + 1);
    let beside = Repository::new("repo", at("their/snapshots"), terms(Patience::default()));
    beside.begin("one").await.map(|_| ()).unwrap();
}

/// Older versions let one be within another. Both go on, and leave each other
/// alone, but there can be no more of that.
#[tokio::test]
async fn repositories_within_each_other_from_before() {
    let dir = tempfile::tempdir().unwrap();
    let allowed = Allowed::new(&[dir.path().to_path_buf()], &[]).unwrap();
    let cluster = World::new(false).healthy();
    cluster.create("a", &["s1"]).await;
    let make = async |repository: &Repository, name| {
        let attempt = repository.begin(name).await?;
        let (indexes, around) = (vec!["a".to_string()], Surroundings::default());
        let order = Order { indexes, partial: false, synonyms: false, around };
        attempt.make(&cluster.cluster, &cluster.metastore, order, &Mutex::default()).await
    };
    let patience = || terms(Patience { dead_after: Duration::ZERO, ..Patience::default() });
    // The outermost is there first, or it would find the others.
    let places = [".", "snapshots", "indexes/x"];
    for location in places {
        let path = dir.path().join(location);
        std::fs::create_dir_all(&path).unwrap();
        // Not told of what is around it.
        let storage = Storage::in_folder(&path, dir.path(), StorageOptions::default()).unwrap();
        make(&Repository::new(location, storage, patience()), "one").await.unwrap();
    }
    let open = |location: &str| {
        let place = allowed.open_folder(location, &cluster.cluster).unwrap();
        Repository::new(location, place, patience())
    };
    for location in places {
        let repository = open(location);
        make(&repository, "two").await.unwrap();
        assert_eq!(repository.clean_up().await.unwrap().files, 0, "{location}");
        assert_eq!(repository.verify().await.is_ok(), location == ".", "{location}");
        for other in places.map(open) {
            for id in other.catalogue(Duration::ZERO).await.unwrap().complete() {
                let record = other.record(&id).await.unwrap();
                let kept = other.kept(&record.indexes[0], &id).await.unwrap();
                assert!(other.contents(&kept.files[0]).await.unwrap().is_some());
            }
        }
    }
    let refused = make(&open("new"), "one").await.map(|_| ()).unwrap_err().to_string();
    assert!(refused.contains("within another repository"), "{refused}");
}

/// A snapshot that says it is complete has all files, whatever has happened
/// to those of earlier ones.
#[tokio::test]
async fn files_that_got_lost_are_copied_again() {
    let world = World::new(false);
    let node = world.healthy();
    node.create("a", &["s1", "s22", "s333"]).await;
    node.put_synonyms("s", &["i, j"]).await;
    node.make("one", &["a"]).await.unwrap();
    let from = node.id_of("one").await;
    world.overwrite(&format!("files/{from}/s1"), None).await.unwrap();
    world.truncate(&format!("files/{from}/s22")).await;
    node.make("two", &["a"]).await.unwrap();
    let id = node.id_of("two").await;
    let record = node.repository.record(&id).await.unwrap();
    assert_eq!((record.indexes[0].files, record.indexes[0].new_files), (4, 3));
    node.delete("one").await.unwrap();
    assert_eq!(node.check("without the first").await, world.keys().await);
}

/// What is damaged can be deleted, and is in the way of nothing else.
#[tokio::test]
async fn a_damaged_snapshot_can_be_deleted() {
    for (what, is_newest) in
        [("snapshots", false), ("snapshots", true), ("indexes", false), ("indexes", true)]
    {
        let about = format!("{what}, newest: {is_newest}");
        let world = World::new(false);
        let node = world.healthy();
        node.create("a", &["s1", "s22"]).await;
        node.create("b", &["t1"]).await;
        node.make("one", &["a", "b"]).await.unwrap();
        node.add_split("a", "s333", true).await;
        node.make("two", &["a", "b"]).await.unwrap();
        node.add_split("b", "t22", true).await;
        node.make("three", &["a", "b"]).await.unwrap();
        let name = if is_newest { "three" } else { "two" };
        let id = node.id_of(name).await;
        for key in world.keys().await {
            if key.starts_with(what) && key.ends_with(&format!("/{id}.json")) {
                world.truncate(&key).await;
            }
        }
        // Nobody has read them when they were whole.
        let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
        let made = node.make("four", &["a", "b"]).await;
        assert!(made.is_ok(), "{about}: {made:?}");
        let deleted = node.delete("one").await;
        assert!(deleted.is_ok(), "{about}: {deleted:?}");
        let cleaned = node.repository.clean_up().await;
        assert!(cleaned.is_ok(), "{about}: {cleaned:?}");
        let deleted = node.delete(name).await;
        assert!(deleted.is_ok(), "{about}: {deleted:?}");
        node.repository.clean_up().await.unwrap();
        assert_eq!(node.check(&about).await, world.keys().await, "{about}");
        assert_eq!(node.names().await.len(), 2, "{about}");
        let lines = node.repository.catalogue(Duration::ZERO).await.unwrap();
        assert!(lines.to_delete().is_empty() && lines.line(&id).is_none(), "{about}");
    }
}

/// Somebody may repair it, so what it could need stays.
#[tokio::test]
async fn what_a_damaged_snapshot_needs_is_not_deleted() {
    let (cut, gone) = (true, false);
    for damage in [
        &[("snapshots", cut)][..],
        &[("snapshots", gone)],
        &[("indexes", cut)],
        &[("indexes", gone)],
        &[("snapshots", cut), ("indexes", gone)],
    ] {
        let about = format!("{damage:?}");
        let world = World::new(false);
        world.healthy().create("a", &["s1", "s22"]).await;
        world.healthy().make("one", &["a"]).await.unwrap();
        world.healthy().make("two", &["a"]).await.unwrap();
        let id = world.healthy().id_of("two").await;
        let mut whole = Vec::new();
        for key in world.keys().await.iter().filter(|key| key.ends_with(&format!("/{id}.json"))) {
            let Some((_, how)) = damage.iter().find(|(what, _)| key.starts_with(what)) else { continue };
            let before = match *how {
                true => world.truncate(key).await,
                false => world.overwrite(key, None).await.unwrap(),
            };
            whole.push((key.clone(), before));
        }
        let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
        node.delete("one").await.unwrap();
        node.repository.clean_up().await.unwrap();
        for (key, before) in whole {
            world.overwrite(&key, Some(before)).await;
        }
        let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
        node.check(&about).await;
        node.repository.clean_up().await.unwrap();
        assert_eq!(node.check(&about).await, world.keys().await, "{about}");
    }
}

/// Lists are read from the repository, where anybody may have written them.
#[tokio::test]
async fn a_list_leads_to_nothing_but_files_of_attempts() {
    let world = World::new(false);
    world.healthy().create("a", &["s1", "s22"]).await;
    world.healthy().make("one", &["a"]).await.unwrap();
    let list = world.keys().await.into_iter().find(|key| key.starts_with("indexes/")).unwrap();
    let mut kept: serde_json::Value =
        serde_json::from_slice(&world.overwrite(&list, Some(Bytes::new())).await.unwrap()).unwrap();
    kept["files"][0]["from"] = "backup".into();
    let theirs = format!("files/backup/{}", kept["files"][0]["id"].as_str().unwrap());
    world.overwrite(&list, Some(kept.to_string().into())).await;
    world.overwrite(&theirs, Some(Bytes::from_static(b"theirs"))).await;
    let node = world.node(&Faults::new(Fault::None, 0), Duration::ZERO);
    node.delete("one").await.unwrap();
    node.repository.clean_up().await.unwrap();
    assert_eq!(world.keys().await, BTreeSet::from([theirs]));
}

/// Deletes an index and makes a snapshot of it. The one that deletes waits
/// before a request of its own until the other has come to one, which waits
/// until the index is deleted. Returns whether there were such requests.
async fn with_deletion(deleting: usize, making: usize) -> (bool, bool) {
    let about = format!("deleting at {deleting}, making at {making}");
    let world = World::new(false);
    let healthy = world.healthy();
    healthy.create("a", &["s1"]).await;
    healthy.create("b", &["t1", "t22"]).await;
    healthy.delete_from("b", 1).await;
    let (of_deletion, of_snapshot) = (Faults::new(Fault::Wait, deleting), Faults::new(Fault::Wait, making));
    let (deletes, makes) =
        [&of_deletion, &of_snapshot].map(|faults| world.node(faults, Duration::from_secs(600))).into();
    let mut deletion = tokio::spawn(async move { deletes.metastore.delete_index("b").await });
    let deletion_waits = tokio::select! {
        done = &mut deletion => return (done.unwrap().is_err(), false),
        () = of_deletion.is_waiting() => true,
    };
    let mut snapshot = tokio::spawn(async move { makes.make("one", &["a", "b"]).await });
    let (snapshot_waits, mut made) = tokio::select! {
        made = &mut snapshot => (false, Some(made.unwrap())),
        () = of_snapshot.is_waiting() => (true, None),
    };
    of_deletion.go_on();
    match deletion.await.unwrap() {
        Ok(()) => assert!(healthy.metastore.refresh("b").await.is_err(), "{about}"),
        Err(refused) => assert!(refused.to_string().contains("snapshot"), "{about}: {refused}"),
    }
    if snapshot_waits {
        of_snapshot.go_on();
        made = Some(snapshot.await.unwrap());
    }
    let made = made.unwrap();
    assert!(made.is_ok(), "{about}: {made:?}");
    healthy.check(&about).await;
    (deletion_waits, snapshot_waits)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_may_be_deleted_at_any_moment() {
    let mut deleting = 0;
    loop {
        let (mut making, mut deletion_waits) = (0, true);
        loop {
            let some = (making..making + 16).map(|making| tokio::spawn(with_deletion(deleting, making)));
            let waited = futures::future::try_join_all(some).await.unwrap();
            deletion_waits &= waited.iter().all(|(deletion, _)| *deletion);
            making += 16;
            if waited.iter().any(|(_, snapshot)| !snapshot) {
                break;
            }
        }
        if !deletion_waits {
            break;
        }
        assert!(making > 20, "{making} requests are too few for a snapshot");
        deleting += 1;
    }
    assert!(deleting > 6, "{deleting} requests are too few for a deletion");
}

/// A pin that is on its way when a snapshot is stopped arrives all the same.
/// That is waited for: the node may stop as well right after.
#[tokio::test(flavor = "multi_thread")]
async fn who_is_stopped_holds_nothing() {
    let world = World::new(false);
    let healthy = world.healthy();
    let every: Vec<String> = (0..40).map(|n| format!("i{n}")).collect();
    for index in &every {
        healthy.create(index, &["s1"]).await;
    }
    let lateness = Duration::from_millis(20);
    for round in 0..8 {
        let faults = Faults::late(lateness);
        let node = Arc::new(world.node(&faults, Duration::from_secs(600)));
        let (making, name) = (node.clone(), format!("s{round}"));
        let own = every.clone();
        let making = tokio::spawn(async move {
            let own: Vec<&str> = own.iter().map(String::as_str).collect();
            making.make(&name, &own).await
        });
        let id = loop {
            let catalogue = healthy.repository.catalogue(Duration::ZERO).await.unwrap();
            if let Some((id, _)) = catalogue.running().next() {
                break id.clone();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        tokio::time::sleep(Duration::from_millis(5 * round)).await;
        node.repository.stop(&id, "enough");
        // It may have been faster.
        let _ = making.await.unwrap();
        let requests = faults.count();
        tokio::time::sleep(2 * lateness).await;
        assert_eq!(faults.count(), requests, "in round {round}");
        let held = healthy.metastore.check_not_copied(&every).await;
        assert!(held.is_ok(), "in round {round}: {held:?}");
        healthy.delete(&format!("s{round}")).await.unwrap();
    }
}

/// A listing does not show what was not finished in a folder.
#[tokio::test]
async fn half_written_files_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let place = || Storage::in_folder(dir.path(), dir.path(), StorageOptions::default()).unwrap();
    let cluster = World::new(false).healthy();
    cluster.create("a", &["s1"]).await;
    let node = |dead_after| {
        let patience = Patience { dead_after, ..Patience::default() };
        Repository::new("repo", place(), terms(patience))
    };
    let (young, old) = (node(Duration::from_secs(600)), node(Duration::ZERO));
    let make = async |repository: &Repository, name| {
        let attempt = repository.begin(name).await?;
        let (indexes, around) = (vec!["a".to_string()], Surroundings::default());
        let order = Order { indexes, partial: false, synonyms: false, around };
        attempt.make(&cluster.cluster, &cluster.metastore, order, &Mutex::default()).await
    };
    make(&young, "one").await.unwrap();
    let id = young.catalogue(Duration::ZERO).await.unwrap().complete().remove(0);
    let half = |key: String| {
        let path = dir.path().join(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "half").unwrap();
        path
    };
    // Of somebody who was killed, and that nobody has a line for any more; of
    // one that has been completed since; and of somebody else.
    let gone = Id::new();
    let left =
        [format!("files/{gone}/{gone}#1"), format!("snapshots/{gone}.json#2"), format!("files/{id}/s1#1")];
    let left = left.map(half);
    let foreign = half("files/2026/dump#1".into());
    assert_eq!(young.clean_up().await.unwrap().files, 0);
    let cleared = old.clean_up().await.unwrap();
    assert_eq!((cleared.files, cleared.bytes), (3, 12));
    assert!(left.iter().all(|path| !path.exists()) && foreign.exists());
    assert!(!dir.path().join(format!("files/{gone}")).exists());
    // Whoever deletes a snapshot takes them away, too.
    let left = half(format!("files/{id}/s1#1"));
    young.delete(&[id]).await.unwrap();
    assert!(!left.exists() && foreign.exists());
}

/// What a merge or an update replaces is removed after a while, but not under
/// the hands of somebody who copies it.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_replaced_meanwhile_is_still_copied() {
    let world = World::new(false);
    let healthy = world.healthy();
    let ids: Vec<String> = (0..60).map(|n| format!("s{n}")).collect();
    healthy.create("a", &ids.iter().map(String::as_str).collect::<Vec<_>>()).await;
    healthy.delete_from("a", 1).await;
    let slow = world.node(&Faults::slow(Duration::from_millis(40), 1), Duration::from_secs(600));
    let making = tokio::spawn(async move { slow.make("one", &["a"]).await });
    while !healthy.metastore.is_held("a").await.unwrap() {
        assert!(!making.is_finished(), "an index is not held while it is copied");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let replace_all = |m: &mut Manifest| {
        let retired = |id: &String| RetiredSplit { id: id.clone(), retired_at_ms: 1 };
        m.retired_deletes.extend(m.splits.iter().flat_map(|split| split.lists()).map(retired));
        m.retired.extend(m.splits.iter().map(|split| retired(&split.id)));
        m.splits.clear();
        Ok(())
    };
    healthy.metastore.commit("a", replace_all).await.unwrap();
    let collect = || collect_garbage(&healthy.cluster, &healthy.metastore, "a", Duration::ZERO);
    assert_eq!(collect().await.unwrap(), 0);
    assert!(!making.is_finished(), "this was to be tried in the middle");
    let refused = healthy.metastore.delete_index("a").await.unwrap_err().to_string();
    assert!(refused.contains("snapshot"), "{refused}");
    making.await.unwrap().unwrap();
    healthy.check("with all replaced").await;
    // Nobody holds them any more.
    assert_eq!(collect().await.unwrap(), 61);
    healthy.metastore.delete_index("a").await.unwrap();
    healthy.check("without the index").await;
}
