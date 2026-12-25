//! One search over several indexes: products and orders with different
//! mappings, ranked, counted, sorted and aggregated together.

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ruskdb_common::{Error, FieldType};
use ruskdb_metastore::aliases::{Aliases, Change};
use ruskdb_search::SearchRequest;
use ruskdb_testkit::{TestCluster, index_config, logs_config};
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

async fn names(search: &ruskdb_search::SearchService, expression: &str) -> Vec<String> {
    search.resolve(expression).await.unwrap().into_iter().map(|target| target.index).collect()
}

async fn hits(cluster: &TestCluster, indexes: &str, body: Value) -> Vec<(String, String)> {
    let response = cluster.search(indexes, body).await.unwrap().to_json();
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
    let json = response.to_json();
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
        .to_json();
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
    let Err(Error::Problem(problem)) = mixed else { panic!("{mixed:?}") };
    assert!(problem.cause.unwrap().reason.contains("incompatible sort types"));

    let response = c
        .search(
            "shop-*",
            json!({ "size": 0, "query": { "match": { "name": "valve" } },
                    "aggs": { "brands": { "terms": { "field": "brand" } }, "spend": { "sum": { "field": "amount" } } } }),
        )
        .await
        .unwrap()
        .to_json();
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
        .to_json();
    let buckets = everything["aggregations"]["brands"]["buckets"].as_array().unwrap();
    assert_eq!(buckets.iter().find(|b| b["key"] == "Apollo").unwrap()["doc_count"], 3);

    let marked = c
        .search(
            "shop-*",
            json!({ "query": { "match": { "name": "repair elbow" } }, "highlight": { "fields": { "name": {} } } }),
        )
        .await
        .unwrap()
        .to_json();
    let fragments: Vec<&str> = marked["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["highlight"]["name"][0].as_str())
        .collect();
    assert!(
        fragments.contains(&"ball valve <em>repair</em> kit") && fragments.contains(&"copper <em>elbow</em>")
    );

    // A filter on a field that only one index has finds nothing in others.
    for index in ["shop-*", "shop-orders"] {
        let found = hits(&c, index, json!({ "query": { "term": { "customer": "acme" } } })).await;
        assert_eq!(ids(found), ["o1", "o2"], "{index}");
    }
}

fn ids_in_order(found: &[(String, String)]) -> Vec<&str> {
    found.iter().map(|(_, id)| id.as_str()).collect()
}

/// A node that trusts what it knows of an index for a while.
fn trusting(cluster: &TestCluster) -> (ruskdb_metastore::Metastore, ruskdb_search::SearchService) {
    let metastore = ruskdb_metastore::Metastore::new(cluster.storage.clone());
    let config = ruskdb_search::SearchConfig {
        manifest_staleness: std::time::Duration::from_secs(600),
        ..Default::default()
    };
    let search = ruskdb_search::SearchService::new(cluster.storage.clone(), metastore.clone(), config);
    (metastore, search)
}

/// Splits can vanish between learning of them and reading them.
#[tokio::test(flavor = "multi_thread")]
async fn searches_whose_splits_are_gone_look_again() {
    let cluster = TestCluster::new();
    for name in ["orders", "products"] {
        cluster.create_index(logs_config(name)).await;
        for i in 0..3 {
            cluster.ingest_docs(name, &[json!({ "_id": format!("{i}"), "message": "hello" })]).await.unwrap();
        }
    }
    let request = |body: Value| SearchRequest::from_json(&body).unwrap();
    let query = request(json!({ "query": { "match": { "message": "hello" } } }));

    // Merged away by another node.
    let (metastore, search) = trusting(&cluster);
    metastore.refresh("orders").await.unwrap();
    metastore.refresh("products").await.unwrap();
    let inputs = cluster.metastore.refresh("orders").await.unwrap().splits.clone();
    let options = ruskdb_ingest::MergeOptions::new(1000);
    ruskdb_ingest::merge_splits(
        &cluster.storage,
        &cluster.metastore,
        "orders",
        &inputs,
        cluster.scratch_dir(),
        options,
    )
    .await
    .unwrap();
    ruskdb_ingest::collect_garbage(&cluster.storage, &cluster.metastore, "orders", std::time::Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(search.search("orders", &query).await.unwrap().total, 3);

    // Deleted by another node.
    let (metastore, search) = trusting(&cluster);
    metastore.refresh("orders").await.unwrap();
    assert_eq!(names(&search, "*").await, ["orders", "products"]);
    cluster.metastore.delete_index("orders").await.unwrap();
    assert_eq!(search.search("*", &query).await.unwrap().total, 3, "what is left of the pattern");
    let (metastore, search) = trusting(&cluster);
    metastore.refresh("products").await.unwrap();
    cluster.metastore.delete_index("products").await.unwrap();
    let gone = search.search("products", &query).await;
    assert!(matches!(gone, Err(ruskdb_common::Error::NotFound(_))), "{gone:?}");
    let gone = search.suggest("products", "message", "hel", 5).await;
    assert!(matches!(gone, Err(ruskdb_common::Error::NotFound(_))), "{gone:?}");
}

/// Listing the indexes takes a while to come round again; one that has been
/// asked for is kept up to date until then.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_created_elsewhere_is_kept_fresh_once_asked_for() {
    let cluster = TestCluster::new();
    let (_, search) = trusting(&cluster);
    let interval = std::time::Duration::from_millis(250);
    let maintenance = search.spawn_maintenance(interval);
    tokio::time::sleep(interval).await;
    cluster.create_index(logs_config("logs")).await;
    assert_eq!(search.count("logs", None).await.unwrap(), 0);
    cluster.ingest_docs("logs", &[json!({ "_id": "1", "message": "hello" })]).await.unwrap();
    tokio::time::sleep(interval * 4).await;
    assert_eq!(search.count("logs", None).await.unwrap(), 1, "15 rounds have not passed");
    maintenance.abort();
}

/// Patterns are answered from a listing some seconds old. A name in a list is
/// asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_finds_an_index_newer_than_the_listing() {
    let cluster = TestCluster::new();
    cluster.create_index(logs_config("orders")).await;
    let (_, search) = trusting(&cluster);
    assert_eq!(names(&search, "*").await, ["orders"]);
    cluster.create_index(logs_config("products")).await;
    cluster.ingest_docs("products", &[json!({ "_id": "1", "message": "hello" })]).await.unwrap();
    assert_eq!(search.count("orders,products", None).await.unwrap(), 1);
    assert_eq!(names(&search, "products,-orders").await, ["products"]);
    assert_eq!(names(&search, "orders,-nothing").await, ["orders"]);
    assert!(matches!(search.resolve("orders,nothing").await, Err(Error::NotFound(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn terms_are_taken_from_a_document_of_another_index() {
    let cluster = shop().await;
    cluster.create_index(index_config("lists", &[], None)).await;
    let lists = [
        json!({ "_id": "1", "a": [{ "brands": ["Apollo", null] }, { "brands": "Spears" }] }),
        json!({ "_id": "2", "sums": [3, 15.0] }),
    ];
    cluster.ingest_docs("lists", &lists).await.unwrap();
    let from = |id: &str, path: &str| json!({ "index": "lists", "id": id, "path": path });
    let brand = |id: &str| json!({ "terms": { "brand": from(id, "a.brands") } });
    let wanted = ["o1", "o3", "p1", "p3"];
    assert_eq!(ids(hits(&cluster, "shop-*", json!({ "query": brand("1") })).await), wanted);
    let sums = json!({ "terms": { "amount": from("2", "sums") } });
    assert_eq!(ids(hits(&cluster, "shop-*", json!({ "query": sums })).await), ["o3", "p2"]);
    // Neither the document nor the field needs to be there.
    for id in ["2", "3"] {
        assert_eq!(hits(&cluster, "shop-*", json!({ "query": brand(id) })).await, []);
        let others = json!({ "bool": { "must_not": brand(id) } });
        assert_eq!(hits(&cluster, "shop-*", json!({ "query": others })).await.len(), 6);
    }

    // Everywhere else that a query may stand, also written as base64.
    let body = |brands: Value, sums: Value| {
        json!({
            "query": { "bool": { "should": { "match_all": {} }, "must_not": { "bool": { "must_not": brands } } } },
            "post_filter": brands,
            "aggs": {
                "one": { "filter": brands },
                "each": { "filters": { "filters": { "x": brands, "y": sums } } },
            },
            "rescore": { "query": { "rescore_query": brands, "rescore_query_weight": 5 } },
            "highlight": { "fields": { "brand": { "highlight_query": brands } } },
        })
    };
    let wrapped = |query: Value| json!({ "wrapper": { "query": BASE64_STANDARD.encode(query.to_string()) } });
    for body in [
        body(brand("1"), sums.clone()),
        body(wrapped(brand("1")), wrapped(sums.clone())),
        body(wrapped(json!({ "bool": { "filter": wrapped(brand("1")) } })), sums.clone()),
    ] {
        let answer = cluster.search("shop-*", body.clone()).await.unwrap().to_json();
        assert_eq!(answer["hits"]["total"]["value"], 4, "{body}");
        assert_eq!(answer["aggregations"]["one"]["doc_count"], 4, "{body}");
        assert_eq!(answer["aggregations"]["each"]["buckets"]["y"]["doc_count"], 1, "{body}");
        for hit in answer["hits"]["hits"].as_array().unwrap() {
            let marked = format!("<em>{}</em>", hit["_source"]["brand"].as_str().unwrap());
            assert_eq!(hit["highlight"]["brand"], json!([marked]), "{body}");
        }
        // Nothing that is kept from one search to the next goes by an old list.
        assert!(ruskdb_search::changes_with_time(&body));
    }
    let answer = cluster.search("shop-*", body(brand("1"), sums)).await.unwrap().to_json();
    assert_eq!(answer["hits"]["max_score"], 6.0);
    let count = async || {
        let body = json!({ "size": 0, "aggs": { "one": { "filter": brand("1") } } });
        let answer = cluster.search("shop-*", body).await.unwrap().to_json();
        answer["aggregations"]["one"]["doc_count"].as_u64().unwrap()
    };
    assert_eq!((count().await, count().await), (4, 4));
    cluster.ingest_docs("lists", &[json!({ "_id": "1", "a": { "brands": "Mueller" } })]).await.unwrap();
    assert_eq!(count().await, 1);

    let missing = json!({ "terms": { "brand": { "index": "none", "id": "1", "path": "a" } } });
    let error = cluster.search("shop-*", json!({ "query": missing })).await.unwrap_err();
    assert!(
        matches!(&error, Error::NotFound(_)) || format!("{error:?}").contains("no such index"),
        "{error:?}"
    );
    let many: Vec<Value> = (0..101).map(|n| brand(&n.to_string())).collect();
    let error =
        cluster.search("shop-*", json!({ "query": { "bool": { "should": many } } })).await.unwrap_err();
    assert!(format!("{error:?}").contains("more than 100 documents"), "{error:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_may_ask_for_the_index() {
    let cluster = shop().await;
    let uuid = cluster.metastore.refresh("shop-orders").await.unwrap().uuid.clone();
    let alias = serde_json::from_value(json!({ "filter": { "term": { "brand": "Apollo" } } })).unwrap();
    let add = Change::Add { index: "shop-orders".into(), uuid, name: "sold".into(), alias };
    let registry = cluster.metastore.registry();
    registry.update(|aliases: &mut Aliases| aliases.change([add.clone()])).await.unwrap();

    let mut hidden = index_config("shop-old", &[("name", FieldType::Text)], None);
    hidden.settings.insert("hidden".into(), "true".into());
    cluster.create_index(hidden).await;
    cluster.ingest_docs("shop-old", &[json!({ "_id": "h1", "name": "lead pipe" })]).await.unwrap();

    let (orders, products, all) = (vec!["o1", "o2", "o3"], vec!["p1", "p2", "p3"], 6);
    for (query, wanted) in [
        (json!({ "term": { "_index": "shop-products" } }), &products),
        (json!({ "term": { "_index": { "value": "Shop-P*", "case_insensitive": true } } }), &products),
        (json!({ "terms": { "_index": ["notes", "shop-orders"] } }), &orders),
        // The other documents of the index count as well.
        (json!({ "term": { "_index": "sold" } }), &orders),
        (json!({ "match": { "_index": "s*d" } }), &orders),
        (json!({ "prefix": { "_index": "shop-o" } }), &orders),
        (json!({ "wildcard": { "_index": "*products" } }), &products),
        (json!({ "query_string": { "query": "_index:shop-o* AND NOT _index:notes" } }), &orders),
        (json!({ "bool": { "must_not": { "term": { "_index": "sold" } } } }), &products),
    ] {
        let answer = cluster.search("shop-*", json!({ "query": query })).await.unwrap().to_json();
        assert_eq!(answer["hits"]["total"]["value"], 3, "{query}");
        assert_eq!(&ids(hits(&cluster, "shop-*", json!({ "query": query })).await), wanted, "{query}");
    }
    for (query, wanted) in [
        (json!({ "exists": { "field": "_index" } }), all),
        (json!({ "term": { "_index": "SHOP-orders" } }), 0),
        (json!({ "wildcard": { "_index": "shop-order?" } }), 0),
        (json!({ "term": { "_index_mode": "stand*" } }), all),
        (json!({ "range": { "_index": {} } }), all),
    ] {
        assert_eq!(hits(&cluster, "shop-*", json!({ "query": query })).await.len(), wanted, "{query}");
    }
    // A pattern passes over hidden ones, unless it stands for every name.
    for (name, wanted) in [("shop-*", 6), ("shop-old", 1), ("*", 7), ("_all", 7), ("<shop-old>", 1)] {
        let found =
            hits(&cluster, "shop-*,shop-old", json!({ "query": { "term": { "_index": name } } })).await;
        assert_eq!(found.len(), wanted, "{name}");
    }
    let error =
        cluster.search("shop-*", json!({ "query": { "term": { "_index": "_x" } } })).await.unwrap_err();
    assert!(format!("{error:?}").contains("Invalid index name [_x]"), "{error:?}");
    // It is worth the same to all, and as much as is said.
    let boosted = json!({ "term": { "_index": { "value": "sold", "boost": 3 } } });
    let answer = cluster.search("shop-*", json!({ "query": boosted })).await.unwrap();
    assert!(answer.hits.iter().all(|hit| hit.score == Some(3.0)));
    for query in [
        json!({ "range": { "_index": { "gte": "a" } } }),
        json!({ "regexp": { "_index": "shop.*" } }),
        json!({ "fuzzy": { "_index": "shop" } }),
        json!({ "match": { "_index": { "query": "shop", "fuzziness": 1 } } }),
        json!({ "match_phrase_prefix": { "_index": "shop" } }),
    ] {
        let error = cluster.search("shop-*", json!({ "query": query })).await.unwrap_err();
        assert!(format!("{error:?}").contains("of type [_index]"), "{query}: {error:?}");
    }
    // What is said of an alias may be another thing the next time.
    assert!(ruskdb_search::changes_with_time(&json!({ "query": { "term": { "_index": "sold" } } })));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_may_not_list_more_ids_than_a_page_reaches_to() {
    let cluster = shop().await;
    let ids = |count: usize| {
        // The same one twice is one.
        let values: Vec<String> = (0..count).map(|n| format!("p{n}")).chain(["p1".into()]).collect();
        json!({ "query": { "ids": { "values": values } } })
    };
    assert_eq!(hits(&cluster, "shop-products", ids(10_000)).await.len(), 3);
    let error = cluster.search("shop-products", ids(10_001)).await.unwrap_err();
    assert!(format!("{error:?}").contains("Too many ids specified"), "{error:?}");
    // Reading documents one by one has no such limit.
    let list = (0..10_001).map(|n| format!("p{n}")).collect();
    let found = cluster.search.documents("shop-products", list, None, std::time::Duration::ZERO).await;
    assert_eq!(found.unwrap().len(), 3);
}
