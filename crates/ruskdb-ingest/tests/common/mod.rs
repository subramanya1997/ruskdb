//! What the tests of writing documents have in common.

use std::collections::BTreeMap;

use ruskdb_ingest::{MergeOptions, Outcome, merge_splits};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

pub fn doc(id: &str, status: i64) -> Value {
    json!({
        "_id": id, "status": status, "service": format!("svc{}", status % 3),
        "message": format!("event number{status} quick brown fox"), "ts": 1_700_000_000_000i64 + status,
        "latency_ms": status as f64 / 2.0,
    })
}

pub async fn write(cluster: &TestCluster, docs: &[Value]) -> Vec<Outcome> {
    let items = cluster.ingest_docs("logs", docs).await.unwrap();
    items.into_iter().map(|item| item.outcome).collect()
}

/// Everything the index says about its documents, by every route a deleted
/// document could slip through, against what they should be.
pub async fn assert_holds(cluster: &TestCluster, expected: &BTreeMap<String, i64>, context: &str) {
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

pub fn model(docs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    docs.iter().map(|(id, status)| (id.to_string(), *status)).collect()
}

pub async fn merge(
    cluster: &TestCluster,
    inputs: &[ruskdb_metastore::SplitMeta],
) -> ruskdb_common::Result<()> {
    let dir = cluster.scratch_dir();
    let options = MergeOptions::new(1_000_000);
    merge_splits(&cluster.storage, &cluster.metastore, "logs", inputs, dir, options).await.map(|_| ())
}
