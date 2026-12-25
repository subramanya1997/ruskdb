//! How long scrolls and points in time stay, and what they keep from being
//! removed.

use std::time::Duration;

use ruskdb_common::{Error, FieldType, Problem};
use ruskdb_metastore::Pin;
use ruskdb_search::{Params, SearchRequest, SearchResponse};
use ruskdb_testkit::{TestCluster, index_config};
use serde_json::{Value, json};

const SECOND: Option<Duration> = Some(Duration::from_secs(1));
const MINUTE: Option<Duration> = Some(Duration::from_secs(60));
const HOUR: Option<Duration> = Some(Duration::from_secs(3600));

/// A node that keeps what is replaced for so many seconds, with an index of
/// 30 documents.
async fn node(grace: u64) -> TestCluster {
    let node = TestCluster::with(Default::default(), |ingest| {
        ingest.retired_grace = Duration::from_secs(grace);
    });
    node.create_index(index_config("whole", &[("n", FieldType::Long)], None)).await;
    let documents: Vec<Value> = (0..30).map(|n| json!({ "_id": n.to_string(), "n": n })).collect();
    node.ingest_docs("whole", &documents).await.unwrap();
    node
}

async fn pins(node: &TestCluster) -> usize {
    node.storage.list("indexes/whole/pins", None).await.unwrap().len()
}

fn cause(error: Error) -> Problem {
    let Error::Problem(problem) = error else { panic!("{error}") };
    *problem.cause.clone().unwrap_or_else(|| Box::new(*problem))
}

