//! Versions and sequence numbers, and writes that depend on them.

#[allow(dead_code)]
mod common;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use common::merge;
use ruskdb_common::{CURRENT_FORMAT, IndexConfig};
use ruskdb_ingest::{
    Action, Condition, DocInput, ItemResult, Outcome, PRIMARY_TERM, Scripted, Update, Upsert, collect_garbage,
};
use ruskdb_script::Asked;
use ruskdb_search::About;
use ruskdb_testkit::TestCluster;
use serde_json::json;

async fn cluster(format: u32) -> TestCluster {
    let cluster = TestCluster::new();
    cluster.create_index(IndexConfig { name: "logs".into(), format, ..Default::default() }).await;
    cluster
}

fn input(id: &str, n: u64, action: Action, condition: Option<Condition>) -> DocInput {
    DocInput {
        id: Some(id.into()),
        raw: json!({ "n": n }).to_string(),
        action,
        condition,
        ..DocInput::default()
    }
}

fn index(id: &str, n: u64) -> DocInput {
    input(id, n, Action::Index, None)
}

fn delete(id: &str) -> DocInput {
    input(id, 0, Action::Delete, None)
}

fn update(id: &str, n: u64) -> DocInput {
    input(id, n, Action::Update(Default::default()), None)
}

fn only_if(input: DocInput, seq_no: u64) -> DocInput {
    DocInput { condition: Some(Condition::SeqNo { seq_no, primary_term: PRIMARY_TERM }), ..input }
}

fn external(input: DocInput, version: u64) -> DocInput {
    DocInput { condition: Some(Condition::External { version, or_equal: false }), ..input }
}

async fn run(cluster: &TestCluster, inputs: Vec<DocInput>) -> Vec<ItemResult> {
    cluster.ingest.write("logs", inputs).await.unwrap()
}

/// (outcome, version) of each.
fn told(items: &[ItemResult]) -> Vec<(Outcome, u64)> {
    items.iter().map(|item| (item.outcome, item.version)).collect()
}

fn why(item: &ItemResult) -> String {
    item.error.as_ref().map(ToString::to_string).unwrap_or_default()
}

/// What each document says and what is known about it.
async fn all(cluster: &TestCluster, ids: &[&str]) -> BTreeMap<String, (u64, About)> {
    let ids = ids.iter().map(|id| id.to_string()).collect();
    let found = cluster.search.documents("logs", ids, Some(None), Duration::ZERO).await.unwrap();
    let read = found.into_iter().map(|(id, hit)| {
        let source: serde_json::Value = serde_json::from_str(hit.source.unwrap().get()).unwrap();
        (id, (source["n"].as_u64().unwrap(), hit.about.unwrap()))
    });
    read.collect()
}

async fn numbers(cluster: &TestCluster, id: &str) -> (u64, u64) {
    let about = &all(cluster, &[id]).await[id].1;
    (about.version, about.seq_no)
}

