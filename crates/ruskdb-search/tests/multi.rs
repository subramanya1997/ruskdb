//! One search over several indexes: products and orders with different
//! mappings, ranked, counted, sorted and aggregated together.

use ruskdb_common::{Error, FieldType};
use ruskdb_testkit::{TestCluster, index_config};
use serde_json::{Value, json};

async fn shop() -> TestCluster {
    let cluster = TestCluster::new();
    cluster
        .create_index(index_config(
            "shop-products",
            &[("name", FieldType::Text), ("brand", FieldType::Keyword), ("amount", FieldType::Double)],
            None,
        ))
        .await;
    cluster
        .create_index(index_config(
            "shop-orders",
            &[
                ("name", FieldType::Text),
                ("brand", FieldType::Keyword),
                ("amount", FieldType::Double),
                ("customer", FieldType::Keyword),
                ("placed", FieldType::Date),
            ],
            Some("placed"),
        ))
        .await;
    cluster
        .create_index(index_config(
            "notes",
            &[("name", FieldType::Text), ("amount", FieldType::Keyword)],
            None,
        ))
        .await;
    let products = [
        json!({ "_id": "p1", "name": "brass ball valve", "brand": "Apollo", "amount": 42.5 }),
        json!({ "_id": "p2", "name": "copper elbow", "brand": "Nibco", "amount": 3.0 }),
        json!({ "_id": "p3", "name": "pvc ball valve", "brand": "Spears", "amount": 12.0 }),
    ];
    let orders = [
        json!({ "_id": "o1", "name": "brass ball valve", "brand": "Apollo", "amount": 425.0, "customer": "acme", "placed": "2026-11-01T00:00:00Z" }),
        json!({ "_id": "o2", "name": "copper pipe", "brand": "Mueller", "amount": 80.0, "customer": "acme", "placed": "2026-11-02T00:00:00Z" }),
        json!({ "_id": "o3", "name": "ball valve repair kit", "brand": "Apollo", "amount": 15.0, "customer": "zenith", "placed": "2026-11-03T00:00:00Z" }),
    ];
    // Two splits per index, so merging crosses splits and indexes at once.
    cluster.ingest_docs("shop-products", &products[..2]).await.unwrap();
    cluster.ingest_docs("shop-products", &products[2..]).await.unwrap();
    cluster.ingest_docs("shop-orders", &orders[..1]).await.unwrap();
    cluster.ingest_docs("shop-orders", &orders[1..]).await.unwrap();
    cluster
        .ingest_docs("notes", &[json!({ "_id": "n1", "name": "call the valve supplier", "amount": "n/a" })])
        .await
        .unwrap();
    cluster
}

async fn hits(cluster: &TestCluster, indexes: &str, body: Value) -> Vec<(String, String)> {
    let response = cluster.search(indexes, body).await.unwrap().to_json(indexes);
    let hits = response["hits"]["hits"].as_array().unwrap();
    hits.iter()
        .map(|h| (h["_index"].as_str().unwrap().to_string(), h["_id"].as_str().unwrap().to_string()))
        .collect()
}

