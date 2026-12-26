//! Scrolls and points in time: every page is of the indexes as they were
//! when it began, whichever node answers and whatever has happened since.

use std::time::Duration;

use ruskdb_common::{Error, FieldType, Problem};
use ruskdb_ingest::collect_garbage;
use ruskdb_metastore::{Manifest, Metastore};
use ruskdb_search::{Params, SearchConfig, SearchRequest, SearchResponse, SearchService};
use ruskdb_testkit::{TestCluster, index_config};
use serde_json::{Value, json};

const MINUTE: Option<Duration> = Some(Duration::from_secs(60));

/// Two nodes on one bucket, and two indexes that hold `n` for different
/// kinds of numbers. Many documents rank the same.
async fn nodes() -> [TestCluster; 2] {
    let first = TestCluster::new();
    let second = TestCluster::on(first.storage.clone(), |_| {});
    for (index, number) in [("whole", FieldType::Long), ("parts", FieldType::Double)] {
        let fields = [("t", FieldType::Text), ("n", number), ("k", FieldType::Keyword)];
        first.create_index(index_config(index, &fields, None)).await;
        for split in 0..4 {
            first.ingest_docs(index, &documents(index, split)).await.unwrap();
        }
    }
    [first, second]
}

fn documents(index: &str, split: usize) -> Vec<Value> {
    (0..9)
        .map(|i| {
            let id = format!("{index}-{split}-{i}");
            let text = ["red", "red fox", "fox"][i % 3];
            let mut doc = json!({ "_id": id, "t": text, "k": format!("k{}", i % 2) });
            if i % 4 != 0 {
                doc["n"] = json!((i * split) % 5);
            }
            doc
        })
        .collect()
}

/// Replaces documents, adds some, merges everything and removes whatever may
/// be removed.
async fn change_everything(node: &TestCluster) {
    for index in ["whole", "parts"] {
        node.ingest_docs(index, &documents(index, 2)[..5]).await.unwrap();
        node.ingest_docs(index, &[json!({ "_id": "new", "t": "red fox", "n": 1, "k": "k0" })]).await.unwrap();
        node.ingest.force_merge(index).await.unwrap();
        collect_garbage(&node.storage, &node.metastore, index, Duration::ZERO).await.unwrap();
    }
}

type Seen = Vec<(String, String, Option<f32>, Vec<Value>)>;

fn seen(response: &SearchResponse) -> Seen {
    // What stands for no value depends on the kind of number.
    let value = |value: &Value| match value.as_f64() {
        Some(number) if number.abs() > 9e18 => json!(if number > 0.0 { "Infinity" } else { "-Infinity" }),
        _ => value.clone(),
    };
    let hits = response.hits.iter();
    hits.map(|hit| (hit.index.clone(), hit.id.clone(), hit.score, hit.sort.iter().map(value).collect()))
        .collect()
}

fn searches() -> Vec<Value> {
    vec![
        json!({}),
        json!({ "sort": "_doc" }),
        json!({ "query": { "match": { "t": "red fox" } } }),
        json!({ "query": { "match": { "t": "red fox" } }, "sort": "_doc" }),
        json!({ "sort": ["n"] }),
        json!({ "sort": [{ "n": "desc" }, "k"], "query": { "match": { "t": "fox" } } }),
        json!({ "sort": ["k", "_score"], "query": { "match": { "t": "red" } }, "track_scores": true }),
        json!({ "sort": [{ "_doc": "desc" }] }),
        json!({ "query": { "term": { "k": "nothing" } } }),
    ]
}

fn kind_of_failure(response: &SearchResponse) -> Value {
    json!(response.failures)[0]["reason"]["type"].clone()
}

fn cause(error: Error) -> Problem {
    let Error::Problem(problem) = error else { panic!("{error}") };
    *problem.cause.clone().unwrap_or_else(|| Box::new(*problem))
}

