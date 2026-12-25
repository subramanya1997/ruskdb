//! Merging splits and collecting garbage.

use std::time::Duration;

use ruskdb_common::Error;
use ruskdb_ingest::{MergeOptions, MergePolicy, Merges, collect_garbage, merge_splits};
use ruskdb_metastore::Manifest;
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

    let report = merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &before.splits,
        cluster.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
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
    cluster.search.clear_readers(false).await;
    let before = cluster.storage.stats().gets;
    let unmerged = cluster.search("logs", query.clone()).await.unwrap();
    let gets_unmerged = cluster.storage.stats().gets - before;

    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &splits,
        cluster.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
    .await
    .unwrap();

    cluster.storage.clear_cache();
    cluster.search.clear_readers(false).await;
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
    merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &splits[..2],
        cluster.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
    .await
    .unwrap();
    // A second compactor working from the stale list overlaps on one input.
    let result = merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &splits[1..],
        cluster.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
    .await;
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
    merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &splits,
        cluster.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
    .await
    .unwrap();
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
async fn a_quiet_index_is_consolidated_and_a_forced_merge_leaves_one_split() {
    // Tiers that never fire, so only the new paths can merge.
    let patient = MergePolicy { merge_factor: 100, max_merge_factor: 100, ..small_policy() };
    let cluster = TestCluster::with(Default::default(), |c| {
        c.compaction = Some(MergePolicy { target_docs: 10_000, ..patient.clone() });
        c.quiet_before_consolidating = Duration::from_millis(500);
    });
    cluster.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(11, 300);
    for _ in 0..6 {
        cluster.ingest_lines("logs", generator.docs(10)).await.unwrap();
    }

    // Left alone, the splits come together on their own.
    let mut splits = 6;
    for _ in 0..300 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        splits = cluster.num_splits("logs").await;
        if splits == 1 {
            break;
        }
    }
    assert_eq!(splits, 1);
    async fn total(cluster: &TestCluster) -> u64 {
        let all = json!({ "size": 0, "query": { "range": { "status": { "gte": 0 } } } });
        cluster.search("logs", all).await.unwrap().total
    }
    assert_eq!(total(&cluster).await, 60);

    // New writes add splits; an explicit merge does not wait for quiet.
    for _ in 0..3 {
        cluster.ingest_lines("logs", generator.docs(10)).await.unwrap();
    }
    // (The quiet merge may get there first; either way one split is left.)
    cluster.ingest.force_merge("logs").await.unwrap();
    assert_eq!(cluster.num_splits("logs").await, 1);
    assert_eq!(total(&cluster).await, 90);
    assert!(cluster.ingest.force_merge("logs").await.unwrap().is_empty());

    // All of them are counted, for as long as the index is there.
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    let merges = cluster.ingest.merges(&manifest);
    assert!(merges.done >= 2 && merges.docs >= 60 + 90 && merges.bytes > 0, "{merges:?}");
    assert!(merges.elapsed > Duration::ZERO);
    assert_eq!((merges.running, merges.running_docs, merges.running_bytes), (0, 0, 0));
    let another = Manifest { uuid: "another".into(), ..(*manifest).clone() };
    assert_eq!(cluster.ingest.merges(&another), Merges::default());
    cluster.ingest.close_index("logs").await;
    assert_eq!(cluster.ingest.merges(&manifest), Merges::default());
}

/// More splits than one merge reads at once still end as one.
#[tokio::test(flavor = "multi_thread")]
async fn one_forced_merge_is_enough_for_many_splits() {
    // Tiers so wide that nothing is merged before it is asked for.
    let patient = MergePolicy { merge_factor: 1000, max_merge_factor: 1000, ..MergePolicy::default() };
    let cluster = TestCluster::with(Default::default(), |c| c.compaction = Some(patient));
    cluster.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(5, 50);
    for _ in 0..70 {
        cluster.ingest_lines("logs", generator.docs(2)).await.unwrap();
    }
    assert_eq!(cluster.num_splits("logs").await, 70);
    cluster.ingest.force_merge("logs").await.unwrap();
    assert_eq!(cluster.num_splits("logs").await, 1);
    assert_eq!(cluster.search.count("logs", None).await.unwrap(), 140);
}

#[tokio::test(flavor = "multi_thread")]
async fn compaction_disabled_does_nothing() {
    let cluster = cluster_with_splits(12, 5).await;
    assert!(cluster.ingest.compact("logs").await.unwrap().is_empty());
    assert_eq!(cluster.num_splits("logs").await, 12);
}