fn ids(mut found: Vec<(String, String)>) -> Vec<String> {
    found.sort();
    found.into_iter().map(|(_, id)| id).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn index_expressions() {
    let c = shop().await;
    let valves = json!({ "query": { "match": { "name": "valve" } }, "size": 20 });
    assert_eq!(ids(hits(&c, "shop-products", valves.clone()).await), ["p1", "p3"]);
    assert_eq!(ids(hits(&c, "shop-products,shop-orders", valves.clone()).await), ["o1", "o3", "p1", "p3"]);
    assert_eq!(ids(hits(&c, "shop-*", valves.clone()).await), ["o1", "o3", "p1", "p3"]);
    assert_eq!(ids(hits(&c, "_all", valves.clone()).await), ["n1", "o1", "o3", "p1", "p3"]);
    assert_eq!(ids(hits(&c, "*,-notes", valves.clone()).await), ["o1", "o3", "p1", "p3"]);
    assert_eq!(ids(hits(&c, "shop-*,-*orders", valves.clone()).await), ["p1", "p3"]);
    // Naming an index twice does not search it twice.
    assert_eq!(ids(hits(&c, "shop-products,shop-*", valves.clone()).await).len(), 4);
    // A pattern may match nothing; a name must exist.
    assert!(hits(&c, "nothing-*", valves.clone()).await.is_empty());
    assert!(matches!(c.search("shop-products,missing", valves.clone()).await, Err(Error::NotFound(_))));
    assert!(matches!(c.search("missing", valves).await, Err(Error::NotFound(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn hits_are_ranked_counted_and_paged_together() {
    let c = shop().await;
    let query = json!({ "match": { "name": "brass ball valve" } });
    let response =
        c.search("shop-*", json!({ "query": query, "size": 20, "track_total_hits": true })).await.unwrap();
    assert_eq!(response.total, 4);
    // Scores fall, whichever index a hit came from, and each hit names its index.
    let scores: Vec<f32> = response.hits.iter().filter_map(|h| h.score).collect();
    assert!(scores.windows(2).all(|pair| pair[0] >= pair[1]), "{scores:?}");
    assert_eq!(response.max_score, scores.first().copied());
    let found: Vec<(&str, &str)> = response.hits.iter().map(|h| (h.index.as_str(), h.id.as_str())).collect();
    assert!(found.contains(&("shop-products", "p1")) && found.contains(&("shop-orders", "o1")), "{found:?}");
    // Each hit comes back with its own index's document.
    let json = response.to_json("shop-*");
    let o1 = json["hits"]["hits"].as_array().unwrap().iter().find(|h| h["_id"] == "o1").unwrap();
    assert_eq!(
        (o1["_index"].as_str(), o1["_source"]["customer"].as_str()),
        (Some("shop-orders"), Some("acme"))
    );

    // Only the fields asked for come back, from either index.
    let slim = c
        .search("shop-*", json!({ "query": query, "_source": ["name", "customer"], "size": 20 }))
        .await
        .unwrap()
        .to_json("shop-*");
    for hit in slim["hits"]["hits"].as_array().unwrap() {
        let source = hit["_source"].as_object().unwrap();
        assert!(source.contains_key("name") && !source.contains_key("amount"), "{source:?}");
        assert_eq!(source.contains_key("customer"), hit["_index"] == "shop-orders");
    }

    // Pages do not overlap and together are the whole result.
    let all = hits(&c, "shop-*", json!({ "query": query, "size": 20 })).await;
    let mut paged = Vec::new();
    for from in [0, 2] {
        paged.extend(hits(&c, "shop-*", json!({ "query": query, "from": from, "size": 2 })).await);
    }
    assert_eq!(paged, all);

    assert_eq!(c.search("shop-*", json!({ "size": 0 })).await.unwrap().total, 6);
    assert_eq!(c.search("_all", json!({ "size": 0 })).await.unwrap().total, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn sorting_aggregating_and_highlighting_across_indexes() {
    let c = shop().await;
    let by_amount = hits(&c, "shop-*", json!({ "sort": [{ "amount": "desc" }], "size": 4 })).await;
    assert_eq!(ids_in_order(&by_amount), ["o1", "o2", "p1", "o3"]);
    // The same field as a number in one index and a keyword in another.
    let mixed = c.search("shop-products,notes", json!({ "sort": [{ "amount": "desc" }] })).await;
    assert!(matches!(mixed, Err(Error::InvalidRequest(m)) if m.contains("different types")));

    let response = c
        .search(
            "shop-*",
            json!({ "size": 0, "query": { "match": { "name": "valve" } },
                    "aggs": { "brands": { "terms": { "field": "brand" } }, "spend": { "sum": { "field": "amount" } } } }),
        )
        .await
        .unwrap()
        .to_json("shop-*");
    let buckets = response["aggregations"]["brands"]["buckets"].as_array().unwrap();
    let apollo = buckets.iter().find(|b| b["key"] == "Apollo").unwrap();
    assert_eq!(apollo["doc_count"], 3);
    assert_eq!(response["aggregations"]["spend"]["value"], 42.5 + 12.0 + 425.0 + 15.0);
    // The same aggregation over everything, which one index answers from
    // its dictionary: across indexes it must still add up.
    let everything = c
        .search("shop-*", json!({ "size": 0, "aggs": { "brands": { "terms": { "field": "brand" } } } }))
        .await
        .unwrap()
        .to_json("shop-*");
    let buckets = everything["aggregations"]["brands"]["buckets"].as_array().unwrap();
    assert_eq!(buckets.iter().find(|b| b["key"] == "Apollo").unwrap()["doc_count"], 3);

    let marked = c
        .search(
            "shop-*",
            json!({ "query": { "match": { "name": "repair elbow" } }, "highlight": { "fields": { "name": {} } } }),
        )
        .await
        .unwrap()
        .to_json("shop-*");
    let fragments: Vec<&str> = marked["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["highlight"]["name"][0].as_str())
        .collect();
    assert!(
        fragments.contains(&"ball valve <em>repair</em> kit") && fragments.contains(&"copper <em>elbow</em>")
    );

    // A filter on a field only one index has is an error, as a query on an
    // unmapped field is for a single index.
    assert!(c.search("shop-*", json!({ "query": { "term": { "customer": "acme" } } })).await.is_err());
    assert_eq!(
        ids(hits(&c, "shop-orders", json!({ "query": { "term": { "customer": "acme" } } })).await),
        ["o1", "o2"]
    );
}

fn ids_in_order(found: &[(String, String)]) -> Vec<&str> {
    found.iter().map(|(_, id)| id.as_str()).collect()
}
