//! Local split copies (the disk tier) and capped hit counts.

use std::sync::Arc;

use ruskdb_ingest::{MergeOptions, merge_splits};
use ruskdb_search::Hit;
use ruskdb_split::SplitCache;
use ruskdb_testkit::{LogGenerator, TestCluster, logs_config};
use serde_json::{Value, json};

async fn logs(
    cluster: &TestCluster,
    splits: usize,
    docs_per_split: usize,
    vocabulary: usize,
) -> LogGenerator {
    cluster.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(11, vocabulary);
    for _ in 0..splits {
        cluster.ingest_lines("logs", generator.docs(docs_per_split)).await.unwrap();
    }
    generator
}

fn queries(generator: &LogGenerator) -> Vec<Value> {
    let word = |rank: usize| generator.word(rank).to_owned();
    vec![
        json!({ "query": { "match": { "message": word(0) } } }),
        json!({ "query": { "match": { "message": format!("{} {}", word(1), word(7)) } }, "size": 25 }),
        json!({ "query": { "match_phrase": { "message": format!("{} {}", word(0), word(1)) } } }),
        json!({ "query": { "term": { "level": "error" } }, "sort": [{ "ts": "desc" }] }),
        json!({ "sort": [{ "latency_ms": "asc" }], "size": 5 }),
        json!({ "sort": [{ "latency_ms": "desc" }], "size": 700 }),
        json!({ "size": 0, "aggs": { "by": { "terms": { "field": "service" } } } }),
        json!({ "query": { "terms": { "status": [500, 503] } }, "size": 0 }),
    ]
}