/// The inputs of a merge are removed after it, so damage must not be carried on.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_split_is_not_merged() {
    let cluster = cluster_with_splits(2, 200).await;
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    let key = ruskdb_metastore::split_key("logs", &splits[0].id);
    let intact = cluster.storage.get(&key).await.unwrap().unwrap();
    let merge = || {
        merge_splits(
            &cluster.storage,
            &cluster.metastore,
            "logs",
            &splits,
            cluster.scratch_dir(),
            MergeOptions::new(1_000_000),
        )
    };
    // All but `meta.json`, the one file without a checksum. It comes last.
    let table = intact.len() - 8;
    let length = u32::from_le_bytes(intact[table..table + 4].try_into().unwrap()) as usize;
    let footer: serde_json::Value = serde_json::from_slice(&intact[table - length..table]).unwrap();
    let meta = footer["files"].as_array().unwrap().last().unwrap();
    assert_eq!(meta["name"], "meta.json");
    let checked = meta["start"].as_u64().unwrap() as usize;
    let mut merged = Vec::new();
    for part in 0..60 {
        let mut damaged = intact.to_vec();
        let at = checked * part / 60;
        damaged[at] ^= 1;
        cluster.storage.put(&key, damaged.into()).await.unwrap();
        if merge().await.is_ok() {
            merged.push(at);
        }
    }
    assert!(merged.is_empty(), "merged in spite of a damaged byte at {merged:?}");
    cluster.storage.put(&key, intact).await.unwrap();
    merge().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn merging_a_missing_split_object_fails_cleanly() {
    let cluster = cluster_with_splits(2, 10).await;
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    cluster.storage.delete(&ruskdb_metastore::split_key("logs", &splits[0].id)).await.unwrap();
    let result = merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &splits,
        cluster.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
    .await;
    // Not `NotFound`, which would say that there is no such index.
    assert!(matches!(result, Err(Error::Storage(_))));
    assert_eq!(cluster.num_splits("logs").await, 2, "manifest untouched");
}

#[tokio::test(flavor = "multi_thread")]
async fn merged_splits_keep_segments_near_the_target_size() {
    let cluster = cluster_with_splits(6, 50).await;
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    let query = json!({ "query": { "term": { "level": "info" } }, "size": 0 });
    let before = cluster.search("logs", query.clone()).await.unwrap().total;
    let newest_before = cluster.search_ids("logs", json!({ "sort": [{ "ts": "desc" }], "size": 20 })).await;

    // Six 50-document segments with a 120-document target: two groups of three.
    merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &splits,
        cluster.scratch_dir(),
        MergeOptions::new(120),
    )
    .await
    .unwrap();
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!((manifest.splits.len(), manifest.num_docs()), (1, 300));

    let key = ruskdb_metastore::split_key("logs", &manifest.splits[0].id);
    let object = cluster.storage.get(&key).await.unwrap().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let target = ruskdb_split::ScratchDirectory::open(dir.path()).unwrap();
    let meta = ruskdb_split::unpack_split(&object, manifest.splits[0].footer_offset, &target).unwrap().meta;
    let meta: serde_json::Value = serde_json::from_slice(&meta).unwrap();
    let sizes: Vec<u64> =
        meta["segments"].as_array().unwrap().iter().map(|s| s["max_doc"].as_u64().unwrap()).collect();
    assert_eq!(sizes, [150, 150]);

    // Same answers from two segments as from six splits.
    assert_eq!(cluster.search("logs", query).await.unwrap().total, before);
    let newest_after = cluster.search_ids("logs", json!({ "sort": [{ "ts": "desc" }], "size": 20 })).await;
    assert_eq!(newest_after, newest_before);
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_valued_fields_are_recorded_and_survive_merges() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    cluster.ingest_docs("logs", &[json!({ "level": "info", "status": 1 })]).await.unwrap();
    cluster.ingest_docs("logs", &[json!({ "level": ["a", "b"], "status": [7] })]).await.unwrap();
    cluster.ingest_docs("logs", &[json!({ "service": ["x", null, "y"], "status": [1, 2] })]).await.unwrap();
    let splits = cluster.metastore.refresh("logs").await.unwrap().splits.clone();
    let recorded: Vec<Vec<String>> = splits.iter().map(|s| s.multi_valued_fields.clone().unwrap()).collect();
    assert_eq!(
        recorded,
        [vec![], vec!["level".to_string()], vec!["service".to_string(), "status".to_string()]]
    );

    merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "logs",
        &splits,
        cluster.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
    .await
    .unwrap();
    let merged = cluster.metastore.refresh("logs").await.unwrap().splits[0].clone();
    assert_eq!(merged.multi_valued_fields, Some(vec!["level".into(), "service".into(), "status".into()]));
    assert!(merged.is_single_valued("ok") && !merged.is_single_valued("status"));
    // Counting must stay exact on the merged split: one document holds both 1 and 2.
    let total = cluster
        .search("logs", json!({ "query": { "terms": { "status": [1, 2] } }, "size": 0 }))
        .await
        .unwrap()
        .total;
    assert_eq!(total, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn consolidation_waits_for_writes_to_stop() {
    // A quiet period no test run reaches: only the explicit call can merge.
    let cluster = TestCluster::with(Default::default(), |c| {
        c.compaction = Some(MergePolicy { merge_factor: 100, max_merge_factor: 100, ..small_policy() });
        c.quiet_before_consolidating = Duration::from_secs(3600);
    });
    cluster.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(11, 300);
    for _ in 0..4 {
        cluster.ingest_lines("logs", generator.docs(10)).await.unwrap();
    }
    cluster.ingest.consolidate_if_quiet("logs").await.unwrap();
    assert_eq!(cluster.num_splits("logs").await, 4);
}
