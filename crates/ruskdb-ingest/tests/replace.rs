//! Writing a document whose `_id` exists replaces it.

use std::collections::BTreeMap;
use std::time::Duration;

use ruskdb_common::Error;
use ruskdb_ingest::{DocInput, ItemResult, MergeOptions, MergePolicy, Outcome, PreparedBatch, merge_splits};
use ruskdb_testkit::{TestCluster, logs_config};
use serde_json::{Value, json};

fn doc(id: &str, status: i64) -> Value {
    json!({
        "_id": id, "status": status, "service": format!("svc{}", status % 3),
        "message": format!("event number{status} quick brown fox"), "ts": 1_700_000_000_000i64 + status,
        "latency_ms": status as f64 / 2.0,
    })
}

async fn write(cluster: &TestCluster, docs: &[Value]) -> Vec<Outcome> {
    let items = cluster.ingest_docs("logs", docs).await.unwrap();
    items.into_iter().map(|item| item.outcome).collect()
}

async fn create(cluster: &TestCluster, docs: &[Value]) -> Vec<ItemResult> {
    let mapper = cluster.ingest.mapper("logs").await.unwrap();
    let inputs = docs.iter().map(|doc| {
        let mut doc = doc.clone();
        let id = doc.as_object_mut().unwrap().remove("_id").unwrap().as_str().unwrap().to_string();
        DocInput { id: Some(id), raw: doc.to_string(), create: true }
    });
    cluster.ingest.ingest("logs", PreparedBatch::new(&mapper, inputs.collect::<Vec<_>>())).await.unwrap()
}

/// Everything the index says about its documents, by every route a deleted
/// document could slip through, against what they should be.
async fn assert_holds(cluster: &TestCluster, expected: &BTreeMap<String, i64>, context: &str) {
    let total = expected.len() as u64;
    let search = async |body: Value| cluster.search("logs", body).await.unwrap();
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!(manifest.num_docs(), total, "{context}: manifest");
    assert_eq!(cluster.search.count("logs", None).await.unwrap(), total, "{context}: count");
    // Sorted by a number, by time and by relevance; each with its own way of
    // collecting. All of them in one page.
    let size = expected.len() + 10;
    for body in [
        json!({ "size": size, "sort": [{ "status": "asc" }] }),
        json!({ "size": size, "sort": [{ "ts": "desc" }] }),
        json!({ "size": size, "query": { "match": { "message": "quick" } } }),
        json!({ "size": size, "query": { "match_phrase": { "message": "brown fox" } } }),
        json!({ "size": size, "query": { "match": { "message": { "query": "qick", "fuzziness": 1 } } } }),
        json!({ "size": size, "query": { "range": { "status": { "gte": -1 } } }, "sort": [{ "status": "desc" }] }),
    ] {
        let response = search(body.clone()).await;
        let mut found: Vec<(String, i64)> = response
            .hits
            .iter()
            .map(|hit| {
                let source: Value = serde_json::from_str(hit.source.as_ref().unwrap().get()).unwrap();
                (hit.id.clone(), source["status"].as_i64().unwrap())
            })
            .collect();
        found.sort();
        let wanted: Vec<(String, i64)> = expected.iter().map(|(id, status)| (id.clone(), *status)).collect();
        assert_eq!(found, wanted, "{context}: {body}");
        assert_eq!(response.total, total, "{context}: total of {body}");
    }
    // Counted without looking at documents, where possible.
    let mut services: BTreeMap<String, u64> = BTreeMap::new();
    for status in expected.values() {
        *services.entry(format!("svc{}", status % 3)).or_default() += 1;
    }
    let sum: i64 = expected.values().sum();
    for service in ["svc0", "svc1", "svc2"] {
        let query =
            json!({ "size": 0, "query": { "term": { "service": service } }, "track_total_hits": true });
        assert_eq!(
            search(query).await.total,
            services.get(service).copied().unwrap_or(0),
            "{context}: {service}"
        );
    }
    let some =
        search(json!({ "size": 0, "query": { "terms": { "service": ["svc0", "svc2"] } } })).await.total;
    let wanted: u64 = services.iter().filter(|(name, _)| *name != "svc1").map(|(_, count)| count).sum();
    assert_eq!(some, wanted, "{context}: terms");
    for aggs in [
        json!({ "by": { "terms": { "field": "service" } } }),
        json!({ "by": { "terms": { "field": "service" } }, "sum": { "sum": { "field": "status" } } }),
    ] {
        for query in [None, Some(json!({ "range": { "status": { "gte": -1 } } }))] {
            let mut body = json!({ "size": 0, "aggs": aggs });
            if let Some(query) = &query {
                body["query"] = query.clone();
            }
            let answer = search(body.clone()).await.aggregations.unwrap();
            let buckets = answer["by"]["buckets"].as_array().cloned().unwrap_or_default();
            let found: BTreeMap<String, u64> = buckets
                .iter()
                .map(|b| (b["key"].as_str().unwrap().to_string(), b["doc_count"].as_u64().unwrap()))
                .collect();
            assert_eq!(found, services, "{context}: {body}");
            if aggs.get("sum").is_some() && total > 0 {
                assert_eq!(answer["sum"]["value"].as_f64().unwrap(), sum as f64, "{context}: {body}");
            }
        }
    }
}

