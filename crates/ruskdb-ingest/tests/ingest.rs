//! The write path end to end, against in-memory object storage.

use std::time::Duration;

use ruskdb_common::Error;
use ruskdb_ingest::{Action, DocInput, PreparedBatch, Terms, Together, Update, Upsert};
use ruskdb_split::DocMapper;
use ruskdb_testkit::{LogGenerator, TestCluster, logs_config};
use serde_json::json;

fn mapper() -> DocMapper {
    DocMapper::new(&logs_config("logs")).unwrap()
}

#[test]
fn prepared_batch_keeps_input_order_and_reports_bad_documents() {
    let inputs = vec![
        DocInput { id: Some("a".into()), raw: r#"{"message":"ok","ts":10000}"#.into(), ..Default::default() },
        DocInput { id: Some("b".into()), raw: r#"{"status":"not a number"}"#.into(), ..Default::default() },
        DocInput { id: None, raw: "{ not json".into(), ..Default::default() },
        DocInput { id: None, raw: r#"{"message":"ok","ts":30000}"#.into(), ..Default::default() },
        DocInput { id: Some("e".into()), raw: "[1,2]".into(), ..Default::default() },
    ];
    let batch = PreparedBatch::new(&std::sync::Arc::new(mapper()), inputs);
    assert_eq!(batch.num_valid(), 2);
    assert_eq!(batch.items.len(), 5);
    assert_eq!(batch.items[0].id, "a");
    assert!(batch.items[0].error.is_none());
    assert!(batch.items[1].error.as_ref().unwrap().to_string().contains("status"));
    assert!(batch.items[2].error.as_ref().unwrap().to_string().contains("malformed JSON"));
    assert!(batch.items[3].error.is_none());
    assert!(batch.items[4].error.is_some());
    // Generated ids are unique and non-empty.
    assert!(!batch.items[2].id.is_empty() && batch.items[2].id != batch.items[3].id);
}

#[tokio::test(flavor = "multi_thread")]
async fn hits_that_are_equally_good_come_in_the_order_they_were_sent() {
    let cluster = TestCluster::with(Default::default(), |ingest| {
        ingest.writer_threads = 8;
        ingest.writer_memory_bytes = 128 << 20;
    });
    for round in 0..5 {
        let name = format!("logs-{round}");
        cluster.create_index(logs_config(&name)).await;
        let sent: Vec<String> = (0..100).map(|n| format!("{n}")).collect();
        let docs: Vec<_> = sent.iter().map(|id| json!({ "_id": id, "message": "all the same" })).collect();
        cluster.ingest_docs(&name, &docs).await.unwrap();
        for query in [json!({ "match_all": {} }), json!({ "match": { "message": "same" } })] {
            let found = cluster.search_ids(&name, json!({ "query": query, "size": 100 })).await;
            assert_eq!(found, sent, "{query}");
        }
    }
}

/// So do documents that updates write, and at least the first ones of a
/// request that keeps several threads busy.
#[tokio::test(flavor = "multi_thread")]
async fn updates_and_long_requests_keep_their_order() {
    let cluster = TestCluster::with(Default::default(), |ingest| {
        ingest.writer_threads = 4;
        ingest.writer_memory_bytes = 64 << 20;
    });
    let all = |size: usize| json!({ "query": { "match_all": {} }, "size": size });
    for round in 0..4 {
        let name = format!("logs-{round}");
        cluster.create_index(logs_config(&name)).await;
        let sent: Vec<String> = (0..100).map(|n| format!("{}", (n * 37 + round) % 100)).collect();
        let upsert = |id: &String| {
            let update = Update {
                script: None,
                upsert: Upsert::Changes,
                detect_noop: true,
                return_source: false,
                insert_if: None,
                finish: None,
            };
            let raw = r#"{"message":"new"}"#.to_string();
            DocInput { id: Some(id.clone()), raw, action: Action::Update(update), ..Default::default() }
        };
        cluster.ingest.write(&name, sent.iter().map(upsert).collect()).await.unwrap();
        assert_eq!(cluster.search_ids(&name, all(100)).await, sent);
        // One that is written again stands where it was written last.
        let again = format!("again-{round}");
        cluster.create_index(logs_config(&again)).await;
        let status =
            |(n, id): (usize, &String)| DocInput { raw: format!(r#"{{"status":{n}}}"#), ..upsert(id) };
        let twice = sent.iter().chain(&sent[..50]).enumerate().map(status);
        let items = cluster.ingest.write(&again, twice.collect()).await.unwrap();
        let first = items[0].seq_no;
        assert!(items.iter().zip(first..).all(|(item, seq_no)| item.seq_no == seq_no), "{items:?}");
        assert_eq!(cluster.search_ids(&again, all(100)).await, [&sent[50..], &sent[..50]].concat());

        let name = format!("many-{round}");
        cluster.create_index(logs_config(&name)).await;
        let sent: Vec<String> = (0..1000).map(|n| n.to_string()).collect();
        let docs: Vec<_> = sent.iter().map(|id| json!({ "_id": id, "message": "all the same" })).collect();
        cluster.ingest_docs(&name, &docs).await.unwrap();
        assert_eq!(cluster.search_ids(&name, all(100)).await, sent[..100]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn acknowledged_documents_are_in_the_manifest() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let lines = LogGenerator::new(1).docs(250);
    let items = cluster.ingest_lines("logs", lines).await.unwrap();
    assert_eq!(items.len(), 250);
    assert!(items.iter().all(|i| i.error.is_none()));

    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!(manifest.splits.len(), 1);
    let split = &manifest.splits[0];
    assert_eq!(split.num_docs, 250);
    assert!(split.footer_offset < split.size_bytes);
    // The generator starts at START_MS and never goes backwards.
    let (min, max) = split.time_range.unwrap();
    assert_eq!(min, LogGenerator::START_MS * 1000);
    assert!(max > min);
    // The split object exists and has the recorded size.
    let objects = cluster.storage.list("indexes/logs/splits", None).await.unwrap();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].size, split.size_bytes);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_share_one_commit() {
    let cluster = TestCluster::with(Default::default(), |c| c.commit_interval = Duration::from_millis(300));
    cluster.create_index(logs_config("logs")).await;
    // Warm the indexer so every request below lands in the same window.
    cluster.ingest.mapper("logs").await.unwrap();

    let mut generator = LogGenerator::new(2);
    let batches: Vec<Vec<String>> = (0..20).map(|_| generator.docs(10)).collect();
    let results =
        futures::future::join_all(batches.into_iter().map(|lines| cluster.ingest_lines("logs", lines))).await;
    assert!(results.iter().all(|r| r.as_ref().is_ok_and(|items| items.len() == 10)));

    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!(manifest.num_docs(), 200);
    assert_eq!(manifest.splits.len(), 1, "20 concurrent requests should group into one split");
}

#[tokio::test(flavor = "multi_thread")]
async fn size_trigger_commits_before_the_timer() {
    let cluster = TestCluster::with(Default::default(), |c| {
        c.commit_interval = Duration::from_secs(3600);
        c.max_batch_bytes = 1024;
    });
    cluster.create_index(logs_config("logs")).await;
    let lines = LogGenerator::new(3).docs(50); // far more than 1 KiB
    let started = std::time::Instant::now();
    cluster.ingest_lines("logs", lines).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(cluster.metastore.refresh("logs").await.unwrap().num_docs(), 50);
}

#[tokio::test(flavor = "multi_thread")]
async fn sequential_batches_make_separate_splits_with_distinct_ids() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::new(4);
    for _ in 0..4 {
        cluster.ingest_lines("logs", generator.docs(25)).await.unwrap();
    }
    let manifest = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!((manifest.splits.len(), manifest.num_docs()), (4, 100));
    let mut ids: Vec<&str> = manifest.splits.iter().map(|s| s.id.as_str()).collect();
    let in_manifest_order = ids.clone();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 4);
    assert_eq!(ids, in_manifest_order, "split ids sort by creation time");
    // Time ranges of consecutive splits do not overlap.
    for pair in manifest.splits.windows(2) {
        assert!(pair[0].time_range.unwrap().1 < pair[1].time_range.unwrap().0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_documents_do_not_block_valid_ones() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let items = cluster
        .ingest_docs(
            "logs",
            &[
                json!({ "_id": "good-1", "message": "fine", "ts": 10_000 }),
                json!({ "_id": "bad", "status": "oops" }),
                json!({ "_id": "good-2", "message": "also fine", "ts": 20_000 }),
            ],
        )
        .await
        .unwrap();
    assert_eq!(items.iter().map(|i| i.error.is_some()).collect::<Vec<_>>(), [false, true, false]);
    assert_eq!(cluster.metastore.refresh("logs").await.unwrap().num_docs(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_with_no_valid_documents_writes_nothing() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    let puts = cluster.storage.stats().puts;
    let items = cluster.ingest_docs("logs", &[json!({ "status": "x" })]).await.unwrap();
    assert!(items[0].error.is_some());
    assert!(cluster.ingest_lines("logs", Vec::new()).await.unwrap().is_empty());
    assert_eq!(cluster.storage.stats().puts, puts);
    assert_eq!(cluster.num_splits("logs").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_index_is_not_found() {
    let cluster = TestCluster::new();
    let result = cluster.ingest_lines("nope", vec!["{}".into()]).await;
    assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_flushes_pending_documents() {
    let cluster = TestCluster::with(Default::default(), |c| c.commit_interval = Duration::from_secs(3600));
    cluster.create_index(logs_config("logs")).await;
    let ingest = cluster.ingest.clone();
    let lines = LogGenerator::new(5).docs(30);
    let mapper = ingest.mapper("logs").await.unwrap();
    let pending = tokio::spawn({
        let ingest = ingest.clone();
        async move {
            let inputs: Vec<_> =
                lines.into_iter().map(|raw| DocInput { raw, ..Default::default() }).collect();
            ingest.ingest("logs", PreparedBatch::new(&mapper, inputs)).await
        }
    });
    // Give the batch time to reach the indexer, then shut down: the timer
    // is an hour away, so only the shutdown flush can commit it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    cluster.ingest.shutdown().await;
    assert_eq!(pending.await.unwrap().unwrap().len(), 30);
    assert_eq!(cluster.metastore.refresh("logs").await.unwrap().num_docs(), 30);
}

/// The interval is an hour, so nothing but the last of them begins it.
#[tokio::test(flavor = "multi_thread")]
async fn writes_that_belong_together_become_one_commit_at_once() {
    let cluster = TestCluster::with(Default::default(), |c| c.commit_interval = Duration::from_secs(3600));
    cluster.create_index(logs_config("logs")).await;
    let before = cluster.metastore.refresh("logs").await.unwrap().version;
    let together = Together::of(3);
    let write = |n: usize| {
        let docs = vec![DocInput { raw: format!("{{\"status\":{n}}}"), ..Default::default() }; n];
        cluster.ingest.write_on("logs", docs, Terms { together: Some(&together), ..Default::default() })
    };
    let (one, two, three) = tokio::join!(write(1), write(2), write(3));
    assert_eq!([one, two, three].map(|items| items.unwrap().len()), [1, 2, 3]);
    let after = cluster.metastore.refresh("logs").await.unwrap();
    assert_eq!((after.num_docs(), after.version), (6, before + 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn close_index_lets_a_recreated_index_use_its_new_mapping() {
    use ruskdb_common::FieldType;
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("logs")).await;
    cluster.ingest_docs("logs", &[json!({ "status": 1 })]).await.unwrap();

    cluster.ingest.close_index("logs").await;
    cluster.metastore.delete_index("logs").await.unwrap();
    cluster.create_index(ruskdb_testkit::index_config("logs", &[("status", FieldType::Keyword)], None)).await;
    // "abc" is only valid if the keyword mapping is in effect.
    let items = cluster.ingest_docs("logs", &[json!({ "status": "abc" })]).await.unwrap();
    assert!(items[0].error.is_none(), "{:?}", items[0].error);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_can_ingest_into_the_same_index() {
    let a = TestCluster::new();
    let b = TestCluster::on(a.storage.clone(), |_| {});
    a.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::new(6);
    for round in 0..6 {
        let node = if round % 2 == 0 { &a } else { &b };
        node.ingest_lines("logs", generator.docs(10)).await.unwrap();
    }
    let manifest = a.metastore.refresh("logs").await.unwrap();
    assert_eq!((manifest.splits.len(), manifest.num_docs()), (6, 60));
}

#[tokio::test(flavor = "multi_thread")]
async fn splits_have_one_segment_unless_configured_otherwise() {
    async fn cold_gets(single_segment: bool) -> u64 {
        let cluster = TestCluster::with(Default::default(), |c| {
            c.writer_threads = 4;
            c.writer_memory_bytes = 4 * (20 << 20);
            c.single_segment_splits = single_segment;
        });
        cluster.create_index(logs_config("logs")).await;
        cluster.ingest_lines("logs", LogGenerator::new(12).docs(4000)).await.unwrap();
        assert_eq!(cluster.metastore.refresh("logs").await.unwrap().num_docs(), 4000);
        cluster.storage.clear_cache();
        cluster.search.clear_readers(false).await;
        let before = cluster.storage.stats().gets;
        let found = cluster
            .search("logs", json!({ "query": { "term": { "level": "error" } }, "size": 0 }))
            .await
            .unwrap();
        assert!(found.total > 0);
        cluster.storage.stats().gets - before
    }
    // Four indexing threads produce several segments; merged into one, a
    // cold query makes no more requests than the multi-segment split.
    assert!(cold_gets(true).await <= cold_gets(false).await);
}