async fn scroll(node: &TestCluster, keep_alive: Option<Duration>) -> SearchResponse {
    let body = json!({ "size": 10, "sort": "n" });
    let mut request = SearchRequest::from_json(&body).unwrap();
    request.scroll = Some(keep_alive);
    node.search.open_scroll("whole", &request, &body, &Params::default()).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn contexts_end() {
    let node = node(0).await;
    let (id, _) = node.search.open_point_in_time("whole", MINUTE, None).await.unwrap();
    let body = json!({ "pit": { "id": id } });
    node.search("", body.clone()).await.unwrap();
    assert_eq!(node.search.close_point_in_time(&id).await.unwrap(), 1);
    assert_eq!(node.search.close_point_in_time(&id).await.unwrap(), 0);
    let gone = cause(node.search("", body).await.unwrap_err());
    assert_eq!((gone.status, gone.kind), (404, "search_context_missing_exception"));

    // Time runs out.
    let (id, _) = node.search.open_point_in_time("whole", SECOND, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(node.search("", json!({ "pit": { "id": id } })).await.is_err());

    // An index of the same name is another index.
    let (id, _) = node.search.open_point_in_time("whole", MINUTE, None).await.unwrap();
    node.metastore.delete_index("whole").await.unwrap();
    node.create_index(index_config("whole", &[("n", FieldType::Long)], None)).await;
    let gone = cause(node.search("", json!({ "pit": { "id": id } })).await.unwrap_err());
    assert_eq!(gone.kind, "search_context_missing_exception");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_id_stays_as_long_as_it_is_used() {
    let node = node(0).await;
    let (id, _) = node.search.open_point_in_time("whole", SECOND, None).await.unwrap();
    let mut body = json!({ "pit": { "id": id, "keep_alive": "1m" } });
    node.search("", body.clone()).await.unwrap();
    let page = scroll(&node, SECOND).await;
    let first = page.scroll.unwrap();
    assert_eq!(node.search.scroll(&first, Some(MINUTE)).await.unwrap().hits.len(), 10);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    body["pit"] = json!({ "id": id });
    assert_eq!(node.search("", body.clone()).await.unwrap().total, 30);
    assert_eq!(node.search.scroll(&first, Some(MINUTE)).await.unwrap().hits.len(), 10);
    // Also for closing them.
    assert_eq!(node.search.close_point_in_time(&id).await.unwrap(), 1);
    assert_eq!(node.search.close_scrolls(&[&first]).await.unwrap(), 1);
    assert!(node.search("", body).await.is_err());
    assert_eq!(pins(&node).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn pins_go_when_they_are_no_longer_needed() {
    let node = node(300).await;
    // What is replaced stays for longer than this anyway.
    node.search.open_point_in_time("whole", MINUTE, None).await.unwrap();
    assert_eq!(pins(&node).await, 0);
    let mut open = Vec::new();
    for held in 1..=3 {
        open.push(node.search.open_point_in_time("whole", HOUR, None).await.unwrap().0);
        // Each has its own.
        assert_eq!(pins(&node).await, held);
    }
    assert_eq!(node.search.close_point_in_time(&open[1]).await.unwrap(), 1);
    assert_eq!(pins(&node).await, 2);
    for id in [&open[0], &open[2]] {
        assert_eq!(node.search("", json!({ "pit": { "id": id } })).await.unwrap().total, 30);
    }

    // One that is kept for longer has a later one in place of its own.
    let longer = json!({ "pit": { "id": open[0], "keep_alive": "5h" } });
    let page = node.search("", longer).await.unwrap();
    assert_eq!(pins(&node).await, 2);
    node.search.close_point_in_time(&page.point_in_time.unwrap()).await.unwrap();
    assert_eq!(pins(&node).await, 1);

    // One that nobody removes ends by itself.
    let ended = Pin { version: 1, until: 1000, holder: "x" };
    node.metastore.pin("whole", &ended).await.unwrap();
    assert_eq!(pins(&node).await, 2);
    let uuid = node.metastore.refresh("whole").await.unwrap().uuid.clone();
    assert_eq!(node.metastore.pinned("whole", &uuid).await.unwrap().len(), 1);
    assert_eq!(pins(&node).await, 1);
    node.metastore.delete_index("whole").await.unwrap();
    assert_eq!(pins(&node).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn scrolls_let_go_at_their_end() {
    let node = node(0).await;
    // Closed by the id of any of its pages.
    for page in 0..3 {
        let mut ids = vec![scroll(&node, HOUR).await.scroll.unwrap()];
        for _ in 0..2 {
            let next = node.search.scroll(ids.last().unwrap(), Some(HOUR)).await.unwrap();
            ids.push(next.scroll.unwrap());
        }
        assert_eq!(pins(&node).await, 1);
        assert_eq!(node.search.close_scrolls(&[&ids[page]]).await.unwrap(), 1);
        assert_eq!(pins(&node).await, 0, "page {page}");
        assert!(ids.iter().all(|id| !id.is_empty()));
        assert!(node.search.scroll(&ids[2], Some(HOUR)).await.is_err());
    }
    // Who does not say how long to wait asks for the last page.
    let id = scroll(&node, HOUR).await.scroll.unwrap();
    assert_eq!(pins(&node).await, 1);
    assert_eq!(node.search.scroll(&id, None).await.unwrap().hits.len(), 10);
    assert_eq!(pins(&node).await, 0);
    // All of them at once, and nothing else.
    let mut open = Vec::new();
    for _ in 0..3 {
        open.push(scroll(&node, HOUR).await.scroll.unwrap());
    }
    let (other, _) = node.search.open_point_in_time("whole", HOUR, None).await.unwrap();
    assert_eq!(pins(&node).await, 4);
    assert_eq!(node.search.close_every_scroll().await, 3);
    assert_eq!(pins(&node).await, 1);
    assert_eq!(node.search.close_every_scroll().await, 0);
    assert!(node.search.scroll(&open[0], Some(HOUR)).await.is_err());
    assert_eq!(node.search("", json!({ "pit": { "id": other } })).await.unwrap().total, 30);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_id_that_is_none_closes_nothing() {
    let node = node(0).await;
    let id = scroll(&node, MINUTE).await.scroll.unwrap();
    assert!(node.search.close_scrolls(&[&id, "nothing"]).await.is_err());
    assert_eq!(node.search.scroll(&id, Some(MINUTE)).await.unwrap().hits.len(), 10);
    assert_eq!(node.search.close_scrolls(&[&id, &id]).await.unwrap(), 1);
}