fn model(docs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    docs.iter().map(|(id, status)| (id.to_string(), *status)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_document_of_an_id_stays() {
    use Outcome::{Created, Updated};
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    assert_eq!(write(&cluster, &[doc("a", 1), doc("b", 2), doc("c", 3)]).await, [Created; 3]);
    // In another split.
    assert_eq!(write(&cluster, &[doc("b", 20), doc("d", 4)]).await, [Updated, Created]);
    assert_holds(&cluster, &model(&[("a", 1), ("b", 20), ("c", 3), ("d", 4)]), "across splits").await;
    // Several times in one batch, new and known.
    let batch = [doc("e", 5), doc("a", 10), doc("e", 50), doc("a", 11), doc("e", 51)];
    assert_eq!(write(&cluster, &batch).await, [Created, Updated, Updated, Updated, Updated]);
    let expected = model(&[("a", 11), ("b", 20), ("c", 3), ("d", 4), ("e", 51)]);
    assert_holds(&cluster, &expected, "within a batch").await;
    // What it said before is no longer found.
    for gone in ["number1", "number2", "number5", "number10", "number50"] {
        let query = json!({ "query": { "match": { "message": gone } } });
        assert!(cluster.search_ids("logs", query).await.is_empty(), "{gone}");
    }
    // Generated ids never replace anything.
    let anonymous = json!({ "status": 9, "service": "svc0", "message": "quick brown fox", "ts": 1 });
    assert_eq!(write(&cluster, &[anonymous.clone(), anonymous]).await, [Created; 2]);
    assert_eq!(cluster.search.count("logs", None).await.unwrap(), 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_split_replaced_entirely_is_dropped() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    write(&cluster, &[doc("a", 1), doc("b", 2)]).await;
    write(&cluster, &[doc("a", 3)]).await;
    assert_eq!(cluster.num_splits("logs").await, 2);
    write(&cluster, &[doc("b", 4)]).await;
    assert_eq!(cluster.num_splits("logs").await, 2, "the first split is gone, the other two stay");
    assert_holds(&cluster, &model(&[("a", 3), ("b", 4)]), "all replaced").await;
    // Its object and both of its lists are removed with it.
    ruskdb_ingest::collect_garbage(&cluster.storage, &cluster.metastore, "logs", Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(cluster.storage.list("indexes/logs/deletes", None).await.unwrap().len(), 0);
    assert_eq!(cluster.storage.list("indexes/logs/splits", None).await.unwrap().len(), 2);
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert!(manifest.retired.is_empty() && manifest.retired_deletes.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn creating_never_replaces() {
    use Outcome::{Created, Exists, Updated};
    let outcomes = |items: Vec<ItemResult>| items.into_iter().map(|i| i.outcome).collect::<Vec<_>>();
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    assert_eq!(
        outcomes(create(&cluster, &[doc("a", 1), doc("b", 2), doc("a", 3)]).await),
        [Created, Created, Exists]
    );
    let items = create(&cluster, &[doc("b", 9), doc("c", 4)]).await;
    assert!(items[0].error.as_deref().unwrap().contains("document already exists"));
    assert!(items[1].error.is_none());
    assert_eq!(outcomes(items), [Exists, Created]);
    let expected = model(&[("a", 1), ("b", 2), ("c", 4)]);
    assert_holds(&cluster, &expected, "some refused").await;
    // Nothing new at all: no split is left behind.
    let splits = cluster.num_splits("logs").await;
    assert_eq!(outcomes(create(&cluster, &[doc("a", 7), doc("c", 8)]).await), [Exists, Exists]);
    assert_eq!(cluster.num_splits("logs").await, splits);
    assert_holds(&cluster, &expected, "all refused").await;
    // Refused documents do not come back when splits are merged.
    let inputs = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    merge(&cluster, &inputs).await.unwrap();
    assert_holds(&cluster, &expected, "merged").await;
    // And a refused id can still be replaced.
    assert_eq!(write(&cluster, &[doc("a", 70)]).await, [Updated]);
    assert_holds(&cluster, &model(&[("a", 70), ("b", 2), ("c", 4)]), "replaced after all").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn creating_and_replacing_one_id_in_one_batch() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    write(&cluster, &[doc("old", 1)]).await;
    let mapper = cluster.ingest.mapper("logs").await.unwrap();
    let input = |id: &str, status, create| {
        let mut doc = doc(id, status);
        doc.as_object_mut().unwrap().remove("_id");
        DocInput { id: Some(id.into()), raw: doc.to_string(), create }
    };
    let inputs = vec![
        input("old", 2, true),
        input("old", 3, false),
        input("old", 4, true),
        input("new", 5, true),
        input("new", 6, false),
        input("new", 7, true),
    ];
    let items = cluster.ingest.ingest("logs", PreparedBatch::new(&mapper, inputs)).await.unwrap();
    let outcomes: Vec<Outcome> = items.into_iter().map(|i| i.outcome).collect();
    use Outcome::{Created, Exists, Updated};
    assert_eq!(outcomes, [Exists, Updated, Exists, Created, Updated, Exists]);
    assert_holds(&cluster, &model(&[("old", 3), ("new", 6)]), "mixed").await;
}

async fn merge(cluster: &TestCluster, inputs: &[ruskdb_metastore::SplitMeta]) -> ruskdb_common::Result<()> {
    let dir = cluster.scratch_dir();
    let options = MergeOptions::new(1_000_000);
    merge_splits(&cluster.storage, &cluster.metastore, "logs", inputs, dir, options).await.map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_replaced_while_their_splits_are_merged_stay_replaced() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let mut expected = BTreeMap::new();
    for batch in 0..4 {
        let docs: Vec<Value> =
            (0..50).map(|i| doc(&format!("d{}", batch * 50 + i), batch * 50 + i)).collect();
        write(&cluster, &docs).await;
        expected.extend((0..50).map(|i| (format!("d{}", batch * 50 + i), batch * 50 + i)));
    }
    write(&cluster, &[doc("d0", 1000), doc("d60", 1060)]).await;
    // A merge takes the splits as they are now...
    let inputs = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    // ...then more is replaced, in splits with and without deletions, and in
    // the ones that replaced something themselves.
    write(&cluster, &[doc("d1", 1001), doc("d0", 2000), doc("d150", 1150), doc("d199", 1199)]).await;
    expected.extend(model(&[("d0", 2000), ("d1", 1001), ("d60", 1060), ("d150", 1150), ("d199", 1199)]));
    merge(&cluster, &inputs).await.unwrap();
    assert_holds(&cluster, &expected, "after the merge").await;
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    // `d0`, `d1`, `d150` and `d199` were replaced behind the merge's back.
    assert_eq!((manifest.splits.len(), manifest.num_deleted()), (2, 4));

    // If one of the inputs is gone altogether, the merge gives up.
    let inputs = manifest.splits.clone();
    write(&cluster, &[doc("d0", 1), doc("d1", 2), doc("d150", 3), doc("d199", 4)]).await;
    expected.extend(model(&[("d0", 1), ("d1", 2), ("d150", 3), ("d199", 4)]));
    assert!(matches!(merge(&cluster, &inputs).await, Err(Error::Conflict(_))));
    assert_holds(&cluster, &expected, "after giving up").await;
}

/// Indexes written before ids were unique hold several documents of one id.
#[tokio::test(flavor = "multi_thread")]
async fn replacing_cleans_up_old_duplicates() {
    use ruskdb_metastore::split_key;
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    write(&cluster, &[doc("a", 1), doc("b", 2)]).await;
    // The same split twice, as writing the same documents twice used to do.
    let mut copy = cluster.metastore.refresh("logs").await.unwrap().splits[0].clone();
    let data = cluster.storage.get(&split_key("logs", &copy.id)).await.unwrap().unwrap();
    copy.id = "copy".into();
    cluster.storage.put(&split_key("logs", "copy"), data).await.unwrap();
    cluster
        .metastore
        .commit("logs", |m| {
            m.splits.push(copy.clone());
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(cluster.search.count("logs", None).await.unwrap(), 4);
    let inputs = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    assert_eq!(write(&cluster, &[doc("a", 10)]).await, [Outcome::Updated]);
    assert_eq!(cluster.search.count("logs", None).await.unwrap(), 3);
    // Both copies are also found in what a merge made of them.
    merge(&cluster, &inputs).await.unwrap();
    assert_eq!(cluster.search.count("logs", None).await.unwrap(), 3);
    assert_eq!(write(&cluster, &[doc("b", 20)]).await, [Outcome::Updated]);
    assert_holds(&cluster, &model(&[("a", 10), ("b", 20)]), "no duplicates left").await;
}

/// Many small batches of random writes from two nodes on one bucket, with
/// merges, restarts of readers and garbage collection in between, compared
/// with a plain map.
#[tokio::test(flavor = "multi_thread")]
async fn random_writes_match_a_map() {
    let policy = MergePolicy { merge_factor: 3, max_merge_factor: 4, ..MergePolicy::default() };
    let a = TestCluster::with(Default::default(), |c| c.compaction = Some(policy.clone()));
    let b = TestCluster::on(a.storage.clone(), |c| c.compaction = Some(policy));
    a.create_index(logs_config("logs")).await;
    let mut expected: BTreeMap<String, i64> = BTreeMap::new();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let mut status = 0;
    for round in 0..60 {
        let node = if random(2) == 0 { &a } else { &b };
        let docs: Vec<Value> = (0..=random(12))
            .map(|_| {
                status += 1;
                doc(&format!("k{}", random(60)), status)
            })
            .collect();
        let creating = random(4) == 0;
        let outcomes = match creating {
            true => create(node, &docs).await.into_iter().map(|item| item.outcome).collect(),
            false => write(node, &docs).await,
        };
        for (doc, outcome) in docs.iter().zip(outcomes) {
            let (id, status) = (doc["_id"].as_str().unwrap().to_string(), doc["status"].as_i64().unwrap());
            let wanted = match (expected.contains_key(&id), creating) {
                (false, _) => Outcome::Created,
                (true, false) => Outcome::Updated,
                (true, true) => Outcome::Exists,
            };
            assert_eq!(outcome, wanted, "round {round}: {id}");
            if outcome != Outcome::Exists {
                expected.insert(id, status);
            }
        }
        if random(10) == 0 {
            node.ingest.force_merge("logs").await.unwrap();
        }
        if round % 5 == 4 {
            for (name, node) in [("a", &a), ("b", &b)] {
                assert_holds(node, &expected, &format!("round {round}, node {name}")).await;
            }
        }
    }
    a.ingest.force_merge("logs").await.unwrap();
    assert_holds(&b, &expected, "merged at the end").await;
    let manifest = a.metastore.refresh("logs").await.unwrap();
    assert_eq!((manifest.splits.len(), manifest.num_deleted()), (1, 0));
}

/// Writers on two nodes and constant merging, all at once. Each writer owns
/// some ids and waits for every write, so the last one must win.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_writers_and_merges_lose_and_duplicate_nothing() {
    let grace = |c: &mut ruskdb_ingest::IngestConfig| {
        c.compaction = Some(MergePolicy { merge_factor: 2, max_merge_factor: 3, ..MergePolicy::default() });
        c.retired_grace = Duration::from_secs(60);
    };
    let a = std::sync::Arc::new(TestCluster::with(Default::default(), grace));
    let b = std::sync::Arc::new(TestCluster::on(a.storage.clone(), grace));
    a.create_index(logs_config("logs")).await;
    let mut writers = Vec::new();
    for writer in 0..6i64 {
        let node = if writer % 2 == 0 { a.clone() } else { b.clone() };
        writers.push(tokio::spawn(async move {
            let mut last = BTreeMap::new();
            for round in 0..15i64 {
                let docs: Vec<Value> = (0..8)
                    .map(|i| {
                        doc(&format!("w{writer}-{}", (round * 3 + i) % 11), writer * 1000 + round * 10 + i)
                    })
                    .collect();
                for (doc, outcome) in docs.iter().zip(write(&node, &docs).await) {
                    let id = doc["_id"].as_str().unwrap().to_string();
                    let known = last.insert(id.clone(), doc["status"].as_i64().unwrap()).is_some();
                    assert_eq!(outcome, if known { Outcome::Updated } else { Outcome::Created }, "{id}");
                }
            }
            last
        }));
    }
    let merger = b.clone();
    let merging = tokio::spawn(async move {
        loop {
            let _ = merger.ingest.force_merge("logs").await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let mut expected = BTreeMap::new();
    for writer in writers {
        expected.extend(writer.await.unwrap());
    }
    merging.abort();
    for node in [&a, &b] {
        assert_holds(node, &expected, "after the storm").await;
    }
    a.ingest.force_merge("logs").await.unwrap();
    assert_holds(&a, &expected, "merged").await;
}

/// Everybody creates the same ids: each must be created exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn one_of_many_creates_wins() {
    let a = std::sync::Arc::new(TestCluster::new());
    let b = std::sync::Arc::new(TestCluster::on(a.storage.clone(), |_| {}));
    a.create_index(logs_config("logs")).await;
    let mut tasks = Vec::new();
    for writer in 0..8i64 {
        let node = if writer % 2 == 0 { a.clone() } else { b.clone() };
        tasks.push(tokio::spawn(async move {
            let docs: Vec<Value> = (0..20).map(|i| doc(&format!("id{i}"), writer * 100 + i)).collect();
            let items = create(&node, &docs).await;
            let won = docs.iter().zip(items).filter(|(_, item)| item.outcome == Outcome::Created);
            won.map(|(doc, item)| (item.id, doc["status"].as_i64().unwrap())).collect::<Vec<_>>()
        }));
    }
    let mut expected = BTreeMap::new();
    for task in tasks {
        for (id, status) in task.await.unwrap() {
            assert!(expected.insert(id.clone(), status).is_none(), "{id} was created twice");
        }
    }
    assert_eq!(expected.len(), 20);
    assert_holds(&a, &expected, "created once").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_for_a_deleted_index_never_reach_the_next_one() {
    let a = TestCluster::new();
    let b = TestCluster::on(a.storage.clone(), |_| {});
    a.create_index(logs_config("logs")).await;
    write(&a, &[doc("a", 1)]).await;
    let mapper = a.ingest.mapper("logs").await.unwrap();
    let batch = PreparedBatch::new(
        &mapper,
        vec![DocInput { id: Some("late".into()), raw: "{}".into(), create: false }],
    );
    // Another node deletes the index and makes a new one with other fields.
    b.metastore.delete_index("logs").await.unwrap();
    let mut config = logs_config("logs");
    config.mapping.properties.remove("status");
    b.create_index(config).await;
    let late = a.ingest.ingest("logs", batch).await;
    assert!(matches!(late, Err(Error::Unavailable(_))), "{late:?}");
    let manifest = b.metastore.refresh("logs").await.unwrap();
    assert!(manifest.splits.is_empty());
    // The same node writes to the new index with its new fields.
    a.metastore.refresh("logs").await.unwrap();
    assert!(a.ingest.mapper("logs").await.unwrap().field("status").is_none());
    let items = a.ingest_docs("logs", &[json!({ "_id": "a", "message": "hello" })]).await.unwrap();
    assert_eq!(items[0].outcome, Outcome::Created, "ids of the old index mean nothing here");
    assert_eq!(b.search.count("logs", None).await.unwrap(), 1);
    // Nothing of the failed write is left in the bucket.
    assert_eq!(a.storage.list("indexes/logs/splits", None).await.unwrap().len(), 1);
}

/// Documents go to the index there is, not to the one a node remembers.
#[tokio::test(flavor = "multi_thread")]
async fn documents_are_prepared_again_for_a_recreated_index() {
    let a = TestCluster::new();
    let b = TestCluster::on(a.storage.clone(), |_| {});
    let input = |raw: &str| vec![DocInput { id: Some("x".into()), raw: raw.into(), create: true }];
    a.create_index(logs_config("logs")).await;
    a.ingest.write("logs", input(r#"{"status": 1}"#)).await.unwrap();
    b.metastore.delete_index("logs").await.unwrap();
    let mut config = logs_config("logs");
    config.mapping.properties.get_mut("status").unwrap().field_type = ruskdb_common::FieldType::Keyword;
    b.create_index(config).await;
    // Valid for the new index only, so the old mapping refuses it unseen.
    let items = a.ingest.write("logs", input(r#"{"status": "open"}"#)).await.unwrap();
    assert_eq!(items[0].outcome, Outcome::Created, "{items:?}");
    assert_eq!(b.search_ids("logs", json!({ "query": { "term": { "status": "open" } } })).await, ["x"]);
    // Invalid for both: told so, once.
    let items = a.ingest.write("logs", input(r#"{"status": {}}"#)).await.unwrap();
    assert_eq!(items[0].outcome, Outcome::Invalid);

    b.metastore.delete_index("logs").await.unwrap();
    let gone = a.ingest.write("logs", input(r#"{"status": "open"}"#)).await;
    assert!(matches!(gone, Err(Error::NotFound(_))), "{gone:?}");
}

/// Counts taken from the term dictionary, which knows nothing of deletions.
#[tokio::test(flavor = "multi_thread")]
async fn counts_per_term_leave_out_replaced_documents() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let mut held: BTreeMap<usize, (Vec<String>, String)> = BTreeMap::new();
    for round in 0..6usize {
        let ids: Vec<usize> = (0..60).map(|i| (i * 7 + round * 31) % 200).collect();
        let docs: Vec<Value> = ids
            .iter()
            .map(|id| {
                // Uneven, with a value repeated within a document.
                let tag = |n: usize| format!("tag{:02}", (id * id + n * 13 + round * 5) % (3 + n * 20));
                let tags = vec![tag(0), tag(1), tag(1), tag(2)];
                let message = format!("word{} common word{}", (id + round) % 17, id % 5);
                let doc = json!({ "_id": format!("{id}"), "service": tags, "message": message });
                held.insert(*id, (tags, message));
                doc
            })
            .collect();
        cluster.ingest_docs("logs", &docs).await.unwrap();

        let mut tags: BTreeMap<String, u64> = BTreeMap::new();
        let mut words: BTreeMap<String, u64> = BTreeMap::new();
        for (own, message) in held.values() {
            own.iter().collect::<std::collections::BTreeSet<_>>().into_iter().for_each(|tag| {
                *tags.entry(tag.clone()).or_default() += 1;
            });
            message.split(' ').collect::<std::collections::BTreeSet<_>>().into_iter().for_each(|word| {
                *words.entry(word.to_string()).or_default() += 1;
            });
        }
        let mut ranked: Vec<(String, u64)> = tags.clone().into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for size in [5, 100] {
            let body =
                json!({ "size": 0, "aggs": { "t": { "terms": { "field": "service", "size": size } } } });
            let answer = cluster.search("logs", body).await.unwrap().aggregations.unwrap();
            let buckets: Vec<(String, u64)> = answer["t"]["buckets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| (b["key"].as_str().unwrap().to_string(), b["doc_count"].as_u64().unwrap()))
                .collect();
            assert_eq!(buckets, ranked[..size.min(ranked.len())], "round {round}, size {size}");
            assert_eq!(answer["t"]["doc_count_error_upper_bound"], 0);
        }
        for (field, prefix, expected) in [("service", "tag", &tags), ("message", "wor", &words)] {
            let response = cluster.search.suggest("logs", field, prefix, 100).await.unwrap();
            let found: BTreeMap<String, u64> =
                response.completions.into_iter().map(|c| (c.text, c.doc_count)).collect();
            let expected: BTreeMap<String, u64> = expected
                .iter()
                .filter(|(t, _)| t.starts_with(prefix))
                .map(|(t, n)| (t.clone(), *n))
                .collect();
            assert_eq!(found, expected, "round {round}: {field}");
        }
    }
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert!(manifest.num_deleted() > 0, "nothing was tested");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forced_merge_ends_while_documents_keep_being_replaced() {
    let cluster = std::sync::Arc::new(TestCluster::with(Default::default(), |ingest| {
        ingest.compaction = Some(MergePolicy::default());
        ingest.commit_interval = Duration::from_millis(2);
    }));
    cluster.create_index(logs_config("logs")).await;
    for round in 0..4 {
        write(&cluster, &[doc("hot", round), doc(&format!("cold{round}"), round)]).await;
    }
    let writer = tokio::spawn({
        let cluster = cluster.clone();
        async move {
            for status in 0..=i64::MAX {
                write(&cluster, &[doc("hot", status), doc(&format!("new{status}"), status)]).await;
            }
        }
    });
    for _ in 0..5 {
        let merged = tokio::time::timeout(Duration::from_secs(20), cluster.ingest.force_merge("logs")).await;
        merged.expect("ends").expect("without an error");
    }
    writer.abort();
}

/// Trouble writing the list of what was replaced: nothing is published, and
/// nothing is left behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_replacement_changes_and_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let storage = ruskdb_storage::Storage::from_uri(
        &format!("file://{}", dir.path().display()),
        ruskdb_storage::StorageOptions::default(),
    )
    .unwrap();
    let cluster = TestCluster::on(storage, |_| {});
    cluster.create_index(logs_config("logs")).await;
    write(&cluster, &[doc("a", 1), doc("b", 2)]).await;
    // A file where the folder should go.
    let blocked = dir.path().join("indexes/logs/deletes");
    std::fs::write(&blocked, b"in the way").unwrap();
    let failed = cluster.ingest_docs("logs", &[doc("a", 10)]).await;
    assert!(matches!(failed, Err(Error::Storage(_))), "{failed:?}");
    assert_holds(&cluster, &model(&[("a", 1), ("b", 2)]), "after the failure").await;
    assert_eq!(cluster.storage.list("indexes/logs/splits", None).await.unwrap().len(), 1);
    std::fs::remove_file(&blocked).unwrap();
    assert_eq!(write(&cluster, &[doc("a", 10)]).await, [Outcome::Updated]);
    assert_holds(&cluster, &model(&[("a", 10), ("b", 2)]), "after the repair").await;
}

/// A node may remember a list of deleted documents by name only, and find it
/// gone when it needs it.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_deletion_list_means_looking_again() {
    let a = TestCluster::new();
    let b = TestCluster::on(a.storage.clone(), |_| {});
    let input = |id: &str| {
        let mut source = doc(id, 7);
        source.as_object_mut().unwrap().remove("_id");
        vec![DocInput { id: Some(id.into()), raw: source.to_string(), create: false }]
    };
    b.create_index(logs_config("logs")).await;
    write(&b, &[doc("x", 1), doc("y", 1), doc("z", 1)]).await;
    write(&b, &[doc("x", 2)]).await;
    a.metastore.refresh("logs").await.unwrap();
    // Superseded by a longer list and removed.
    write(&b, &[doc("y", 2)]).await;
    let removed = ruskdb_ingest::collect_garbage(&b.storage, &b.metastore, "logs", Duration::ZERO).await;
    assert_eq!(removed.unwrap(), 1);
    assert_eq!(a.ingest.write("logs", input("z")).await.unwrap()[0].outcome, Outcome::Updated);
    assert_holds(&b, &model(&[("x", 2), ("y", 2), ("z", 7)]), "after the list was replaced").await;

    // Gone with the index.
    let c = TestCluster::on(a.storage.clone(), |_| {});
    c.metastore.refresh("logs").await.unwrap();
    b.metastore.delete_index("logs").await.unwrap();
    b.create_index(logs_config("logs")).await;
    assert_eq!(c.ingest.write("logs", input("z")).await.unwrap()[0].outcome, Outcome::Created);
    assert_eq!(b.search_ids("logs", json!({})).await, ["z"]);
}

/// A damaged list is read again, so repairing it is enough.
#[tokio::test(flavor = "multi_thread")]
async fn a_repaired_deletion_list_works_again() {
    let writer = TestCluster::new();
    writer.create_index(logs_config("logs")).await;
    write(&writer, &[doc("x", 1), doc("y", 1)]).await;
    write(&writer, &[doc("x", 2)]).await;
    let lists = writer.storage.list("indexes/logs/deletes", None).await.unwrap();
    let intact = writer.storage.get(&lists[0].path).await.unwrap().unwrap();
    writer.storage.put(&lists[0].path, intact.slice(..intact.len() / 2)).await.unwrap();

    let node = TestCluster::on(writer.storage.clone(), |c| c.compaction = Some(MergePolicy::default()));
    let merges = || node.ingest.force_merge("logs");
    assert!(node.search("logs", json!({})).await.is_err());
    assert!(node.ingest_docs("logs", &[doc("y", 2)]).await.is_err());
    assert!(merges().await.is_err());
    node.storage.put(&lists[0].path, intact).await.unwrap();
    assert_eq!(write(&node, &[doc("y", 2)]).await, [Outcome::Updated]);
    assert_holds(&node, &model(&[("x", 2), ("y", 2)]), "after the repair").await;
    merges().await.unwrap();
}

/// An index with fields few documents have, of several values or pieces.
async fn catalogue(policy: MergePolicy) -> TestCluster {
    let cluster = TestCluster::with(Default::default(), |c| c.compaction = Some(policy));
    let config = json!({
        "name": "logs",
        "format": 2,
        "analysis": {
            "filter": { "pieces": { "type": "word_delimiter_graph", "preserve_original": true } },
            "analyzer": { "part": { "tokenizer": "keyword", "filter": ["lowercase", "pieces"] } }
        },
        "mapping": { "properties": {
            "message": { "type": "text" },
            "status": { "type": "long" },
            "service": { "type": "keyword" },
            "part": { "type": "keyword", "fields": { "pieces": { "type": "text", "analyzer": "part" } } }
        } }
    });
    cluster.create_index(serde_json::from_value(config).unwrap()).await;
    cluster
}

fn item(i: usize) -> Value {
    let word = if i.is_multiple_of(10) { "valve" } else { "pipe" };
    let mut doc = json!({ "_id": format!("{i}"), "message": format!("item {word}"), "status": i });
    if i % 50 == 1 {
        doc["service"] = if i == 1 { json!(["summer", "sale"]) } else { json!("summer") };
        doc["part"] = json!(format!("AB-{i}-01"));
    }
    doc
}

/// What a few queries find in the catalogue, by id, and the scores.
async fn scores(cluster: &TestCluster) -> Vec<Vec<(String, f32)>> {
    let summer = json!({ "term": { "service": "summer" } });
    let queries = [
        summer.clone(),
        json!({ "match": { "part.pieces": "ab 51" } }),
        json!({ "bool": { "should": [
            summer, { "match": { "message": "valve" } }, { "match": { "part.pieces": "01" } }
        ] } }),
    ];
    let mut all = Vec::new();
    for query in queries {
        let hits = cluster.search("logs", json!({ "size": 1000, "query": query })).await.unwrap().hits;
        assert!(!hits.is_empty());
        let mut scores: Vec<_> = hits.into_iter().map(|h| (h.id, h.score.unwrap())).collect();
        scores.sort_by(|a, b| a.0.cmp(&b.0));
        all.push(scores);
    }
    all
}

/// Writing the same documents again and merging must not change how they
/// rank, however often.
#[tokio::test(flavor = "multi_thread")]
async fn scores_do_not_depend_on_history() {
    let docs: Vec<Value> = (0..400).map(item).collect();
    let few: Vec<Value> = docs.iter().filter(|doc| doc.get("service").is_some()).cloned().collect();
    // Segments of 150 documents, so that a merge also leaves some alone.
    let cluster = catalogue(MergePolicy { segment_target_docs: 150, ..Default::default() }).await;
    write(&cluster, &docs[..200]).await;
    write(&cluster, &docs[200..]).await;
    cluster.ingest.force_merge("logs").await.unwrap();
    let before = scores(&cluster).await;
    for round in 0..8 {
        write(&cluster, &few).await;
        cluster.ingest.force_merge("logs").await.unwrap();
        let manifest = cluster.metastore.refresh("logs").await.unwrap();
        assert_eq!((manifest.splits.len(), manifest.num_deleted()), (1, 0));
        assert_eq!(scores(&cluster).await, before, "round {round}");
    }

    // Nor may it matter later, when more is added and merged.
    let more: Vec<Value> = (400..600).map(item).collect();
    let (replaced, once) = (catalogue(Default::default()).await, catalogue(Default::default()).await);
    for cluster in [&replaced, &once] {
        write(cluster, &docs).await;
    }
    for _ in 0..3 {
        write(&replaced, &few).await;
        replaced.ingest.force_merge("logs").await.unwrap();
    }
    for cluster in [&replaced, &once] {
        write(cluster, &more).await;
        cluster.ingest.force_merge("logs").await.unwrap();
    }
    assert_eq!(scores(&replaced).await, scores(&once).await);
}

/// The splits a forced merge set out to merge can be gone when it gets to
/// them, together with their index.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_merge_survives_the_index_being_recreated() {
    let a = TestCluster::with(Default::default(), |c| c.compaction = Some(MergePolicy::default()));
    let b = TestCluster::on(a.storage.clone(), |_| {});
    for _ in 0..10 {
        a.create_index(logs_config("logs")).await;
        for i in 0..4 {
            write(&a, &[doc("same", i), doc(&format!("{i}"), i)]).await;
        }
        let merging = tokio::spawn({
            let ingest = a.ingest.clone();
            async move { ingest.force_merge("logs").await }
        });
        b.metastore.refresh("logs").await.unwrap();
        b.metastore.delete_index("logs").await.unwrap();
        b.create_index(logs_config("logs")).await;
        // Between the two there is no such index, which is a fair answer.
        let merged = merging.await.unwrap();
        assert!(matches!(merged, Ok(_) | Err(Error::NotFound(_))), "{merged:?}");
        b.metastore.delete_index("logs").await.unwrap();
        a.metastore.refresh("logs").await.unwrap_err();
    }
}
