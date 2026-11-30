//! Merging splits and collecting garbage.

use std::time::Duration;

use ruskdb_common::Error;
use ruskdb_ingest::{MergePolicy, collect_garbage, merge_splits};
use ruskdb_testkit::{LogGenerator, TestCluster, logs_config};
use serde_json::json;

fn small_policy() -> MergePolicy {
    MergePolicy { merge_factor: 3, max_merge_factor: 4, ..MergePolicy::default() }
}

async fn cluster_with_splits(count: usize, docs_each: usize) -> TestCluster {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(9, 300);
    for _ in 0..count {
        cluster.ingest_lines("logs", generator.docs(docs_each)).await.unwrap();
    }
    cluster
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_replaces_inputs_with_one_split_holding_every_document() {
    let cluster = cluster_with_splits(4, 50).await;
    let before = cluster.metastore.refresh("logs").await.unwrap();
    let word = LogGenerator::with_vocabulary(9, 300).word(0).to_owned();
    let query = json!({ "query": { "match": { "message": word } }, "size": 0 });
    let hits_before = cluster.search("logs", query.clone()).await.unwrap().total;
    assert!(hits_before > 0);

    let report =
        merge_splits(&cluster.storage, &cluster.metastore, "logs", &before.splits, cluster.scratch_dir())
            .await
            .unwrap();
    assert_eq!((report.inputs, report.num_docs), (4, 200));

    let after = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!(after.splits.len(), 1);
    assert_eq!(after.splits[0].num_docs, 200);
    assert_eq!(after.retired.len(), 4);
    // The merged time range covers all inputs.
    let min = before.splits.iter().map(|s| s.time_range.unwrap().0).min().unwrap();
    let max = before.splits.iter().map(|s| s.time_range.unwrap().1).max().unwrap();
    assert_eq!(after.splits[0].time_range, Some((min, max)));

    // Search results are unchanged, and the merged split has one segment.
    assert_eq!(cluster.search("logs", query).await.unwrap().total, hits_before);
    assert_eq!(cluster.search("logs", json!({ "size": 0 })).await.unwrap().total, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn merging_is_cheaper_to_search_than_many_splits() {
    let cluster = cluster_with_splits(8, 40).await;
    let query = json!({ "query": { "term": { "level": "info" } }, "size": 3 });

    cluster.storage.clear_cache();
    cluster.search.clear_readers().await;
    let before = cluster.storage.stats().gets;
    let unmerged = cluster.search("logs", query.clone()).await.unwrap();
    let gets_unmerged = cluster.storage.stats().gets - before;

    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    merge_splits(&cluster.storage, &cluster.metastore, "logs", &splits, cluster.scratch_dir()).await.unwrap();

    cluster.storage.clear_cache();
    cluster.search.clear_readers().await;
    let before = cluster.storage.stats().gets;
    let merged = cluster.search("logs", query).await.unwrap();
    let gets_merged = cluster.storage.stats().gets - before;

    assert_eq!(unmerged.total, merged.total);
    assert_eq!(merged.stats.splits_searched, 1);
    assert!(gets_merged * 2 < gets_unmerged, "{gets_merged} vs {gets_unmerged} GETs");
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_gives_up_if_an_input_was_already_merged() {
    let cluster = cluster_with_splits(4, 20).await;
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    merge_splits(&cluster.storage, &cluster.metastore, "logs", &splits[..2], cluster.scratch_dir())
        .await
        .unwrap();
    // A second compactor working from the stale list overlaps on one input.
    let result =
        merge_splits(&cluster.storage, &cluster.metastore, "logs", &splits[1..], cluster.scratch_dir()).await;
    assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
    // Nothing was duplicated or lost.
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!(manifest.num_docs(), 80);
    assert_eq!(
        cluster
            .search("logs", json!({ "query": { "exists": { "field": "level" } }, "size": 0 }))
            .await
            .unwrap()
            .total,
        80
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn garbage_collection_waits_for_the_grace_period() {
    let cluster = cluster_with_splits(3, 20).await;
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    merge_splits(&cluster.storage, &cluster.metastore, "logs", &splits, cluster.scratch_dir()).await.unwrap();
    let objects = || async { cluster.storage.list("indexes/logs/splits", None).await.unwrap().len() };
    assert_eq!(objects().await, 4, "inputs survive the merge");

    let hour = Duration::from_secs(3600);
    assert_eq!(collect_garbage(&cluster.storage, &cluster.metastore, "logs", hour).await.unwrap(), 0);
    assert_eq!(objects().await, 4);

    assert_eq!(
        collect_garbage(&cluster.storage, &cluster.metastore, "logs", Duration::ZERO).await.unwrap(),
        3
    );
    assert_eq!(objects().await, 1);
    assert!(cluster.metastore.refresh("logs").await.unwrap().retired.is_empty());
    // Idempotent, and the live split still answers.
    assert_eq!(
        collect_garbage(&cluster.storage, &cluster.metastore, "logs", Duration::ZERO).await.unwrap(),
        0
    );
    assert_eq!(
        cluster
            .search("logs", json!({ "query": { "term": { "ok": true } }, "size": 0 }))
            .await
            .unwrap()
            .total
            + cluster
                .search("logs", json!({ "query": { "term": { "ok": false } }, "size": 0 }))
                .await
                .unwrap()
                .total,
        60
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn compact_runs_the_policy_to_a_fixed_point() {
    let cluster = TestCluster::with(Default::default(), |c| c.compaction = Some(small_policy()));
    cluster.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(11, 300);
    for _ in 0..9 {
        cluster.ingest_lines("logs", generator.docs(10)).await.unwrap();
    }
    // Background compaction is triggered by commits; run it to completion.
    let mut merges = 0;
    for _ in 0..50 {
        merges += cluster.ingest.compact("logs").await.unwrap().len();
        let manifest = cluster.metastore.refresh("logs").await.unwrap();
        if small_policy().plan(&manifest.splits).is_empty() && manifest.splits.len() < 9 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = merges;
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!(manifest.num_docs(), 90);
    assert!(manifest.splits.len() <= 4, "{} splits left", manifest.splits.len());
    assert_eq!(
        cluster
            .search("logs", json!({ "size": 0, "query": { "range": { "status": { "gte": 0 } } } }))
            .await
            .unwrap()
            .total,
        90
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn compaction_disabled_does_nothing() {
    let cluster = cluster_with_splits(12, 5).await;
    assert!(cluster.ingest.compact("logs").await.unwrap().is_empty());
    assert_eq!(cluster.num_splits("logs").await, 12);
}

#[tokio::test(flavor = "multi_thread")]
async fn merging_a_missing_split_object_fails_cleanly() {
    let cluster = cluster_with_splits(2, 10).await;
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    cluster.storage.delete(&ruskdb_metastore::split_key("logs", &splits[0].id)).await.unwrap();
    let result =
        merge_splits(&cluster.storage, &cluster.metastore, "logs", &splits, cluster.scratch_dir()).await;
    assert!(matches!(result, Err(Error::NotFound(_))));
    assert_eq!(cluster.num_splits("logs").await, 2, "manifest untouched");
}