#[tokio::test(flavor = "multi_thread")]
async fn scrolls_pass_every_hit_once_whatever_happens() {
    let nodes = nodes().await;
    let mut begun = Vec::new();
    for mut body in searches() {
        body["size"] = json!(1000);
        let all = nodes[0].search("whole,parts", body.clone()).await.unwrap();
        body["size"] = json!(5);
        let mut request = SearchRequest::from_json(&body).unwrap();
        request.scroll = Some(MINUTE);
        let params = Params::default();
        let page = nodes[0].search.open_scroll("whole,parts", &request, &body, &params).await.unwrap();
        begun.push((body, all, page));
    }
    change_everything(&nodes[1]).await;
    for (body, all, mut page) in begun {
        let mut found = seen(&page);
        let mut turn = 0;
        while !page.hits.is_empty() {
            assert_eq!((page.total, page.max_score), (all.total, all.max_score), "{body}");
            turn += 1;
            let id = page.scroll.unwrap();
            page = nodes[turn % 2].search.scroll(&id, Some(MINUTE)).await.unwrap();
            found.extend(seen(&page));
        }
        let mut all = seen(&all);
        if body["sort"].to_string().contains("_doc") {
            // One index after the other.
            for hits in [&mut all, &mut found] {
                hits.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
            }
        }
        assert_eq!(found.len(), all.len(), "{body}");
        for (found, all) in found.iter().zip(&all) {
            assert_eq!(found, all, "{body}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_point_in_time_stays_as_it_was() {
    let nodes = nodes().await;
    let mut before = Vec::new();
    for body in searches() {
        before.push(nodes[0].search("whole,parts", body).await.unwrap());
    }
    let (id, indexes) = nodes[0].search.open_point_in_time("whole,parts", MINUTE, None).await.unwrap();
    assert_eq!(indexes, 2);
    change_everything(&nodes[1]).await;
    for node in &nodes {
        for (body, before) in searches().iter().zip(&before) {
            let mut body = body.clone();
            body["pit"] = json!({ "id": id });
            let now = node.search("", body.clone()).await.unwrap();
            assert_eq!(now.total, before.total, "{body}");
            let ids = |found: &SearchResponse| seen(found).into_iter().map(|hit| (hit.0, hit.1, hit.2));
            assert!(ids(&now).eq(ids(before)), "{body}");
        }
        // Hits that rank the same are told apart, so pages are complete.
        let mut found = Vec::new();
        let mut body = json!({ "size": 7, "sort": ["n"], "pit": { "id": id, "keep_alive": "1m" } });
        loop {
            let page = node.search("", body.clone()).await.unwrap();
            let Some(last) = page.hits.last() else { break };
            assert_eq!(last.sort.len(), 2);
            body["search_after"] = json!(last.sort);
            body["pit"]["id"] = json!(page.point_in_time);
            found.extend(seen(&page).into_iter().map(|hit| (hit.0, hit.1)));
        }
        assert_eq!(found.len(), 72);
        found.sort();
        found.dedup();
        assert_eq!(found.len(), 72);
        // Slices share out everything.
        for field in [None, Some("n"), Some("_id")] {
            let mut found = Vec::new();
            for part in 0..3 {
                let mut slice = json!({ "id": part, "max": 3 });
                if let Some(field) = field {
                    slice["field"] = json!(field);
                }
                let page = node.search("", json!({ "size": 100, "slice": slice, "pit": { "id": id } }));
                let page = page.await.unwrap();
                assert!(page.hits.len() < 72);
                found.extend(seen(&page).into_iter().map(|hit| (hit.0, hit.1)));
            }
            found.sort();
            found.dedup();
            assert_eq!(found.len(), 72, "{field:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_may_go_on_with_the_first_id() {
    let [node, _] = nodes().await;
    let body = json!({ "size": 30, "sort": ["k"] });
    let mut request = SearchRequest::from_json(&body).unwrap();
    request.scroll = Some(MINUTE);
    let first = node.search.open_scroll("whole,parts", &request, &body, &Params::default()).await.unwrap();
    let id = first.scroll.clone().unwrap();
    let mut found = seen(&first);
    for expected in [30, 12, 0, 0] {
        let page = node.search.scroll(&id, Some(MINUTE)).await.unwrap();
        assert_eq!(page.hits.len(), expected);
        found.extend(seen(&page));
    }
    found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    found.dedup_by(|a, b| (&a.0, &a.1) == (&b.0, &b.1));
    assert_eq!(found.len(), 72);
    // Whoever does not say how long to wait asks for the last time.
    assert_eq!(node.search.scroll(&id, None).await.unwrap().scroll, None);
    assert!(node.search.scroll(&id, None).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_is_gone_through_without_missing_anything() {
    let [node, other] = nodes().await;
    let snapshot = node.search.snapshot("whole,parts", Duration::from_secs(60)).await.unwrap();
    assert_eq!(snapshot.indexes().collect::<Vec<_>>(), ["whole", "parts"]);
    let pages = |slice: Option<usize>| {
        let snapshot = &snapshot;
        let node = &node;
        async move {
            let mut body = json!({
                "query": { "match": { "t": "fox" } }, "sort": "_shard_doc", "size": 5, "track_total_hits": false
            });
            if let Some(id) = slice {
                body["slice"] = json!({ "id": id, "max": 3 });
            }
            let (mut found, mut splits) = (Vec::new(), Vec::new());
            loop {
                let request = SearchRequest::from_json(&body).unwrap();
                let page = node.search.search_snapshot(snapshot, &request).await.unwrap();
                splits.push(page.stats.splits_searched);
                let Some(last) = page.hits.last() else { return (found, splits) };
                body["search_after"] = json!(last.sort);
                found.extend(page.hits.iter().map(|hit| hit.id.clone()));
            }
        }
    };
    let (before, searched) = pages(None).await;
    assert_eq!(before.len(), 48);
    // Of eight splits only those are searched that a page needs.
    assert!(searched.iter().all(|splits| *splits <= 3) && searched.last() == Some(&0), "{searched:?}");
    change_everything(&other).await;
    assert_eq!(pages(None).await.0, before);
    let mut sliced = Vec::new();
    for slice in 0..3 {
        sliced.extend(pages(Some(slice)).await.0);
    }
    sliced.sort();
    let mut all = before.clone();
    all.sort();
    assert_eq!(sliced, all);

    // What is no longer there is an error.
    let splits = node.storage.list("indexes/whole/splits", None).await.unwrap();
    node.storage.delete_all(splits.into_iter().map(|split| split.path).collect()).await.unwrap();
    let fresh = TestCluster::on(node.storage.clone(), |_| {});
    let snapshot = fresh.search.snapshot("whole,parts", Duration::from_secs(60)).await.unwrap();
    let body = json!({ "sort": "_shard_doc", "size": 100, "track_total_hits": false });
    let request = SearchRequest::from_json(&body).unwrap();
    assert!(fresh.search.search_snapshot(&snapshot, &request).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn slices_by_id_stay_the_same() {
    let [node, other] = nodes().await;
    let slices = || async {
        let snapshot = node.search.snapshot("whole", Duration::from_secs(60)).await.unwrap();
        let mut slices = Vec::new();
        for id in 0..3 {
            let body = json!({ "size": 100, "slice": { "field": "_id", "id": id, "max": 3 } });
            let request = SearchRequest::from_json(&body).unwrap();
            let page = node.search.search_snapshot(&snapshot, &request).await.unwrap();
            let mut ids: Vec<String> = page.hits.into_iter().map(|hit| hit.id).collect();
            ids.sort();
            slices.push(ids);
        }
        slices
    };
    let before = slices().await;
    assert_eq!(before.iter().map(Vec::len).sum::<usize>(), 36);
    assert!(before.iter().all(|ids| ids.len() > 3), "{before:?}");
    change_everything(&other).await;
    node.metastore.refresh("whole").await.unwrap();
    let mut after = slices().await;
    after.iter_mut().for_each(|ids| ids.retain(|id| id != "new"));
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_end_once_they_have_their_bytes() {
    for node in [TestCluster::new(), TestCluster::with_split_cache(1 << 30)] {
        node.create_index(index_config("a", &[("n", FieldType::Long)], None)).await;
        for split in 0..3 {
            let documents: Vec<Value> = (0..50).map(|n| json!({ "n": split * 50 + n })).collect();
            node.ingest_docs("a", &documents).await.unwrap();
        }
        let snapshot = node.search.snapshot("a", Duration::from_secs(60)).await.unwrap();
        let body = json!({ "sort": "_shard_doc", "size": 20_000, "track_total_hits": false });
        let mut request = SearchRequest::from_json(&body).unwrap();
        request.page_bytes = Some(100);
        let mut found = Vec::new();
        loop {
            let page = node.search.search_snapshot(&snapshot, &request).await.unwrap();
            let Some(last) = page.hits.last() else { break };
            request.search_after = Some(last.sort.clone());
            let sources: Vec<&str> = page.hits.iter().map(|hit| hit.source.as_ref().unwrap().get()).collect();
            // Those from afar are asked for together.
            let bytes: usize = sources[1..].iter().map(|source| source.len()).sum();
            assert!(node.split_cache.is_none() || bytes < 100, "{sources:?}");
            found.extend(
                sources.iter().map(|source| serde_json::from_str::<Value>(source).unwrap()["n"].clone()),
            );
        }
        assert_eq!(json!(found), json!((0..150).collect::<Vec<_>>()));
    }
}

/// Follows a scroll to its end, taking turns between nodes.
async fn rest(nodes: &[&SearchService], mut page: SearchResponse) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for node in nodes.iter().cycle() {
        if page.hits.is_empty() {
            break;
        }
        found.extend(page.hits.iter().map(|hit| (hit.index.clone(), hit.id.clone())));
        page = node.scroll(&page.scroll.unwrap(), Some(MINUTE)).await.unwrap();
    }
    found
}

async fn begin(node: &SearchService, indexes: &str, body: &Value) -> Result<SearchResponse, Error> {
    let mut request = SearchRequest::from_json(body).unwrap();
    request.scroll = Some(MINUTE);
    node.open_scroll(indexes, &request, body, &Params::default()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn slices_of_separate_scrolls_fit_together() {
    for field in [None, Some("_seq_no"), Some("_id")] {
        let nodes = nodes().await;
        let mut found = Vec::new();
        for id in 0..3 {
            let mut slice = json!({ "id": id, "max": 3 });
            if let Some(field) = field {
                slice["field"] = json!(field);
            }
            // Documents move to other splits in between, or change.
            let page = begin(&nodes[0].search, "whole", &json!({ "size": 5, "slice": slice })).await.unwrap();
            let slice = rest(&[&nodes[0].search], page).await;
            assert!(slice.len() > 3, "{field:?}");
            found.extend(slice);
            change_everything(&nodes[1]).await;
        }
        found.sort();
        found.retain(|(_, id)| id != "new");
        let all = found.len();
        found.dedup();
        assert_eq!((found.len(), all), (36, 36), "{field:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_knows_less_finds_what_another_has_opened() {
    let [node, _] = nodes().await;
    let config = SearchConfig { manifest_staleness: Duration::from_secs(600), ..SearchConfig::default() };
    let metastore = Metastore::new(node.storage.clone());
    let other = SearchService::new(node.storage.clone(), metastore, config);
    let everything = SearchRequest::from_json(&json!({ "size": 100 })).unwrap();
    assert_eq!(other.search("whole", &everything).await.unwrap().total, 36);
    node.ingest_docs("whole", &[json!({ "_id": "new", "n": 1 })]).await.unwrap();
    node.ingest.force_merge("whole").await.unwrap();

    let (id, _) = node.search.open_point_in_time("whole", MINUTE, None).await.unwrap();
    let request = SearchRequest::from_json(&json!({ "pit": { "id": id } })).unwrap();
    assert_eq!(other.search("", &request).await.unwrap().total, 37);
    let page = begin(&node.search, "whole", &json!({ "size": 9 })).await.unwrap();
    assert_eq!(rest(&[&other, &node.search], page).await.len(), 37);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_field_that_one_index_lacks_keeps_a_scroll_going() {
    let [node, _] = nodes().await;
    node.create_index(index_config("without", &[("t", FieldType::Text)], None)).await;
    node.ingest_docs("without", &[json!({ "_id": "x", "t": "red" }), json!({ "_id": "y", "t": "fox" })])
        .await
        .unwrap();
    for order in ["asc", "desc"] {
        let sort = json!([{ "n": { "order": order, "unmapped_type": "double" } }]);
        let page = begin(&node.search, "whole,without", &json!({ "size": 7, "sort": sort })).await.unwrap();
        let mut found = rest(&[&node.search], page).await;
        found.sort();
        found.dedup();
        assert_eq!(found.len(), 38, "{order}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_of_a_point_in_time_may_go_by_score() {
    let [node, _] = nodes().await;
    let (id, _) = node.search.open_point_in_time("whole,parts", MINUTE, None).await.unwrap();
    let query = json!({ "match": { "t": "red fox" } });
    let all = node.search("whole,parts", json!({ "query": query, "size": 100 })).await.unwrap();
    for sort in [json!("_score"), json!([{ "_score": "desc" }])] {
        let mut body = json!({ "query": query, "size": 7, "sort": sort, "pit": { "id": id } });
        let mut found = Vec::new();
        loop {
            let page = node.search("", body.clone()).await.unwrap();
            let Some(last) = page.hits.last() else { break };
            assert_eq!(last.sort.len(), 2, "{sort}");
            body["search_after"] = json!(last.sort);
            found.extend(page.hits.iter().map(|hit| (hit.score, hit.id.clone())));
            assert!(found.len() <= all.hits.len(), "{sort}");
        }
        let all: Vec<_> = all.hits.iter().map(|hit| (hit.score, hit.id.clone())).collect();
        assert_eq!(found, all, "{sort}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_happens_to_one_index_does_not_stop_the_others() {
    for sort in [json!("_doc"), json!(["n"])] {
        let nodes = nodes().await;
        let body = json!({ "size": 5, "sort": sort });
        let page = begin(&nodes[0].search, "whole,parts", &body).await.unwrap();
        let (id, _) = nodes[0].search.open_point_in_time("whole,parts", MINUTE, None).await.unwrap();
        let mut body = json!({ "size": 100, "sort": sort, "pit": { "id": id } });
        let set_closed = async |closed: bool| {
            let edit = |manifest: &mut Manifest| {
                manifest.config.closed = closed;
                Ok(())
            };
            nodes[1].metastore.commit("whole", edit).await.unwrap();
        };

        set_closed(true).await;
        let found = nodes[0].search("", body.clone()).await.unwrap();
        assert_eq!((found.hits.len(), found.indexes, found.failures.len()), (36, 2, 1), "{sort}");
        assert_eq!(kind_of_failure(&found), "index_closed_exception");
        set_closed(false).await;
        assert_eq!(nodes[0].search("", body.clone()).await.unwrap().hits.len(), 72);

        nodes[1].metastore.delete_index("whole").await.unwrap();
        let found = nodes[0].search("", body.clone()).await.unwrap();
        assert_eq!((found.hits.len(), found.indexes, found.failures.len()), (36, 2, 1), "{sort}");
        assert_eq!(kind_of_failure(&found), "search_context_missing_exception");
        let mut request = SearchRequest::from_json(&body).unwrap();
        request.all_or_nothing = Some(true);
        assert!(nodes[0].search.search("", &request).await.is_err());

        // A scroll goes on to the end with what there is.
        let mut found: Vec<String> = page.hits.iter().map(|hit| hit.id.clone()).collect();
        let mut page = nodes[0].search.scroll(&page.scroll.unwrap(), Some(MINUTE)).await.unwrap();
        while !page.hits.is_empty() {
            assert_eq!((page.total, page.failures.len()), (72, 1), "{sort}");
            found.extend(page.hits.iter().map(|hit| hit.id.clone()));
            page = nodes[1].search.scroll(&page.scroll.unwrap(), Some(MINUTE)).await.unwrap();
        }
        assert_eq!(page.failures.len(), 1);
        assert_eq!(found.iter().filter(|id| id.starts_with("parts")).count(), 36, "{sort}");

        nodes[1].metastore.delete_index("parts").await.unwrap();
        body["sort"] = json!("_doc");
        assert_eq!(
            cause(nodes[0].search("", body).await.unwrap_err()).kind,
            "search_context_missing_exception"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_that_cannot_answer_does_not_stop_the_others() {
    let [node, _] = nodes().await;
    node.create_index(index_config("words", &[("n", FieldType::Text)], None)).await;
    let documents: Vec<Value> = (0..9).map(|i| json!({ "_id": i.to_string(), "n": "seven" })).collect();
    node.ingest_docs("words", &documents).await.unwrap();
    // The word is no number.
    let query = json!({ "match": { "n": "seven" } });
    for indexes in ["whole,words", "words,whole"] {
        let page = begin(&node.search, indexes, &json!({ "query": query, "sort": "_doc", "size": 4 })).await;
        let mut page = page.unwrap();
        assert_eq!(page.failures.len(), 1, "{indexes}");
        let mut found = 0;
        while !page.hits.is_empty() {
            assert_eq!(page.total, 9, "{indexes}");
            found += page.hits.len();
            page = node.search.scroll(&page.scroll.unwrap(), Some(MINUTE)).await.unwrap();
        }
        assert_eq!(found, 9, "{indexes}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn boosts_of_indexes_last() {
    let [node, _] = nodes().await;
    let mut body = json!({
        "query": { "match": { "t": "fox" } }, "size": 100, "indices_boost": [{ "par*": 3.0 }, { "whole": 0.5 }]
    });
    let all = seen(&node.search("whole,parts", body.clone()).await.unwrap());
    assert!(all[0].2 > Some(5.0 * all[47].2.unwrap()), "{all:?}");
    let scored = |hits: &Seen| hits.iter().map(|hit| (hit.1.clone(), hit.2)).collect::<Vec<_>>();
    let (id, _) = node.search.open_point_in_time("whole,parts", MINUTE, None).await.unwrap();
    body["pit"] = json!({ "id": id });
    assert_eq!(scored(&seen(&node.search("", body.clone()).await.unwrap())), scored(&all));
    body.as_object_mut().unwrap().remove("pit");
    body["size"] = json!(20);
    let mut page = begin(&node.search, "whole,parts", &body).await.unwrap();
    let mut found = Vec::new();
    while !page.hits.is_empty() {
        found.extend(seen(&page));
        page = node.search.scroll(&page.scroll.unwrap(), Some(MINUTE)).await.unwrap();
    }
    assert_eq!(scored(&found), scored(&all));

    body["indices_boost"] = json!([{ "nothing": 2.0 }]);
    assert!(matches!(begin(&node.search, "whole,parts", &body).await, Err(Error::NotFound(_))));
    body["pit"] = json!({ "id": id });
    assert!(matches!(node.search("", body).await, Err(Error::NotFound(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn too_little_time_is_told_of_every_index() {
    let [node, _] = nodes().await;
    for sort in [json!(["n"]), json!("_doc")] {
        let body = json!({ "timeout": "0ms", "sort": sort, "track_total_hits": false });
        let mut request = SearchRequest::from_json(&body).unwrap();
        let late = node.search.search("whole,parts", &request).await.unwrap();
        assert!(late.timed_out && late.failures.is_empty(), "{sort}");
        request.all_or_nothing = Some(true);
        let Error::Problem(late) = node.search.search("whole,parts", &request).await.unwrap_err() else {
            panic!("another kind of error");
        };
        assert_eq!(late.kind, "search_phase_execution_exception", "{sort}");
    }
}
