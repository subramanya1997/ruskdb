//! Pages of sorted hits: together they have every hit once, in the order in
//! which one page has them all.

use ruskdb_common::IndexConfig;
use ruskdb_search::{Params, SearchRequest, SearchResponse};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

/// Each index with its fields, and its documents by split.
async fn indexes(indexes: Value) -> TestCluster {
    let cluster = TestCluster::new();
    for (name, index) in indexes.as_object().unwrap() {
        let config = json!({ "name": name, "format": 3, "mapping": { "properties": index["fields"] } });
        cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
        for split in index["splits"].as_array().unwrap() {
            cluster.ingest_docs(name, split.as_array().unwrap()).await.unwrap();
        }
    }
    cluster
}

fn ids(page: &SearchResponse) -> impl Iterator<Item = &str> {
    page.hits.iter().map(|hit| hit.id.as_str())
}

/// The ids of all hits in order, by pages of each size, gone through by
/// `search_after` and by scrolling. They are the same each time.
async fn order(cluster: &TestCluster, indexes: &str, sort: Value) -> String {
    let all = cluster.search(indexes, json!({ "size": 100, "sort": sort })).await.unwrap();
    let all: Vec<&str> = ids(&all).collect();
    for size in 1..=3 {
        let mut body = json!({ "size": size, "sort": sort });
        let mut found = Vec::new();
        loop {
            let page = cluster.search(indexes, body.clone()).await.unwrap();
            assert!(page.failures.is_empty(), "{body}");
            let Some(last) = page.hits.last() else { break };
            body["search_after"] = json!(last.sort);
            found.extend(ids(&page).map(str::to_string));
            assert!(found.len() <= all.len(), "{body}: {found:?}");
        }
        assert_eq!(found, all, "{sort} by {size}");

        let body = json!({ "size": size, "sort": sort });
        let mut request = SearchRequest::from_json(&body).unwrap();
        request.scroll = Some(None);
        let mut page =
            cluster.search.open_scroll(indexes, &request, &body, &Params::default()).await.unwrap();
        let mut found = Vec::new();
        while !page.hits.is_empty() {
            found.extend(ids(&page).map(str::to_string));
            assert!(found.len() <= all.len(), "{body}: {found:?}");
            page = cluster.search.scroll(&page.scroll.unwrap(), Some(None)).await.unwrap();
        }
        assert_eq!(found, all, "{sort} scrolled by {size}");
    }
    all.join(" ")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_may_stand_in_for_a_missing_one() {
    let cluster = indexes(json!({ "a": {
        "fields": { "k": { "type": "keyword" }, "n": { "type": "long" } },
        "splits": [
            [{ "_id": "a", "n": 1, "k": "a" }, { "_id": "2", "n": 2 }, { "_id": "3", "n": 3 },
             { "_id": "4", "n": 4 }, { "_id": "z", "n": 5, "k": "z" }],
            [{ "_id": "n", "n": 0, "k": "n" }, { "_id": "l", "n": 6, "k": "l" }],
            [{ "_id": "m", "n": 5, "k": "m" }, { "_id": "7", "n": 7 }]
        ]
    } }))
    .await;
    for (order_of_k, order_of_n, wanted) in [
        ("asc", "asc", "a l 2 3 4 m 7 n z"),
        ("asc", "desc", "a l 7 m 4 3 2 n z"),
        ("desc", "desc", "z n 7 m 4 3 2 l a"),
    ] {
        let sort = json!([{ "k": { "order": order_of_k, "missing": "m" } }, { "n": order_of_n }]);
        assert_eq!(order(&cluster, "a", sort.clone()).await, wanted, "{sort}");
    }
    // From words that no split has.
    for (after, wanted) in
        [(json!(["k", 9]), "l 2 3 4 m 7 n z"), (json!(["mm", 0]), "n z"), (json!(["m", 3]), "4 m 7 n z")]
    {
        let sort = json!([{ "k": { "missing": "m" } }, "n"]);
        let page = cluster.search("a", json!({ "sort": sort, "search_after": after })).await.unwrap();
        assert_eq!(ids(&page).collect::<Vec<_>>().join(" "), wanted, "{after}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_least_and_the_greatest_address_are_addresses() {
    let greatest = "ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffe";
    let cluster = indexes(json!({ "a": {
        "fields": { "ip": { "type": "ip" }, "n": { "type": "long" } },
        "splits": [
            [{ "_id": "least", "ip": "::", "n": 3 }, { "_id": "none1", "n": 1 }],
            [{ "_id": "most", "ip": greatest, "n": 0 }, { "_id": "some", "ip": "10.0.0.1", "n": 2 }, { "_id": "none4", "n": 4 }]
        ]
    } }))
    .await;
    for (order_of_ip, missing, wanted) in [
        ("asc", "_last", "least some most none1 none4"),
        ("asc", "_first", "none1 none4 least some most"),
        ("desc", "_last", "most some least none1 none4"),
        ("desc", "_first", "none1 none4 most some least"),
    ] {
        let sort = json!([{ "ip": { "order": order_of_ip, "missing": missing } }, "n"]);
        assert_eq!(order(&cluster, "a", sort.clone()).await, wanted, "{sort}");
    }
    let page = cluster.search("a", json!({ "sort": ["ip"] })).await.unwrap();
    let shown: Vec<&Value> = page.hits.iter().map(|hit| &hit.sort[0]).collect();
    assert_eq!(json!(shown), json!(["::", "10.0.0.1", greatest, null, null]));
}

#[tokio::test(flavor = "multi_thread")]
async fn whole_numbers_and_fractions_are_compared_as_fractions() {
    let fields = |kind| json!({ "x": { "type": kind }, "n": { "type": "integer" } });
    let cluster = indexes(json!({
        "whole": { "fields": fields("long"), "splits": [
            [{ "_id": "a1", "n": 1, "x": 1 }, { "_id": "a2", "n": 2, "x": 5 }],
            [{ "_id": "a3", "n": 3, "x": 2 }, { "_id": "am", "n": 4 }]
        ] },
        "parts": { "fields": fields("double"), "splits": [
            [{ "_id": "b1", "n": 5, "x": 2.5 }, { "_id": "b2", "n": 0, "x": -1.5 }],
            [{ "_id": "b3", "n": 6, "x": 5.0 }, { "_id": "bm", "n": 7 }]
        ] },
        "large": { "fields": fields("long"), "splits": [
            [{ "_id": "c1", "n": 8, "x": 9_007_199_254_740_993i64 }, { "_id": "c2", "n": 9, "x": 9_007_199_254_740_992i64 }]
        ] },
        "without": { "fields": { "n": { "type": "integer" } }, "splits": [[{ "_id": "dm", "n": 10 }]] }
    }))
    .await;
    let sort = |order, missing| json!([{ "x": { "order": order, "missing": missing } }, "n"]);
    assert_eq!(order(&cluster, "whole,parts", sort("desc", "_first")).await, "am bm a2 b3 b1 a3 a1 b2");
    assert_eq!(order(&cluster, "whole,parts", sort("asc", "_last")).await, "b2 a1 a3 b1 a2 b3 am bm");
    // Two that are the same as fractions.
    assert_eq!(order(&cluster, "parts,large", sort("desc", "_last")).await, "c1 c2 b3 b1 b2 bm");
    // By themselves they are told apart.
    assert_eq!(order(&cluster, "whole,large", sort("asc", "_last")).await, "a1 a3 a2 c2 c1 am");
    let unmapped = json!([{ "x": { "unmapped_type": "double" } }, "n"]);
    assert_eq!(order(&cluster, "whole,without", unmapped).await, "a1 a3 a2 am dm");
}

#[tokio::test(flavor = "multi_thread")]
async fn moments_of_any_precision_compare_as_fractions() {
    let splits = |days: &[(&str, &str)]| -> Value {
        days.iter().map(|(id, day)| json!([{ "_id": id, "d": day }])).collect()
    };
    let cluster = indexes(json!({
        "days": { "fields": { "d": { "type": "date" } }, "splits": splits(&[("d1", "2024-01-01"), ("d3", "2024-03-01")]) },
        "nanos": { "fields": { "d": { "type": "date_nanos" } }, "splits":
            splits(&[("n2", "2024-02-01"), ("n4", "2024-04-01T00:00:00.000000005Z"), ("n0", "2020-02-01")]) }
    }))
    .await;
    for kind in ["double", "date", "date_nanos"] {
        let sort = json!([{ "d": { "numeric_type": kind } }]);
        assert_eq!(order(&cluster, "days,nanos", sort).await, "n0 d1 n2 d3 n4", "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn several_values_near_the_limit_have_a_middle() {
    let most = u64::MAX;
    let cluster = indexes(json!({ "a": {
        "fields": { "u": { "type": "unsigned_long" }, "n": { "type": "long" } },
        "splits": [[
            { "_id": "most", "u": [most, most - 1], "n": [i64::MAX, i64::MAX - 1] },
            { "_id": "one", "u": 1, "n": 1 },
            { "_id": "least", "u": 0, "n": [i64::MIN, i64::MIN + 1] }
        ]]
    } }))
    .await;
    for field in ["u", "n"] {
        for mode in ["avg", "median"] {
            let sort = json!([{ field: { "mode": mode } }]);
            assert_eq!(order(&cluster, "a", sort.clone()).await, "least one most", "{sort}");
        }
    }
    let page = cluster
        .search("a", json!({ "sort": [{ "u": { "mode": "median", "order": "desc" } }] }))
        .await
        .unwrap();
    assert_eq!(page.hits[0].sort[0], json!(most));
}

#[tokio::test(flavor = "multi_thread")]
async fn hits_that_a_pass_makes_equal_go_by_place() {
    let doc = |i: usize| json!({ "_id": i.to_string(), "t": "red ".repeat(1 + (i * 7) % 5), "k": (["a", "b", "c"][i % 3]) });
    let docs: Vec<Value> = (0..12).map(doc).collect();
    let cluster = indexes(json!({ "a": {
        "fields": { "t": { "type": "text" }, "k": { "type": "keyword" } },
        "splits": [docs[..5], docs[5..]]
    } }))
    .await;
    let pass = |query: Value, window: usize, weight: f32| json!({ "window_size": window, "query": { "rescore_query": query, "query_weight": weight } });
    let boosted = json!({ "constant_score": { "filter": { "term": { "k": "c" } }, "boost": 5 } });
    let body = json!({
        "query": { "match": { "t": "red" } }, "size": 12,
        "rescore": [pass(json!({ "term": { "k": "zz" } }), 20, 0.0), pass(boosted, 4, 1.0)]
    });
    let page = cluster.search("a", body).await.unwrap();
    assert_eq!(ids(&page).collect::<Vec<_>>().join(" "), "2 0 1 3 4 5 6 7 8 9 10 11");
}

/// `search_after` may count from a date, but not from now.
#[tokio::test(flavor = "multi_thread")]
async fn pages_begin_after_computed_dates() {
    let config = json!({ "name": "a", "format": 3, "mapping": { "properties": {
        "d": { "type": "date" }, "n": { "type": "date_nanos" }
    } } });
    let cluster = TestCluster::new();
    cluster.create_index(serde_json::from_value(config).unwrap()).await;
    let docs: Vec<Value> = (1..5)
        .map(|day| json!({ "_id": day.to_string(), "d": format!("2020-01-0{day}"), "n": format!("2020-01-0{day}") }))
        .collect();
    cluster.ingest_docs("a", &docs).await.unwrap();
    for field in ["d", "n"] {
        for sort in [json!([field]), json!([{ field: { "order": "asc", "format": "yyyy-MM-dd" } }])] {
            for (after, wanted) in [
                ("2020-01-02", vec!["3", "4"]),
                ("2020-01-01||+1d", vec!["3", "4"]),
                ("2020-01-02||/M", vec!["2", "3", "4"]),
                ("2020-01-01||+1d/d", vec!["3", "4"]),
            ] {
                let found = cluster.search_ids("a", json!({ "sort": sort, "search_after": [after] })).await;
                assert_eq!(found, wanted, "{after}");
            }
            for wrong in ["now", "now-10y", "2020-01-01||+", "x||+1d"] {
                let request = json!({ "sort": sort, "search_after": [wrong] });
                assert!(cluster.search("a", request).await.is_err(), "{wrong}");
            }
        }
    }
}

/// Dates that are compared as numbers are still written as dates.
#[tokio::test(flavor = "multi_thread")]
async fn dates_sorted_as_numbers_stay_dates() {
    for format in [2, 3] {
        let config = json!({ "name": "a", "format": format, "mapping": { "properties": {
            "d": { "type": "date" }, "n": { "type": "date_nanos" }
        } } });
        let cluster = TestCluster::new();
        cluster.create_index(serde_json::from_value(config).unwrap()).await;
        let docs = [2, 4].map(|n| {
            let day = format!("2020-01-0{n}");
            json!({ "_id": n.to_string(), "d": day, "n": day })
        });
        cluster.ingest_docs("a", &docs).await.unwrap();
        cluster.ingest_docs("a", &[json!({ "_id": "none" })]).await.unwrap();
        let sorted = async |field: &str, format: Option<&str>, after: Option<&str>| {
            let mut body = json!({ "sort": [{ field: { "numeric_type": "long" } }] });
            if let Some(format) = format {
                body["sort"][0][field]["format"] = format.into();
            }
            if let Some(after) = after {
                body["search_after"] = json!([after]);
            }
            let page = cluster.search("a", body).await.unwrap();
            page.hits.iter().map(|hit| hit.sort[0].clone()).collect::<Vec<_>>()
        };
        let millis = [json!(1_577_923_200_000_i64), json!(1_578_096_000_000_i64), json!(i64::MAX)];
        assert_eq!(sorted("d", None, None).await, millis);
        assert_eq!(sorted("d", None, Some("2020-01-03")).await, millis[1..]);
        assert_eq!(sorted("d", None, Some("1577923200000")).await, millis[1..]);
        for field in ["d", "n"] {
            let written = [json!("02.01.2020"), json!("04.01.2020"), Value::Null];
            assert_eq!(sorted(field, Some("dd.MM.yyyy"), None).await, written);
            assert_eq!(sorted(field, Some("dd.MM.yyyy"), Some("03.01.2020")).await, written[1..]);
            assert_eq!(sorted(field, Some("dd.MM.yyyy"), Some("02.01.2020||+1d")).await, written[1..]);
        }
    }
}
