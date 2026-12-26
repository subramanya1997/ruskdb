//! Deleting, updating and reading single documents by `_id`.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use common::{assert_holds, doc, merge, model, write};
use ruskdb_common::Error;
use ruskdb_ingest::{Action, DocInput, ItemResult, MergePolicy, Outcome, Scripted, Update, Upsert};
use ruskdb_script::Asked;
use ruskdb_storage::{Storage, StorageOptions};
use ruskdb_testkit::{TestCluster, logs_config};
use serde_json::{Value, json};

/// The JSON of [`doc`], without its id.
fn body(id: &str, status: i64) -> String {
    let mut doc = doc(id, status);
    doc.as_object_mut().unwrap().remove("_id");
    doc.to_string()
}

fn input(id: &str, raw: impl Into<String>, action: Action) -> DocInput {
    DocInput { id: Some(id.into()), raw: raw.into(), action, ..Default::default() }
}

fn delete(id: &str) -> DocInput {
    input(id, "", Action::Delete)
}

/// Turns the document into [`doc`] of another status.
fn update(id: &str, status: i64, upsert: Upsert) -> DocInput {
    input(id, body(id, status), Action::Update(Update { upsert, ..Default::default() }.into()))
}

fn patch(id: &str, changes: Value, update: Update) -> DocInput {
    input(id, changes.to_string(), Action::Update(update.into()))
}

async fn run(cluster: &TestCluster, inputs: Vec<DocInput>) -> Vec<ItemResult> {
    cluster.ingest.write("logs", inputs).await.unwrap()
}

/// Empty if there is none.
fn error_of(item: &ItemResult) -> String {
    item.error.as_ref().map(ToString::to_string).unwrap_or_default()
}

fn outcomes(items: &[ItemResult]) -> Vec<Outcome> {
    items.iter().map(|item| item.outcome).collect()
}

async fn read(cluster: &TestCluster, id: &str) -> Option<Value> {
    let found = cluster.search.documents("logs", vec![id.into()], Some(None), Duration::ZERO).await.unwrap();
    found.get(id).map(|hit| serde_json::from_str(hit.source.as_ref().unwrap().get()).unwrap())
}

async fn version(cluster: &TestCluster) -> u64 {
    cluster.metastore.refresh("logs").await.unwrap().version
}

struct Random(u64);