/// The documents of a request are in its order and make one split, also if it
/// updates some of them or writes them under a condition.
#[tokio::test(flavor = "multi_thread")]
async fn updates_stand_among_the_others() {
    let cluster = cluster(CURRENT_FORMAT).await;
    let upsert = |id: &str, n| {
        let update = Update { upsert: Upsert::Changes, ..Update::default() };
        input(id, n, Action::Update(update.into()), None)
    };
    let several = json!({ "n": [1, 2] }).to_string();
    let nameless = DocInput { id: None, raw: several, ..index("", 1) };
    let first = vec![upsert("a", 1), index("b", 1), nameless.clone(), upsert("c", 1)];
    let second = vec![index("d", 1), index("a", 2), delete("b"), update("d", 3), index("e", 1), delete("x")];
    let condition = Some(Condition::External { version: 5, or_equal: false });
    let third = vec![index("f", 1), DocInput { condition, ..index("g", 1) }, nameless.clone(), index("h", 1)];
    let mut next = 0;
    for (inputs, order, several) in [
        (first, vec![0, 1, 2, 3], vec!["n"]),
        (second, vec![1, 3, 4], vec![]),
        (third, vec![0, 1, 2, 3], vec!["n"]),
    ] {
        let items = run(&cluster, inputs).await;
        assert!(items.iter().all(|item| item.error.is_none()), "{items:?}");
        let numbers: Vec<u64> = items.iter().map(|item| item.seq_no).collect();
        assert_eq!(numbers, (next..next + items.len() as u64).collect::<Vec<_>>());
        next += items.len() as u64;
        let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
        let newest = splits.iter().max_by_key(|split| split.id.clone()).unwrap();
        assert_eq!(newest.num_docs, order.len() as u64);
        assert_eq!(newest.multi_valued_fields.as_deref().unwrap(), several);
        let query = json!({ "query": { "range": { "_seq_no": { "gte": numbers[0] } } } });
        let expected: Vec<&str> = order.iter().map(|at| items[*at].id.as_str()).collect();
        assert_eq!(cluster.search_ids("logs", query).await, expected);
    }
    assert_eq!(cluster.metastore.refresh("logs").await.unwrap().splits.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_write_of_an_id_counts() {
    use Outcome::{Created, Deleted, Missing, Unchanged, Updated};
    let cluster = cluster(CURRENT_FORMAT).await;
    let items = run(&cluster, vec![index("a", 1), index("b", 1), index("a", 2)]).await;
    assert_eq!(told(&items), [(Created, 1), (Created, 1), (Updated, 2)]);
    assert_eq!(items.iter().map(|item| item.seq_no).collect::<Vec<_>>(), [0, 1, 2]);
    assert_eq!(numbers(&cluster, "a").await, (2, 2));
    let items = run(&cluster, vec![update("a", 3), update("a", 3), index("a", 4), update("b", 1)]).await;
    assert_eq!(told(&items), [(Updated, 3), (Unchanged, 3), (Updated, 4), (Unchanged, 1)]);
    // A document keeps the numbers of the write that it comes from.
    assert_eq!((items[1].seq_no, items[3].seq_no), (items[0].seq_no, 1));
    assert_eq!(numbers(&cluster, "a").await, (4, items[2].seq_no));
    assert_eq!(numbers(&cluster, "b").await, (1, 1));
    // The next one goes on where the deleted one ended.
    assert_eq!(told(&run(&cluster, vec![delete("a")]).await), [(Deleted, 5)]);
    assert_eq!(told(&run(&cluster, vec![index("a", 5)]).await), [(Created, 6)]);
    let items = run(&cluster, vec![delete("a"), index("a", 6), delete("a"), delete("a")]).await;
    assert_eq!(told(&items), [(Deleted, 7), (Created, 8), (Deleted, 9), (Missing, 10)]);
    assert_eq!(told(&run(&cluster, vec![delete("never")]).await), [(Missing, 1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_can_depend_on_what_there_is() {
    use Outcome::{Conflict, Created, Deleted, Updated};
    let cluster = cluster(CURRENT_FORMAT).await;
    let first = run(&cluster, vec![index("a", 1)]).await[0].seq_no;
    let items = run(&cluster, vec![only_if(index("a", 2), first)]).await;
    assert_eq!(told(&items), [(Updated, 2)]);
    let second = items[0].seq_no;
    for again in [index("a", 3), delete("a"), update("a", 3)] {
        let items = run(&cluster, vec![only_if(again, first)]).await;
        assert_eq!(items[0].outcome, Conflict);
        assert_eq!(
            why(&items[0]),
            format!(
                "[a]: version conflict, required seqNo [{first}], primary term [1]. current document has \
                 seqNo [{second}] and primary term [1]"
            )
        );
    }
    let items = run(&cluster, vec![only_if(index("b", 1), 0)]).await;
    let missing = "[b]: version conflict, required seqNo [0], primary term [1]. but no document was found";
    assert_eq!((items[0].outcome, why(&items[0])), (Conflict, missing.into()));
    assert_eq!(all(&cluster, &["a", "b"]).await.len(), 1);
    // Of several that know the same document, one comes first.
    let items = run(&cluster, (0..5).map(|n| only_if(index("a", 10 + n), second)).collect()).await;
    let outcomes: Vec<Outcome> = items.iter().map(|item| item.outcome).collect();
    assert_eq!(outcomes, [Updated, Conflict, Conflict, Conflict, Conflict]);
    assert_eq!(all(&cluster, &["a"]).await["a"].0, 10);
    let items = run(&cluster, vec![only_if(delete("a"), items[0].seq_no), index("a", 1)]).await;
    assert_eq!(told(&items), [(Deleted, 4), (Created, 5)]);

    let at_version = |input, version| DocInput { condition: Some(Condition::Current(version)), ..input };
    assert_eq!(told(&run(&cluster, vec![at_version(index("a", 2), 5)]).await), [(Updated, 6)]);
    for (id, reason) in [
        ("a", "[a]: version conflict, current version [6] is different than the one provided [5]"),
        ("z", "[z]: version conflict, document does not exist (expected version [5])"),
    ] {
        let items = run(&cluster, vec![at_version(index(id, 3), 5)]).await;
        assert_eq!((items[0].outcome, why(&items[0])), (Conflict, reason.into()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn versions_can_come_from_elsewhere() {
    use Outcome::{Conflict, Created, Deleted, Missing, Updated};
    let cluster = cluster(CURRENT_FORMAT).await;
    let items = run(&cluster, vec![external(index("a", 1), 5), external(index("b", 1), 0)]).await;
    assert_eq!(told(&items), [(Created, 5), (Created, 0)]);
    let items = run(&cluster, vec![external(index("a", 2), 5)]).await;
    let reason = "[a]: version conflict, current version [5] is higher or equal to the one provided [5]";
    assert_eq!((items[0].outcome, why(&items[0])), (Conflict, reason.into()));
    let or_equal = |input, version| DocInput {
        condition: Some(Condition::External { version, or_equal: true }),
        ..input
    };
    assert_eq!(told(&run(&cluster, vec![or_equal(index("a", 3), 5)]).await), [(Updated, 5)]);
    let items = run(&cluster, vec![or_equal(index("a", 3), 4)]).await;
    assert_eq!(
        why(&items[0]),
        "[a]: version conflict, current version [5] is higher than the one provided [4]"
    );
    // What was deleted does not come back with an older version, also if
    // the deletion overtook the document.
    assert_eq!(told(&run(&cluster, vec![external(delete("a"), 9)]).await), [(Deleted, 9)]);
    assert_eq!(told(&run(&cluster, vec![external(delete("c"), 9)]).await), [(Missing, 9)]);
    for id in ["a", "c"] {
        assert_eq!(run(&cluster, vec![external(index(id, 1), 8)]).await[0].outcome, Conflict);
        assert_eq!(told(&run(&cluster, vec![external(index(id, 1), 10)]).await), [(Created, 10)]);
        assert_eq!(numbers(&cluster, id).await.0, 10);
    }
    // From there on they can be counted.
    assert_eq!(told(&run(&cluster, vec![index("a", 1)]).await), [(Updated, 11)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn routing_stays_with_the_document() {
    let cluster = cluster(CURRENT_FORMAT).await;
    let routed = |input| DocInput { routing: Some("north".into()), ..input };
    run(&cluster, vec![routed(index("a", 1)), index("b", 1), routed(index("c", 1))]).await;
    run(&cluster, vec![update("a", 2), index("c", 2)]).await;
    merge_all(&cluster).await;
    let routing = async || -> Vec<Option<String>> {
        all(&cluster, &["a", "b", "c"]).await.into_values().map(|(_, about)| about.routing).collect()
    };
    assert_eq!(routing().await, [Some("north".into()), None, None]);
    // Unless an update brings another one that leads there.
    let south = |input| DocInput { routing: Some("south".into()), ..input };
    run(&cluster, vec![south(update("a", 3)), south(update("b", 3))]).await;
    assert_eq!(routing().await, [Some("south".into()), Some("south".into()), None]);
    // A script leaves it as it is, and takes that of the request if there is none.
    let scripted = |id| {
        let script = Asked::read(&json!("ctx._source.n = ctx._routing == 'south' ? 4 : 5")).unwrap();
        let script = Some(Scripted { script, stored: Arc::default(), on_insert: false });
        let input = DocInput { raw: "{}".into(), ..update(id, 0) };
        DocInput { action: Action::Update(Update { script, ..Default::default() }.into()), ..input }
    };
    run(&cluster, vec![routed(scripted("a")), routed(scripted("c"))]).await;
    assert_eq!(routing().await, [Some("south".into()), Some("south".into()), Some("north".into())]);
    let seen = all(&cluster, &["a", "c"]).await.into_values().map(|(n, _)| n);
    assert_eq!(seen.collect::<Vec<_>>(), [4, 5]);
}

#[tokio::test(flavor = "multi_thread")]
async fn older_indexes_have_first_versions_only() {
    for format in 1..CURRENT_FORMAT {
        let cluster = cluster(format).await;
        run(&cluster, vec![index("a", 1), index("b", 1)]).await;
        let items = run(&cluster, vec![index("a", 2), update("b", 2)]).await;
        assert_eq!(told(&items), [(Outcome::Updated, 1), (Outcome::Updated, 1)], "format {format}");
        merge_all(&cluster).await;
        let (version, seq_no) = numbers(&cluster, "a").await;
        assert_eq!(version, 1);
        // They can still be written on condition.
        let items = run(&cluster, vec![only_if(index("a", 3), seq_no)]).await;
        assert_eq!(told(&items), [(Outcome::Updated, 1)]);
        assert_eq!(run(&cluster, vec![only_if(index("a", 4), seq_no)]).await[0].outcome, Outcome::Conflict);
        let refused = run(&cluster, vec![external(index("a", 5), 5)]).await;
        assert_eq!(refused[0].outcome, Outcome::Invalid);
        assert_eq!(all(&cluster, &["a"]).await["a"].0, 3);
    }
}

async fn merge_all(cluster: &TestCluster) {
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    if !splits.is_empty() {
        merge(cluster, &splits).await.unwrap();
    }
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

/// What is left of an id.
#[derive(Debug, Clone, Default)]
struct State {
    /// What the document says, if there is one.
    n: Option<u64>,
    version: u64,
    seq_no: u64,
}

/// What an operation is to come to, and what it leaves. The number of a
/// document `written` by the same request cannot be known to the caller.
fn expected(input: &DocInput, state: &mut State, written: bool) -> (Outcome, u64) {
    use Outcome::*;
    let there = state.n.is_some();
    let is_update = matches!(input.action, Action::Update(_));
    let version = match input.condition {
        Some(Condition::SeqNo { seq_no, .. }) if !there || written || seq_no != state.seq_no => {
            return (if is_update && !there { Missing } else { Conflict }, 0);
        }
        Some(Condition::External { version, or_equal }) => {
            let known = there || state.version > 0;
            if known && (state.version > version || state.version == version && !or_equal) {
                return (Conflict, 0);
            }
            version
        }
        Some(Condition::Current(version)) if !there || state.version != version => return (Conflict, 0),
        _ => state.version + 1,
    };
    let n: serde_json::Value = serde_json::from_str(&input.raw).unwrap();
    let n = n["n"].as_u64();
    let outcome = match &input.action {
        Action::Create if there => return (Exists, state.version),
        Action::Delete if there => Deleted,
        Action::Delete => Missing,
        Action::Update(update) if !there && update.upsert == Upsert::No => return (Missing, 0),
        Action::Update(_) if state.n == n => return (Unchanged, state.version),
        _ if there => Updated,
        _ => Created,
    };
    state.n = if input.action == Action::Delete { None } else { n };
    state.version = version;
    (outcome, version)
}

async fn random_writes(seed: u64) {
    const IDS: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
    let first = cluster(CURRENT_FORMAT).await;
    let nodes = [TestCluster::on(first.storage.clone(), |_| {}), first];
    let mut random = Random(seed);
    let mut states: HashMap<&str, State> = HashMap::new();
    let mut seen = HashSet::new();
    for round in 0..40 {
        let node = &nodes[random.below(2) as usize];
        let mut inputs = Vec::new();
        for _ in 0..1 + random.below(12) {
            let id = IDS[random.below(IDS.len() as u64) as usize];
            let state = states.get(id).cloned().unwrap_or_default();
            let n = random.below(4);
            let upsert = if random.below(2) == 0 { Upsert::Changes } else { Upsert::No };
            let action = match random.below(8) {
                0..=2 => Action::Index,
                3 => Action::Create,
                4 | 5 => Action::Delete,
                _ => Action::Update(Update { upsert, ..Default::default() }.into()),
            };
            let free = !matches!(action, Action::Update(_) | Action::Create);
            let creates = match &action {
                Action::Update(update) => matches!(update.upsert, Upsert::Changes),
                action => *action == Action::Create,
            };
            let condition = match random.below(6) {
                0 if !creates => Some(Condition::SeqNo {
                    seq_no: state.seq_no + random.below(2) * 1_000,
                    primary_term: PRIMARY_TERM,
                }),
                1 if free => Some(Condition::External {
                    version: (state.version + random.below(4)).saturating_sub(1),
                    or_equal: random.below(2) == 0,
                }),
                2 if free => Some(Condition::Current(state.version + random.below(2))),
                _ => None,
            };
            // Whether nothing or version 0 is known is not told apart here.
            let condition = condition.filter(|c| !matches!(c, Condition::External { version: 0, .. }));
            inputs.push((id, input(id, n, action, condition)));
        }
        let items = run(node, inputs.iter().map(|(_, input)| input.clone()).collect()).await;
        let before = states.clone();
        let mut touched = HashSet::new();
        for ((id, input), item) in inputs.iter().zip(&items) {
            let state = states.entry(id).or_default();
            let context = format!("seed {seed}, round {round}: {input:?} on {state:?} gave {item:?}");
            let (outcome, version) = expected(input, state, touched.contains(id));
            assert_eq!(item.outcome, outcome, "{context}");
            if item.error.is_none() {
                assert_eq!(item.version, version, "{context}");
            }
            let external = matches!(input.condition, Some(Condition::External { .. }));
            if matches!(outcome, Outcome::Created | Outcome::Updated | Outcome::Deleted)
                || outcome == Outcome::Missing && external
            {
                touched.insert(*id);
            }
            match outcome {
                Outcome::Created | Outcome::Updated | Outcome::Deleted => {
                    assert!(seen.insert(item.seq_no), "used twice: {context}");
                    assert!(state.seq_no == 0 || item.seq_no > state.seq_no, "{context}");
                    state.seq_no = item.seq_no;
                }
                Outcome::Unchanged => assert_eq!(item.seq_no, state.seq_no, "{context}"),
                _ => {}
            }
        }
        // Deleting what is not there counts until the end of the request: it
        // is not worth a commit.
        for (id, state) in states.iter_mut().filter(|(id, _)| !touched.contains(*id)) {
            *state = before.get(id).cloned().unwrap_or_default();
        }
        if random.below(4) == 0 {
            let mut splits = node.metastore.refresh("logs").await.unwrap().splits.clone();
            splits.truncate(2 + random.below(3) as usize);
            if splits.len() > 1 {
                merge(node, &splits).await.unwrap();
            }
        }
        let expected: BTreeMap<String, (u64, u64, u64)> = states
            .iter()
            .filter_map(|(id, state)| Some((id.to_string(), (state.n?, state.version, state.seq_no))))
            .collect();
        for node in &nodes {
            let found = all(node, &IDS).await;
            let found: BTreeMap<_, _> =
                found.into_iter().map(|(id, (n, about))| (id, (n, about.version, about.seq_no))).collect();
            assert_eq!(found, expected, "seed {seed}, round {round}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn random_writes_are_counted_like_a_map_would() {
    futures::future::join_all([3, 77, 1_234, 99_991].map(random_writes)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_versions_are_kept_in_an_object_that_is_removed_again() {
    let cluster = cluster(CURRENT_FORMAT).await;
    let ids: Vec<String> = (0..200).map(|i| format!("{i:03}")).collect();
    // Every other one has been written before.
    run(&cluster, ids.iter().step_by(2).map(|id| index(id, 1)).collect()).await;
    run(&cluster, ids.iter().map(|id| index(id, 2)).collect()).await;
    let lists = || async { cluster.storage.list("indexes/logs/deletes", None).await.unwrap().len() };
    assert!(lists().await > 0);
    let names: Vec<&str> = ids.iter().map(String::as_str).collect();
    for merged in [false, true] {
        if merged {
            run(&cluster, vec![index("other", 1)]).await;
            merge_all(&cluster).await;
            collect_garbage(&cluster.storage, &cluster.metastore, "logs", Duration::ZERO).await.unwrap();
            assert_eq!(lists().await, 0);
        }
        let found = all(&cluster, &names).await;
        for (i, id) in ids.iter().enumerate() {
            let about = &found[id].1;
            assert_eq!((about.version, about.seq_no), (2 - i as u64 % 2, 100 + i as u64), "{id} {merged}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_conditional_writes_lose_nothing() {
    let a = cluster(CURRENT_FORMAT).await;
    let b = TestCluster::on(a.storage.clone(), |_| {});
    run(&a, vec![index("counter", 0)]).await;
    // Each adds one to what it has read, and tries again if that is outdated.
    let count = async |node: &TestCluster| {
        for _ in 0..10 {
            loop {
                let (n, about) = all(node, &["counter"]).await.remove("counter").unwrap();
                let items = run(node, vec![only_if(index("counter", n + 1), about.seq_no)]).await;
                match items[0].outcome {
                    Outcome::Updated => break,
                    Outcome::Conflict => {}
                    other => panic!("{other:?}"),
                }
            }
        }
    };
    tokio::join!(count(&a), count(&a), count(&b), count(&b));
    let (n, about) = all(&a, &["counter"]).await.remove("counter").unwrap();
    assert_eq!((n, about.version), (40, 41));
}
