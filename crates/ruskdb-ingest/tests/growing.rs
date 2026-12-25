//! Mappings that grow with what documents bring.

use std::time::Duration;

use ruskdb_common::{CURRENT_FORMAT, Error, IndexConfig, Mapping};
use ruskdb_ingest::{Action, DocInput, MergeOptions, Outcome, Update, Upsert, merge_splits};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

fn config(mapping: Value) -> IndexConfig {
    IndexConfig {
        name: "things".into(),
        mapping: Mapping::from_request(&mapping).unwrap(),
        format: CURRENT_FORMAT,
        ..Default::default()
    }
}

async fn with_mapping(mapping: Value) -> TestCluster {
    let cluster = TestCluster::new();
    cluster.create_index(config(mapping)).await;
    cluster
}

async fn mapping(cluster: &TestCluster) -> Value {
    json!(cluster.metastore.refresh("things").await.unwrap().config.mapping)
}

/// Writes the documents as one batch, all of which must be fine.
async fn write(cluster: &TestCluster, docs: &[Value]) {
    let items = cluster.ingest_docs("things", docs).await.unwrap();
    assert!(items.iter().all(|item| item.error.is_none()), "{items:?}");
}

async fn found(cluster: &TestCluster, query: Value) -> Vec<String> {
    let mut ids = cluster.search_ids("things", json!({ "query": query })).await;
    ids.sort();
    ids
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_define_the_fields_they_bring() {
    let a = with_mapping(json!({})).await;
    let b = TestCluster::on(a.storage.clone(), |_| {});
    write(&a, &[json!({ "_id": "1", "name": "Ball Valve", "size": { "mm": 20 } })]).await;
    // Another node adds fields to those, and its own.
    let more =
        json!({ "_id": "2", "name": "Gate valve", "size": { "in": 0.5 }, "made": "2026-02-03", "new": true });
    write(&b, &[more]).await;
    let text = json!({ "type": "text", "fields": { "keyword": { "type": "keyword", "ignore_above": 256 } } });
    let expected = json!({ "properties": {
        "name": text, "new": { "type": "boolean" }, "made": { "type": "date" },
        "size": { "properties": { "mm": { "type": "long" }, "in": { "type": "float" } } },
    }});
    assert_eq!(mapping(&a).await, expected);
    // The first node had the first split open with fewer fields.
    for cluster in [&a, &b] {
        for (query, ids) in [
            (json!({ "match": { "name": "valve" } }), vec!["1", "2"]),
            (json!({ "term": { "name.keyword": "Ball Valve" } }), vec!["1"]),
            (json!({ "range": { "size.in": { "gte": 0.5 } } }), vec!["2"]),
            (json!({ "range": { "size.mm": { "lte": 20 } } }), vec!["1"]),
            (json!({ "exists": { "field": "size" } }), vec!["1", "2"]),
            (json!({ "exists": { "field": "made" } }), vec!["2"]),
            (json!({ "bool": { "must_not": { "exists": { "field": "new" } } } }), vec!["1"]),
            (json!({ "term": { "size.cm": 2 } }), vec![]),
        ] {
            assert_eq!(found(cluster, query.clone()).await, ids, "{query}");
        }
        let sorted = json!({ "sort": [{ "size.in": "asc" }] });
        assert_eq!(cluster.search_ids("things", sorted).await, ["2", "1"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn splits_from_before_and_after_are_merged() {
    let cluster = with_mapping(json!({})).await;
    write(&cluster, &[json!({ "_id": "1", "a": "one two" }), json!({ "_id": "2", "a": "two" })]).await;
    write(&cluster, &[json!({ "_id": "3", "a": "two", "b": "two three", "n": 5 })]).await;
    write(&cluster, &[json!({ "_id": "4", "b": "three", "c": { "d": "two" }, "n": 7 })]).await;
    let queries = [
        json!({ "match": { "a": "two" } }),
        json!({ "match": { "b": "three" } }),
        json!({ "match": { "c.d": "two" } }),
        json!({ "multi_match": { "query": "two", "fields": ["a", "b", "c.d"] } }),
        json!({ "range": { "n": { "gt": 5 } } }),
        json!({ "exists": { "field": "b" } }),
    ];
    let mut before = Vec::new();
    for query in &queries {
        before.push(found(&cluster, query.clone()).await);
    }
    assert_eq!(
        before,
        [vec!["1", "2", "3"], vec!["3", "4"], vec!["4"], vec!["1", "2", "3", "4"], vec!["4"], vec!["3", "4"]]
    );
    // In either order, the one with the fewest fields first or last.
    for newest_first in [false, true] {
        let mut splits = cluster.metastore.refresh("things").await.unwrap().splits.clone();
        if newest_first {
            write(&cluster, &[json!({ "_id": "5", "e": "five" })]).await;
            splits = cluster.metastore.refresh("things").await.unwrap().splits.clone();
            splits.reverse();
        }
        let options = MergeOptions::new(1_000_000);
        let (storage, dir) = (&cluster.storage, cluster.scratch_dir());
        merge_splits(storage, &cluster.metastore, "things", &splits, dir, options).await.unwrap();
        assert_eq!(cluster.num_splits("things").await, 1);
        for (query, ids) in queries.iter().zip(&before) {
            assert_eq!(&found(&cluster, query.clone()).await, ids, "{query}");
        }
    }
    assert_eq!(found(&cluster, json!({ "match": { "e": "five" } })).await, ["5"]);
    // Whoever has not looked since finds the same.
    let fresh = TestCluster::on(cluster.storage.clone(), |_| {});
    assert_eq!(found(&fresh, queries[3].clone()).await, before[3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_define_fields_too() {
    let cluster = with_mapping(json!({ "properties": { "n": { "type": "long" } } })).await;
    write(&cluster, &[json!({ "_id": "1", "n": 1 })]).await;
    let update = |id: &str, doc: Value, upsert: Upsert| DocInput {
        id: Some(id.into()),
        raw: doc.to_string(),
        action: Action::Update(Update { upsert, ..Default::default() }),
        ..Default::default()
    };
    let items = cluster
        .ingest
        .write(
            "things",
            vec![
                update("1", json!({ "o": { "k": "added" } }), Upsert::No),
                update("2", json!({}), Upsert::Document(json!({ "first": "time" }).to_string())),
            ],
        )
        .await
        .unwrap();
    assert_eq!(items.iter().map(|i| i.outcome).collect::<Vec<_>>(), [Outcome::Updated, Outcome::Created]);
    assert_eq!(found(&cluster, json!({ "match": { "o.k": "added" } })).await, ["1"]);
    assert_eq!(found(&cluster, json!({ "match": { "first": "time" } })).await, ["2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mapping_only_grows_so_far() {
    let cluster = TestCluster::new();
    let mut small = config(json!({ "properties": { "n": { "type": "long" } } }));
    small.settings.insert("mapping.total_fields.limit".into(), "3".into());
    cluster.create_index(small).await;
    let docs = [
        json!({ "_id": "1", "a": 1, "b": 1 }),
        json!({ "_id": "2", "n": 1, "c": 1 }),
        json!({ "_id": "3", "n": 2 }),
        json!({ "_id": "4", "b": 3 }),
    ];
    let items = cluster.ingest_docs("things", &docs).await.unwrap();
    let outcomes: Vec<Outcome> = items.iter().map(|item| item.outcome).collect();
    assert_eq!(outcomes, [Outcome::Created, Outcome::Invalid, Outcome::Created, Outcome::Created]);
    let Some(Error::Problem(problem)) = &items[1].error else { panic!("{items:?}") };
    assert_eq!(problem.reason, "failed to parse: Limit of total fields [3] has been exceeded");
    assert_eq!(found(&cluster, json!({ "match_all": {} })).await, ["1", "3", "4"]);
}

/// Many writers bring fields of their own at the same time, on two nodes.
#[tokio::test(flavor = "multi_thread")]
async fn a_mapping_grows_under_concurrent_writes() {
    let a = with_mapping(json!({})).await;
    let b = TestCluster::on(a.storage.clone(), |_| {});
    let (a, b) = (std::sync::Arc::new(a), std::sync::Arc::new(b));
    let mut writers = Vec::new();
    for writer in 0..12 {
        let cluster = if writer % 2 == 0 { a.clone() } else { b.clone() };
        writers.push(tokio::spawn(async move {
            for round in 0..5 {
                let id = format!("{writer}-{round}");
                let field = format!("f{}", (writer + round) % 8);
                write(&cluster, &[json!({ "_id": id, "all": "x", field: writer })]).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }));
    }
    for writer in writers {
        writer.await.unwrap();
    }
    let fresh = TestCluster::on(a.storage.clone(), |_| {});
    for cluster in [&*a, &*b, &fresh] {
        assert_eq!(
            cluster.search.count("things", Some(json!({ "match": { "all": "x" } }))).await.unwrap(),
            60
        );
        let mut each = 0;
        for field in 0..8 {
            let query = json!({ "exists": { "field": format!("f{field}") } });
            each += cluster.search.count("things", Some(query)).await.unwrap();
        }
        assert_eq!(each, 60);
    }
}