/// Everything a response says, apart from how long it took.
async fn answers(cluster: &TestCluster, queries: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for query in queries {
        let response = cluster.search("logs", query.clone()).await.unwrap();
        let source = |hit: &Hit| hit.source.as_ref().map(|source| source.get().to_owned());
        let hits: Vec<Value> =
            response.hits.iter().map(|h| json!([h.id, h.score, h.sort, source(h)])).collect();
        out.push(json!({ "total": response.total, "hits": hits, "aggs": response.aggregations }));
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn local_copies_give_the_same_answers_without_reading_the_bucket() {
    let cluster = TestCluster::with_split_cache(1 << 30);
    let generator = logs(&cluster, 3, 300, 60).await;
    let cache = cluster.split_cache.clone().unwrap();
    // Splits built on this node are kept as they are uploaded.
    assert_eq!(cache.stats().splits, 3);
    let queries = queries(&generator);

    // From the bucket: local copies set aside, nothing cached.
    cluster.storage.clear_cache();
    cluster.search.clear_readers(true).await;
    let from_bucket = answers(&cluster, &queries).await;
    assert!(cluster.storage.stats().get_bytes > 0);

    // From local copies: readers reopened, block cache empty.
    cluster.storage.clear_cache();
    cluster.search.resume_local().await;
    let before = cluster.storage.stats().get_bytes;
    let first = cluster.search("logs", queries[0].clone()).await.unwrap();
    assert_eq!(first.stats.splits_opened, 0, "a local split needs no request to open");
    let from_local = answers(&cluster, &queries).await;
    assert_eq!(cluster.storage.stats().get_bytes, before, "local reads fetched from the bucket");
    assert_eq!(from_local, from_bucket);
}

#[tokio::test(flavor = "multi_thread")]
async fn maintenance_keeps_the_newest_splits_that_fit_and_drops_dead_ones() {
    let writer = TestCluster::new();
    let generator = logs(&writer, 4, 200, 60).await;
    let manifest = writer.metastore.refresh("logs").await.unwrap();
    let sizes: Vec<u64> = manifest.splits.iter().map(|s| s.size_bytes).collect();

    // A search node over the same bucket with room for about two and a half
    // splits.
    let budget = sizes.iter().sum::<u64>() * 5 / 8;
    let dir = tempfile::tempdir().unwrap();
    let cache = SplitCache::open(dir.path(), budget).unwrap();
    let handle = cache.clone();
    let reader = TestCluster::on(writer.storage.clone(), move |ingest| ingest.split_cache = Some(handle));

    let loaded = reader.search.prewarm("logs").await.unwrap();
    assert_eq!(loaded, 2);
    assert!(cache.stats().bytes <= budget);
    let mut newest: Vec<_> = manifest.splits.iter().collect();
    newest.sort_by_key(|s| std::cmp::Reverse(s.time_range.unwrap().1));
    let mut expected: Vec<String> = newest[..2].iter().map(|s| s.id.clone()).collect();
    expected.sort();
    let mut held: Vec<String> = cache.held("logs").into_iter().map(|(id, _)| id).collect();
    held.sort();
    assert_eq!(held, expected);
    // A second round has nothing to do.
    assert_eq!(reader.search.prewarm("logs").await.unwrap(), 0);

    // Mixed local and remote splits answer like an all-remote node.
    let queries = queries(&generator);
    assert_eq!(answers(&reader, &queries).await, answers(&writer, &queries).await);

    // The writer merges everything into one split too large for the budget:
    // the copies of the merged-away splits go, and queries still work.
    merge_splits(
        &writer.storage,
        &writer.metastore,
        "logs",
        &manifest.splits,
        writer.scratch_dir(),
        MergeOptions::new(1_000_000),
    )
    .await
    .unwrap();
    reader.search.prewarm("logs").await.unwrap();
    assert_eq!(cache.stats().splits, 0);
    assert_eq!(answers(&reader, &queries).await, answers(&writer, &queries).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_node_reuses_local_files() {
    let writer = TestCluster::new();
    logs(&writer, 2, 100, 40).await;
    let dir = tempfile::tempdir().unwrap();
    let open = |cache: Arc<SplitCache>| {
        TestCluster::on(writer.storage.clone(), move |ingest| ingest.split_cache = Some(cache))
    };

    let first = open(SplitCache::open(dir.path(), 1 << 30).unwrap());
    assert_eq!(first.search.prewarm("logs").await.unwrap(), 2);
    drop(first);

    let second = open(SplitCache::open(dir.path(), 1 << 30).unwrap());
    let before = second.storage.stats().get_bytes;
    assert_eq!(second.search.prewarm("logs").await.unwrap(), 0, "nothing to download again");
    let response = second.search("logs", json!({})).await.unwrap();
    assert_eq!((response.total, response.stats.splits_opened), (200, 0));
    // Only the manifest was read.
    assert!(second.storage.stats().get_bytes - before < 4096);
}

#[tokio::test(flavor = "multi_thread")]
async fn hit_counts_are_capped_only_where_counting_is_extra_work() {
    let cluster = TestCluster::new();
    // One split: the limit applies to each split's own count.
    let generator = logs(&cluster, 1, 12_000, 30).await;
    let any_of = format!("{} {} {}", generator.word(0), generator.word(1), generator.word(2));
    let union = |extra: Value| {
        let mut body = json!({ "query": { "match": { "message": any_of } } });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };

    let exact = cluster.search("logs", union(json!({ "track_total_hits": true }))).await.unwrap();
    assert!(exact.total > 10_000, "the fixture should exceed the default cap, got {}", exact.total);
    assert!(!exact.total_is_lower_bound);
    let ids = |r: &ruskdb_search::SearchResponse| r.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>();

    // The default: at least 10,000, same hits.
    let default = cluster.search("logs", union(json!({}))).await.unwrap();
    assert_eq!((default.total, default.total_is_lower_bound), (10_000, true));
    assert_eq!(ids(&default), ids(&exact));
    assert_eq!(default.to_json()["hits"]["total"], json!({ "value": 10_000, "relation": "gte" }));

    let capped = cluster.search("logs", union(json!({ "track_total_hits": 100 }))).await.unwrap();
    assert_eq!((capped.total, capped.total_is_lower_bound), (100, true));
    let untracked = cluster.search("logs", union(json!({ "track_total_hits": false }))).await.unwrap();
    assert!(untracked.total_untracked);
    assert_eq!(ids(&untracked), ids(&exact));

    // A limit the matches do not reach leaves the count exact.
    let roomy = cluster.search("logs", union(json!({ "track_total_hits": 1_000_000 }))).await.unwrap();
    assert_eq!((roomy.total, roomy.total_is_lower_bound), (exact.total, false));

    // Counts that cost nothing stay exact unless there is a limit: one term,
    // everything, a set of values, and the count endpoint.
    for query in [
        json!({ "query": { "match": { "message": generator.word(0) } } }),
        json!({ "query": { "term": { "level": "info" } } }),
        json!({}),
        json!({ "query": { "terms": { "status": [200, 500] } } }),
    ] {
        let with = |limit: Value| {
            let mut body = query.clone();
            body["track_total_hits"] = limit;
            body
        };
        let exact = cluster.search("logs", with(true.into())).await.unwrap().total;
        assert!(exact > 10, "{query}");
        for (body, expected) in [(query.clone(), (exact, false)), (with(10.into()), (10, true))] {
            let found = cluster.search("logs", body.clone()).await.unwrap();
            assert_eq!((found.total, found.total_is_lower_bound), expected, "{body}");
        }
    }
    let counted =
        cluster.search.count("logs", Some(json!({ "match": { "message": any_of } }))).await.unwrap();
    assert_eq!(counted, exact.total);

    let bad = cluster.search("logs", json!({ "track_total_hits": "many" })).await;
    assert!(bad.is_err());
}
