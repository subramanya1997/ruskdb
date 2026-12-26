//! Snapshots on stores that stop, lose answers or are slow, and with many at
//! work at once. Whatever happens, what is called complete is all there.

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
use ruskdb_ingest::collect_garbage;
use ruskdb_metastore::synonyms::rules_key;
use ruskdb_metastore::{Manifest, RetiredSplit, split_key};
use ruskdb_snapshots::{Order, Patience, Repository, State, Surroundings, Terms};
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
    let needed = after.check(&about).await;
    let there = world.keys().await;
    assert_eq!(there, needed, "{about}");
    // Nothing more to be done.
    let nothing = after.repository.clean_up().await.unwrap();
    assert_eq!(nothing, Default::default(), "{about}");
    // Whoever has been taken for dead cannot come back.
    for name in after.names().await {
        after.delete(&name).await.unwrap();
    }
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
    let node = world.node(&Faults::late_signs(lateness), Duration::from_secs(600));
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
    let needed = last.check(&format!("seed {seed}, in the end")).await;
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
    let left = storage.list("", None).await.unwrap();
    let left: Vec<&str> = left.iter().map(|object| object.path.as_str()).collect();
    assert_eq!(left, ["clock"]);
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