impl Random {
    fn below(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_removes_the_document_everywhere() {
    use Outcome::{Created, Deleted, Missing};
    let a = TestCluster::new();
    let b = TestCluster::on(a.storage.clone(), |_| {});
    a.create_index(logs_config("logs")).await;
    write(&a, &[doc("a", 1), doc("b", 2), doc("c", 3)]).await;
    write(&b, &[doc("d", 4), doc("e", 5)]).await;
    let items = run(&b, vec![delete("a"), delete("x"), delete("d"), delete("a")]).await;
    assert_eq!(outcomes(&items), [Deleted, Missing, Deleted, Missing]);
    assert!(items.iter().all(|item| item.error.is_none()), "{items:?}");
    for (name, node) in [("a", &a), ("b", &b)] {
        assert_holds(node, &model(&[("b", 2), ("c", 3), ("e", 5)]), name).await;
        assert_eq!(read(node, "a").await, None);
    }
    // No split was written for it.
    assert_eq!(a.num_splits("logs").await, 2);
    // A deleted id is free again.
    let items = run(&a, vec![input("a", body("a", 10), Action::Create)]).await;
    assert_eq!(outcomes(&items), [Created]);
    assert_holds(&b, &model(&[("a", 10), ("b", 2), ("c", 3), ("e", 5)]), "created again").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_every_document_leaves_no_files() {
    let cluster = TestCluster::with(Default::default(), |c| c.compaction = Some(MergePolicy::default()));
    cluster.create_index(logs_config("logs")).await;
    write(&cluster, &[doc("a", 1), doc("b", 2)]).await;
    run(&cluster, vec![delete("a")]).await;
    run(&cluster, vec![delete("b")]).await;
    assert_holds(&cluster, &model(&[]), "empty").await;
    assert_eq!(cluster.num_splits("logs").await, 0);
    cluster.ingest.compact("logs").await.unwrap();
    for folder in ["indexes/logs/splits", "indexes/logs/deletes"] {
        let left = cluster.storage.list(folder, None).await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }
    write(&cluster, &[doc("a", 3)]).await;
    assert_holds(&cluster, &model(&[("a", 3)]), "after all").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_changes_nothing_writes_nothing() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    write(&cluster, &[doc("a", 1)]).await;
    let before = version(&cluster).await;
    let same = patch("a", json!({ "status": 1 }), Update::default());
    let items =
        run(&cluster, vec![delete("x"), same.clone(), update("y", 1, Upsert::No), same.clone()]).await;
    use Outcome::{Missing, Unchanged};
    assert_eq!(outcomes(&items), [Missing, Unchanged, Missing, Unchanged]);
    assert_eq!(error_of(&items[2]), "[y]: document missing");
    assert_eq!(version(&cluster).await, before);
    assert_eq!(cluster.storage.list("indexes/logs/splits", None).await.unwrap().len(), 1);
    // Unless that is asked for.
    let insisting = Update { detect_noop: false, ..Default::default() };
    let items = run(&cluster, vec![patch("a", json!({ "status": 1 }), insisting)]).await;
    assert_eq!(outcomes(&items), [Outcome::Updated]);
    assert!(version(&cluster).await > before);
    assert_holds(&cluster, &model(&[("a", 1)]), "rewritten").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_change_only_what_they_name() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let source = r#"{"big":123456789012345678901234567890,"o":{"x":1,"y":[1,2]},"status":1}"#;
    run(&cluster, vec![input("a", source, Action::Index)]).await;
    let wanted = || Update { return_source: true, ..Default::default() };
    let items = run(&cluster, vec![patch("a", json!({ "status": 2, "o": { "y": [3] } }), wanted())]).await;
    assert_eq!(outcomes(&items), [Outcome::Updated]);
    let expected = r#"{"big":123456789012345678901234567890,"o":{"x":1,"y":[3]},"status":2}"#;
    assert_eq!(items[0].source.as_deref(), Some(expected));
    let found = cluster.search.documents("logs", vec!["a".into()], Some(None), Duration::ZERO).await.unwrap();
    assert_eq!(found["a"].source.as_ref().unwrap().get(), expected);
    let term = async |status: i64| {
        cluster.search_ids("logs", json!({ "query": { "term": { "status": status } } })).await
    };
    assert_eq!((term(1).await.len(), term(2).await), (0, vec!["a".to_string()]));

    // What does not fit the mapping leaves the document as it is.
    let items = run(&cluster, vec![patch("a", json!({ "status": "many" }), wanted())]).await;
    assert_eq!(outcomes(&items), [Outcome::Invalid]);
    assert!(error_of(&items[0]).contains("status"), "{items:?}");
    let items = run(&cluster, vec![input("a", "[1]", Action::Update(wanted().into()))]).await;
    assert_eq!(outcomes(&items), [Outcome::Invalid]);
    // Only a new document can do without an id.
    let nameless = DocInput { action: Action::Delete, ..Default::default() };
    assert_eq!(outcomes(&run(&cluster, vec![nameless]).await), [Outcome::Invalid]);
    assert_eq!(term(2).await, ["a"]);

    // Without a document, there is one to start from, or the changes.
    let upsert = |upsert| Update { upsert, ..wanted() };
    let changes = json!({ "status": 7 });
    let started = Upsert::Document(r#"{"status":5,"level":"new"}"#.into());
    let broken = Upsert::Document(r#"{"status":"none"}"#.into());
    let items = run(
        &cluster,
        vec![
            patch("b", changes.clone(), upsert(started.clone())),
            patch("b", changes.clone(), upsert(started)),
            patch("c", changes.clone(), upsert(Upsert::Changes)),
            patch("d", changes, upsert(broken)),
        ],
    )
    .await;
    use Outcome::{Created, Invalid, Updated};
    assert_eq!(outcomes(&items), [Created, Updated, Created, Invalid]);
    let sources: Vec<Option<&str>> = items.iter().map(|item| item.source.as_deref()).collect();
    let expected = [
        Some(r#"{"status":5,"level":"new"}"#),
        Some(r#"{"status":7,"level":"new"}"#),
        Some(r#"{"status":7}"#),
        None,
    ];
    assert_eq!(sources, expected);
    assert_eq!(read(&cluster, "b").await, Some(json!({ "status": 7, "level": "new" })));
    assert_eq!(read(&cluster, "d").await, None);
}

/// An update by a script, run also on `upsert` if there is any.
fn by_script(id: &str, source: &str, upsert: Upsert) -> DocInput {
    let script = json!({ "source": source, "params": { "by": 5 } });
    let script = Scripted { script: Asked::read(&script).unwrap(), stored: Arc::default(), on_insert: true };
    let update = Update { script: Some(script), upsert, return_source: true, ..Default::default() };
    input(id, "", Action::Update(update.into()))
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_decide_what_becomes_of_a_document() {
    use Outcome::{Created, Declined, Deleted, Invalid, Missing, Unchanged, Updated};
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    run(&cluster, vec![input("a", r#"{"status":1,"level":"x"}"#, Action::Index)]).await;
    let fresh = || Upsert::Document(r#"{"status":0}"#.into());
    let add = "ctx._source.status += params.by";
    let items = run(
        &cluster,
        vec![
            by_script("a", add, Upsert::No),
            by_script("a", "ctx._source.level = ctx._version + ctx._id + ctx._index + ctx.op", Upsert::No),
            by_script("a", "ctx._source.status = 100; ctx.op = 'noop'", Upsert::No),
            by_script("a", "ctx._source.status = 'many'", Upsert::No),
            by_script("a", "ctx._source.status.nothing()", Upsert::No),
            by_script("b", add, Upsert::No),
            by_script("b", add, fresh()),
            by_script("b", "ctx._source.status = 7; ctx.op = 'create'", fresh()),
            by_script("b", "ctx.op = 'delete'", fresh()),
            by_script("b", "ctx.op = 'noop'", fresh()),
        ],
    )
    .await;
    // Creating what is there already comes to nothing.
    let expected =
        [Updated, Updated, Unchanged, Invalid, Invalid, Missing, Created, Unchanged, Deleted, Declined];
    assert_eq!(outcomes(&items), expected);
    let sources: Vec<Option<&str>> = items.iter().map(|item| item.source.as_deref()).collect();
    let left = Some(r#"{"status":6,"level":"2alogsindex"}"#);
    let expected =
        [Some(r#"{"status":6,"level":"x"}"#), left, left, None, None, None, Some(r#"{"status":5}"#)];
    assert_eq!(sources[..7], expected);
    assert!(error_of(&items[4]).starts_with("failed to execute script"), "{items:?}");
    assert_eq!(read(&cluster, "a").await, Some(json!({ "status": 6, "level": "2alogsindex" })));
    assert_eq!(read(&cluster, "b").await, None);

    // One after the other, whoever asks for them.
    let updates =
        (0..20).map(|_| run(&cluster, vec![by_script("c", add, fresh()), by_script("a", add, fresh())]));
    futures::future::join_all(updates).await;
    let status = async |id| read(&cluster, id).await.unwrap()["status"].clone();
    assert_eq!((status("a").await, status("c").await), (json!(106), json!(100)));
}

/// The kinds of operations, in the state of a map before and after.
fn step(kind: usize, id: &str, status: i64, now: &mut Option<i64>) -> (DocInput, Outcome) {
    use Outcome::{Created, Deleted, Exists, Missing, Unchanged, Updated};
    let written = if now.is_some() { Updated } else { Created };
    let (input, outcome) = match kind {
        0 => (input(id, body(id, status), Action::Index), written),
        1 => (input(id, body(id, status), Action::Create), if now.is_some() { Exists } else { Created }),
        2 => (delete(id), if now.is_some() { Deleted } else { Missing }),
        3 => (update(id, status, Upsert::No), if now.is_some() { Updated } else { Missing }),
        4 => (update(id, status, Upsert::Changes), written),
        // Says what is there already, if anything is.
        _ => {
            let same = now.unwrap_or(status);
            (update(id, same, Upsert::No), if now.is_some() { Unchanged } else { Missing })
        }
    };
    match outcome {
        Created | Updated => *now = Some(status),
        Deleted => *now = None,
        _ => {}
    }
    (input, outcome)
}
const KINDS: usize = 6;

/// Every sequence of up to three operations on one id in one batch, with and
/// without a document to begin with.
#[tokio::test(flavor = "multi_thread")]
async fn operations_on_one_id_in_one_batch_happen_in_order() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let mut sequences: Vec<Vec<usize>> = vec![Vec::new()];
    for length in 0..3 {
        let longer: Vec<Vec<usize>> = sequences
            .iter()
            .filter(|s| s.len() == length)
            .flat_map(|s| (0..KINDS).map(move |kind| [s.as_slice(), &[kind]].concat()))
            .collect();
        sequences.extend(longer);
    }
    let mut state: Vec<(String, Vec<usize>, Option<i64>)> = Vec::new();
    let mut status = 0;
    let mut next = || {
        status += 1;
        status
    };
    let mut there = Vec::new();
    for (number, sequence) in sequences.iter().enumerate() {
        state.push((format!("new{number}"), sequence.clone(), None));
        let (id, status) = (format!("old{number}"), next());
        there.push(doc(&id, status));
        state.push((id, sequence.clone(), Some(status)));
    }
    for docs in there.chunks(100) {
        write(&cluster, docs).await;
    }
    let (mut inputs, mut expected) = (Vec::new(), Vec::new());
    for place in 0..3 {
        for (id, sequence, now) in state.iter_mut().filter(|(_, sequence, _)| place < sequence.len()) {
            let (input, outcome) = step(sequence[place], id, next(), now);
            expected.push((format!("{id} {sequence:?} {place}"), outcome));
            inputs.push(input);
        }
    }
    let items = run(&cluster, inputs).await;
    for (item, (what, outcome)) in items.iter().zip(expected) {
        assert_eq!(item.outcome, outcome, "{what}: {:?}", item.error);
    }
    let left = state.into_iter().filter_map(|(id, _, now)| Some((id, now?))).collect();
    assert_holds(&cluster, &left, "all sequences").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_deleted_or_updated_during_a_merge_stay_so() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    for batch in 0..3 {
        let docs: Vec<Value> =
            (0..10).map(|i| doc(&format!("d{}", batch * 10 + i), batch * 10 + i)).collect();
        write(&cluster, &docs).await;
    }
    run(&cluster, vec![delete("d5")]).await;
    let inputs = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    run(&cluster, vec![delete("d0"), delete("d6"), delete("d29"), update("d15", 1000, Upsert::No)]).await;
    merge(&cluster, &inputs).await.unwrap();
    let mut expected: BTreeMap<String, i64> = (0..30).map(|i| (format!("d{i}"), i)).collect();
    ["d0", "d5", "d6", "d29"].iter().for_each(|id| _ = expected.remove(*id));
    expected.insert("d15".into(), 1000);
    assert_holds(&cluster, &expected, "after the merge").await;
    // The merge moved it.
    let items = run(&cluster, vec![update("d1", 1001, Upsert::No), delete("d15")]).await;
    assert_eq!(outcomes(&items), [Outcome::Updated, Outcome::Deleted]);
    expected.insert("d1".into(), 1001);
    expected.remove("d15");
    assert_holds(&cluster, &expected, "after another").await;
}

/// Writers on two nodes each change a field of their own in the same few
/// documents, while merges keep moving those. Every change must survive.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_updates_of_one_document_lose_nothing() {
    let policy = MergePolicy { merge_factor: 2, max_merge_factor: 3, ..MergePolicy::default() };
    let configure = |c: &mut ruskdb_ingest::IngestConfig| {
        c.compaction = Some(policy.clone());
        c.retired_grace = Duration::from_secs(60);
    };
    let a = Arc::new(TestCluster::with(Default::default(), configure));
    let b = Arc::new(TestCluster::on(a.storage.clone(), configure));
    a.create_index(logs_config("logs")).await;
    let ids = ["x", "y", "z"];
    let writers: Vec<_> = (0..8)
        .map(|writer| {
            let node = if writer % 2 == 0 { a.clone() } else { b.clone() };
            tokio::spawn(async move {
                for round in 0..10 {
                    let update =
                        || Update { upsert: Upsert::Changes, return_source: true, ..Default::default() };
                    let changes = json!({ format!("w{writer}"): round, "status": round });
                    let inputs = ids.iter().map(|id| patch(id, changes.clone(), update())).collect();
                    for item in run(&node, inputs).await {
                        assert!(matches!(item.outcome, Outcome::Created | Outcome::Updated), "{item:?}");
                        let source: Value = serde_json::from_str(&item.source.unwrap()).unwrap();
                        assert_eq!(source[format!("w{writer}")], round);
                    }
                }
            })
        })
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let merging = {
        let (node, stop) = (b.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(Relaxed) {
                let _ = node.ingest.force_merge("logs").await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    for writer in writers {
        writer.await.unwrap();
    }
    stop.store(true, Relaxed);
    merging.await.unwrap();
    for node in [&a, &b] {
        assert_eq!(node.search.count("logs", None).await.unwrap(), 3);
        for id in ids {
            let source = read(node, id).await.unwrap();
            assert!((0..8).all(|writer| source[format!("w{writer}")] == 9), "{id}: {source}");
        }
    }
}

/// One document handed from one owner to the next: only one of several
/// deletions of it, and one of several creations, may succeed.
#[tokio::test(flavor = "multi_thread")]
async fn one_of_many_deletions_wins() {
    let a = Arc::new(TestCluster::new());
    let b = Arc::new(TestCluster::on(a.storage.clone(), |_| {}));
    a.create_index(logs_config("logs")).await;
    for round in 0..10 {
        for (action, won) in [(Action::Create, Outcome::Created), (Action::Delete, Outcome::Deleted)] {
            let tasks = (0..6).map(|i| {
                let (node, action) = (if i % 2 == 0 { a.clone() } else { b.clone() }, action.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(i * 7)).await;
                    run(&node, vec![input("token", body("token", round), action)]).await[0].outcome
                })
            });
            let outcomes = futures::future::join_all(tasks).await;
            let winners = outcomes.iter().filter(|outcome| *outcome.as_ref().unwrap() == won).count();
            assert_eq!(winners, 1, "round {round}: {outcomes:?}");
        }
    }
    assert_holds(&a, &model(&[]), "handed around").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_crosses_over_to_a_recreated_index() {
    let a = TestCluster::new();
    let b = TestCluster::on(a.storage.clone(), |_| {});
    a.create_index(logs_config("logs")).await;
    write(&a, &[doc("x", 1), doc("y", 1)]).await;
    // Now `b` knows the index and where its documents are.
    run(&b, vec![update("x", 2, Upsert::No), delete("y")]).await;
    a.metastore.delete_index("logs").await.unwrap();
    a.create_index(logs_config("logs")).await;
    write(&a, &[doc("y", 3)]).await;
    let items = run(&b, vec![update("x", 4, Upsert::No), delete("y"), delete("x")]).await;
    assert_eq!(outcomes(&items), [Outcome::Missing, Outcome::Deleted, Outcome::Missing]);
    assert_holds(&a, &model(&[]), "recreated").await;
    // Without an index there is nothing to delete from.
    a.metastore.delete_index("logs").await.unwrap();
    for operation in [delete("y"), update("y", 1, Upsert::Changes)] {
        let gone = b.ingest.write("logs", vec![operation]).await;
        assert!(matches!(gone, Err(Error::NotFound(_))), "{gone:?}");
    }
    let gone = b.search.documents("logs", vec!["y".into()], Some(None), Duration::ZERO).await;
    assert!(matches!(gone, Err(Error::NotFound(_))), "{gone:?}");
}

/// The index is deleted and created again under two nodes that keep writing
/// to it. Whatever happens to those writes, no id ends up with two
/// documents, and nothing is acknowledged and then missing from an index
/// that was there all the time.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_recreated_under_writers_stays_consistent() {
    let a = Arc::new(TestCluster::new());
    let b = Arc::new(TestCluster::on(a.storage.clone(), |_| {}));
    a.create_index(logs_config("logs")).await;
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..4u64)
        .map(|writer| {
            let node = if writer % 2 == 0 { a.clone() } else { b.clone() };
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ writer);
                while !stop.load(Relaxed) {
                    let inputs = (0..4).map(|_| {
                        let id = format!("k{}", random.below(6));
                        step(random.below(KINDS as u64) as usize, &id, random.below(100) as i64, &mut None).0
                    });
                    match node.ingest.write("logs", inputs.collect()).await {
                        Ok(_) | Err(Error::NotFound(_) | Error::Unavailable(_)) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
            })
        })
        .collect();
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Not yet, for a node that still remembers it as deleted.
        while b.metastore.delete_index("logs").await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
        a.create_index(logs_config("logs")).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop.store(true, Relaxed);
    for writer in writers {
        writer.await.unwrap();
    }
    for node in [&a, &b] {
        let mut ids = node.search_ids("logs", json!({ "size": 100 })).await;
        ids.sort();
        let all = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), all, "{ids:?}");
        assert_eq!(node.search.count("logs", None).await.unwrap(), all as u64);
    }
    // All of it can be deleted, so all of it was in reach.
    run(&b, (0..6).map(|i| delete(&format!("k{i}"))).collect()).await;
    assert_holds(&a, &model(&[]), "cleared").await;
}

/// Random batches of every kind of operation from two nodes, with merges
/// running all the time, compared with a plain map: outcomes, the documents
/// read by id, and everything the index says about them.
#[tokio::test(flavor = "multi_thread")]
async fn random_operations_match_a_map() {
    let policy = MergePolicy { merge_factor: 3, max_merge_factor: 4, ..MergePolicy::default() };
    let a = Arc::new(TestCluster::with(Default::default(), |c| c.compaction = Some(policy.clone())));
    let b = Arc::new(TestCluster::on(a.storage.clone(), |c| c.compaction = Some(policy)));
    a.create_index(logs_config("logs")).await;
    let stop = Arc::new(AtomicBool::new(false));
    let merging = {
        let (node, stop) = (a.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(Relaxed) {
                node.ingest.force_merge("logs").await.unwrap();
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        })
    };
    let mut expected: BTreeMap<String, i64> = BTreeMap::new();
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    let mut status = 0;
    for round in 0..40 {
        let node = if random.below(2) == 0 { &a } else { &b };
        let (mut inputs, mut wanted) = (Vec::new(), Vec::new());
        for _ in 0..=random.below(12) {
            status += 1;
            let id = format!("k{}", random.below(40));
            let mut now = expected.get(&id).copied();
            let (input, outcome) = step(random.below(KINDS as u64) as usize, &id, status, &mut now);
            match now {
                Some(status) => expected.insert(id.clone(), status),
                None => expected.remove(&id),
            };
            inputs.push(input);
            wanted.push((id, outcome));
        }
        for (item, (id, outcome)) in run(node, inputs).await.iter().zip(wanted) {
            assert_eq!(item.outcome, outcome, "round {round}: {id}: {:?}", item.error);
        }
        let ids: Vec<String> = (0..40).map(|i| format!("k{i}")).collect();
        for (name, node) in [("a", &a), ("b", &b)] {
            let found = node.search.documents("logs", ids.clone(), Some(None), Duration::ZERO).await.unwrap();
            for id in &ids {
                let source = found.get(id).map(|hit| hit.source.as_ref().unwrap().get());
                let source: Option<Value> = source.map(|source| serde_json::from_str(source).unwrap());
                let wanted = expected.get(id).map(|status| serde_json::from_str(&body(id, *status)).unwrap());
                assert_eq!(source, wanted, "round {round}, node {name}: {id}");
            }
            if round % 10 == 9 {
                assert_holds(node, &expected, &format!("round {round}, node {name}")).await;
            }
        }
    }
    stop.store(true, Relaxed);
    merging.await.unwrap();
    // A merge of the other node may still replace splits this one is about
    // to merge, which then leaves what that made of them.
    let mut left = (0, 0);
    for _ in 0..50 {
        a.ingest.force_merge("logs").await.unwrap();
        let manifest = a.metastore.refresh("logs").await.unwrap();
        left = (manifest.splits.len(), manifest.num_deleted());
        if left == (1, 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(left, (1, 0));
    assert_holds(&b, &expected, "merged at the end").await;
}

/// Deletions alone make a split worth rewriting, without anything written.
#[tokio::test(flavor = "multi_thread")]
async fn mostly_deleted_splits_are_rewritten() {
    let cluster = TestCluster::with(Default::default(), |c| c.compaction = Some(MergePolicy::default()));
    cluster.create_index(logs_config("logs")).await;
    let docs: Vec<Value> = (0..10).map(|i| doc(&format!("d{i}"), i)).collect();
    write(&cluster, &docs).await;
    run(&cluster, (0..8).map(|i| delete(&format!("d{i}"))).collect()).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while cluster.metastore.refresh("logs").await.unwrap().num_deleted() > 0 {
        assert!(std::time::Instant::now() < deadline, "never rewritten");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_holds(&cluster, &model(&[("d8", 8), ("d9", 9)]), "rewritten").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_is_reported_for_what_failed() {
    let dir = tempfile::tempdir().unwrap();
    let uri = format!("file://{}", dir.path().display());
    let storage = Storage::from_uri(&uri, Default::default()).unwrap();
    let cluster = TestCluster::on(storage, |_| {});
    cluster.create_index(logs_config("logs")).await;
    write(&cluster, &[doc("a", 1), doc("b", 2)]).await;
    // A file where the folder of deletion lists should go.
    let blocked = dir.path().join("indexes/logs/deletes");
    std::fs::write(&blocked, b"in the way").unwrap();
    for operation in [delete("a"), update("a", 3, Upsert::No)] {
        let failed = cluster.ingest.write("logs", vec![operation]).await;
        assert!(matches!(failed, Err(Error::Storage(_))), "{failed:?}");
    }
    // What comes with an update is committed with it, and fails with it.
    let new = || input("c", body("c", 4), Action::Index);
    let failed = cluster.ingest.write("logs", vec![update("a", 3, Upsert::No), new()]).await;
    assert!(matches!(failed, Err(Error::Storage(_))), "{failed:?}");
    assert_holds(&cluster, &model(&[("a", 1), ("b", 2)]), "after all have failed").await;
    // New documents delete nothing, so those of other requests get through.
    let updating = cluster.ingest.write("logs", vec![update("a", 3, Upsert::No)]);
    let (failed, items) = tokio::join!(updating, run(&cluster, vec![new()]));
    assert!(matches!(failed, Err(Error::Storage(_))), "{failed:?}");
    assert_eq!(outcomes(&items), [Outcome::Created]);
    assert_holds(&cluster, &model(&[("a", 1), ("b", 2), ("c", 4)]), "after the failure").await;
    std::fs::remove_file(&blocked).unwrap();
    run(&cluster, vec![update("a", 3, Upsert::No), delete("b")]).await;
    assert_holds(&cluster, &model(&[("a", 3), ("c", 4)]), "after the repair").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_sees_what_other_nodes_have_acknowledged() {
    let a = TestCluster::new();
    let b = TestCluster::on(a.storage.clone(), |_| {});
    a.create_index(logs_config("logs")).await;
    write(&a, &[doc("a", 1)]).await;
    assert_eq!(read(&b, "a").await.unwrap()["status"], 1);
    write(&a, &[doc("a", 2)]).await;
    assert_eq!(read(&b, "a").await.unwrap()["status"], 2);
    let ids = || vec!["b".to_string(), "a".to_string()];
    let found = b.search.documents("logs", ids(), None, Duration::from_secs(60)).await.unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["a"]);
    assert!(found["a"].source.is_none());
    let none = b.search.documents("logs", Vec::new(), None, Duration::ZERO).await.unwrap();
    assert!(none.is_empty());
    // Only a search takes these for several indexes.
    for name in ["log*", "logs,logs", "_all", "*", "other"] {
        let found = b.search.documents(name, ids(), None, Duration::ZERO).await;
        assert!(matches!(found, Err(Error::NotFound(_))), "{name}: {found:?}");
    }
}

/// Two nodes on one bucket: the second finds each read of it slow, and
/// gathers a batch for `interval`.
fn near_and_far(dir: &std::path::Path, interval: Duration) -> (TestCluster, Arc<TestCluster>) {
    let uri = format!("file://{}", dir.display());
    let far = StorageOptions {
        block_size: 4 << 10,
        simulated_latency: Duration::from_millis(30),
        ..Default::default()
    };
    let near = Storage::from_uri(&uri, Default::default()).unwrap();
    let far = Storage::from_uri(&uri, far).unwrap();
    (TestCluster::on(near, |_| {}), Arc::new(TestCluster::on(far, |c| c.commit_interval = interval)))
}

/// Both are part of one batch. The updates take reading many documents.
#[tokio::test(flavor = "multi_thread")]
async fn other_writes_do_not_wait_for_updates() {
    let dir = tempfile::tempdir().unwrap();
    let (near, far) = near_and_far(dir.path(), Duration::from_millis(500));
    near.create_index(logs_config("logs")).await;
    // Too different to share a block.
    let mut random = Random(7);
    let mut text = || (0..600).map(|_| format!("{:x}", random.below(u64::MAX))).collect::<Vec<_>>().join(" ");
    let docs = (0..200).map(|i| {
        input(&format!("d{i}"), json!({ "status": i, "message": text() }).to_string(), Action::Index)
    });
    run(&near, docs.collect()).await;

    let updating = tokio::spawn({
        let far = far.clone();
        let updates =
            (0..200).map(|i| patch(&format!("d{i}"), json!({ "status": 1000 + i }), Update::default()));
        let updates: Vec<DocInput> = updates.collect();
        async move { run(&far, updates).await }
    });
    let items = run(&far, vec![input("new", body("new", 1), Action::Index), delete("none")]).await;
    assert_eq!(outcomes(&items), [Outcome::Created, Outcome::Missing]);
    assert!(!updating.is_finished(), "waited for the updates");
    assert_eq!(read(&near, "new").await.unwrap()["status"], 1);
    let items = updating.await.unwrap();
    assert!(items.iter().all(|item| item.outcome == Outcome::Updated), "{items:?}");
    assert_eq!(near.search.count("logs", None).await.unwrap(), 201);
    assert_eq!(read(&near, "d199").await.unwrap()["status"], 1199);
}

/// Requests that come while earlier updates are worked on are carried out
/// together, and each is told what came of its own.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_updates_become_one_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (near, far) = near_and_far(dir.path(), Duration::from_millis(20));
    near.create_index(logs_config("logs")).await;
    write(&near, &[doc("x", 1), doc("y", 1)]).await;
    let before = version(&near).await;
    let mut requests = Vec::new();
    for i in 0..20 {
        let far = far.clone();
        requests.push(tokio::spawn(async move {
            let update = Update { return_source: true, ..Default::default() };
            let own = format!("own{i}");
            let items = run(
                &far,
                vec![
                    input(&own, body(&own, i), Action::Index),
                    patch("x", json!({ &own: i }), update.clone()),
                    patch("none", json!({ "status": i }), update.clone()),
                    patch(&own, json!({ "level": "late" }), update),
                ],
            )
            .await;
            let expected = [Outcome::Created, Outcome::Updated, Outcome::Missing, Outcome::Updated];
            assert_eq!(outcomes(&items), expected);
            let source = |place: usize| -> Value {
                serde_json::from_str(items[place].source.as_ref().unwrap()).unwrap()
            };
            assert_eq!(source(1)[&own], i);
            assert_eq!((&source(3)["status"], &source(3)["level"]), (&json!(i), &json!("late")));
        }));
        // Longer than a batch gathers.
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    for request in requests {
        request.await.unwrap();
    }
    // One alone would take two each: for its fields and for its document.
    let commits = version(&near).await - before;
    assert!(commits < 40, "{commits} commits");
    let x = read(&near, "x").await.unwrap();
    assert!((0..20).all(|i| x[format!("own{i}")] == i), "{x}");
    assert_eq!(near.search.count("logs", None).await.unwrap(), 22);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_so_much_is_returned() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let big = json!({ "status": 1, "note": "x".repeat(4 << 20) }).to_string();
    let fits = ruskdb_ingest::MAX_RETURNED_BYTES / big.len();
    run(&cluster, vec![input("big", big, Action::Index)]).await;
    let whole = Update { return_source: true, ..Default::default() };
    let mut inputs = vec![patch("big", json!({ "status": 1 }), whole.clone()); fits];
    inputs.push(patch("big", json!({ "status": 2 }), whole.clone()));
    inputs.push(patch("big", json!({ "level": "x" }), Update::default()));
    let items = run(&cluster, inputs).await;
    assert!(items[..fits].iter().all(|item| item.outcome == Outcome::Unchanged && item.source.is_some()));
    assert_eq!(outcomes(&items[fits..]), [Outcome::Invalid, Outcome::Updated]);
    assert!(error_of(&items[fits]).contains("128 MiB"), "{:?}", items[fits].error);
    let source = read(&cluster, "big").await.unwrap();
    assert_eq!((&source["status"], &source["level"]), (&json!(1), &json!("x")));
}
