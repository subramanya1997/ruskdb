//! Dates far from today, and dates in indexes of the older formats, whose
//! columns count nanoseconds instead of milliseconds.

use ruskdb_common::IndexConfig;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn index(cluster: &TestCluster, name: &str, format: u32, dates: &[Value]) {
    let config = json!({ "name": name, "format": format, "mapping": { "properties": {
        "at": { "type": "date" },
        "fine": { "type": "date_nanos" },
        "n": { "type": "integer" },
    } } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let doc = |(n, at): (usize, &Value)| json!({ "_id": n.to_string(), "n": n, "at": at });
    let docs: Vec<Value> = dates.iter().enumerate().map(doc).collect();
    for docs in docs.chunks(4) {
        cluster.ingest_docs(name, docs).await.unwrap();
    }
}

/// The ids of the hits with what they are sorted by.
async fn found(cluster: &TestCluster, index: &str, body: Value) -> Vec<(usize, Value)> {
    let response = cluster.search(index, body.clone()).await.unwrap_or_else(|why| panic!("{body}: {why}"));
    assert!(response.failures.is_empty(), "{body}: {:?}", response.failures);
    let hits = response.hits.iter().map(|hit| serde_json::to_value(hit).unwrap());
    hits.map(|hit| (hit["_id"].as_str().unwrap().parse().unwrap(), hit["sort"][0].clone())).collect()
}

async fn ids(cluster: &TestCluster, index: &str, query: &Value) -> Vec<usize> {
    let body = json!({ "query": query, "sort": [{ "n": "asc" }], "size": 50 });
    found(cluster, index, body).await.into_iter().map(|(id, _)| id).collect()
}

fn far() -> Vec<Value> {
    vec![
        json!("2024-02-29T10:11:12.345Z"),
        json!("9999-12-31T23:59:59.999Z"),
        json!("0001-01-01T00:00:00Z"),
        json!("1677-09-21T00:12:43Z"),
        json!("2262-04-12T00:00:00Z"),
        json!(["2024-02-28", "3000-01-01"]),
        json!("1969-12-31T23:59:59.999Z"),
        json!("2024-02-29T10:11:12.345678Z"),
        Value::Null,
        json!(-1),
    ]
}

/// Elasticsearch 9.6 answers the same to such requests.
#[tokio::test(flavor = "multi_thread")]
async fn dates_may_be_far_away() {
    let cluster = TestCluster::new();
    index(&cluster, "far", 3, &far()).await;

    let sorted = |order: &str| json!({ "sort": [{ "at": order }, { "n": "asc" }], "size": 20 });
    let rising = [
        (2, json!(-62_135_596_800_000_i64)),
        (3, json!(-9_223_372_037_000_i64)),
        (6, json!(-1)),
        (9, json!(-1)),
        (5, json!(1_709_078_400_000_i64)),
        (0, json!(1_709_201_472_345_i64)),
        (7, json!(1_709_201_472_345_i64)),
        (4, json!(9_223_372_800_000_i64)),
        (1, json!(253_402_300_799_999_i64)),
        (8, json!(i64::MAX)),
    ];
    assert_eq!(found(&cluster, "far", sorted("asc")).await, rising);
    let falling: Vec<usize> =
        found(&cluster, "far", sorted("desc")).await.iter().map(|(id, _)| *id).collect();
    assert_eq!(falling, [1, 5, 4, 0, 7, 6, 9, 3, 2, 8]);
    // The same from the few that are kept while looking.
    for (order, best) in [("asc", [2, 3]), ("desc", [1, 5])] {
        let body = json!({ "sort": [{ "at": order }], "size": 2 });
        let few: Vec<usize> = found(&cluster, "far", body).await.iter().map(|(id, _)| *id).collect();
        assert_eq!(few, best);
    }
    let after =
        json!({ "sort": [{ "at": "asc" }, { "n": "asc" }], "search_after": [9_223_372_800_000_i64, 4] });
    let after: Vec<usize> = found(&cluster, "far", after).await.iter().map(|(id, _)| *id).collect();
    assert_eq!(after, [1, 8]);

    for (query, wanted) in [
        (json!({ "range": { "at": { "gte": "9999-01-01" } } }), vec![1]),
        (json!({ "range": { "at": { "lt": "1700-01-01" } } }), vec![2, 3]),
        (json!({ "range": { "at": { "gt": "2262-01-01", "lte": "9999-12-31" } } }), vec![1, 4, 5]),
        (json!({ "range": { "at": { "gte": "2024-02||/M", "lte": "2024-02||/M" } } }), vec![0, 5, 7]),
        (json!({ "range": { "at": { "gt": "2024-02-29T10:11:12.345Z", "lt": "2030" } } }), vec![]),
        (json!({ "range": { "at": { "lt": "1970-01-01T00:00:00Z" } } }), vec![2, 3, 6, 9]),
        (json!({ "range": { "at": { "gte": "now+100y" } } }), vec![1, 4, 5]),
        (json!({ "term": { "at": "2024-02-29T10:11:12.345Z" } }), vec![0, 7]),
        (json!({ "term": { "at": "0001-01-01" } }), vec![2]),
        (json!({ "terms": { "at": ["0001-01-01", "3000-01-01"] } }), vec![2, 5]),
        (json!({ "query_string": { "query": "at:[1000 TO 1700]" } }), vec![3]),
        (json!({ "query_string": { "query": "at:\"2024-02-29\" OR at:>=9000" } }), vec![0, 1, 7]),
        (json!({ "query_string": { "query": "at:{2024-02-29 TO *}" } }), vec![1, 4, 5]),
        (json!({ "exists": { "field": "at" } }), vec![0, 1, 2, 3, 4, 5, 6, 7, 9]),
        (
            json!({ "script": { "script": "doc['at'].size() > 0 && doc['at'].value.getYear() > 2500" } }),
            vec![1],
        ),
    ] {
        assert_eq!(ids(&cluster, "far", &query).await, wanted, "{query}");
    }

    let body = json!({ "size": 0, "aggs": {
        "least": { "min": { "field": "at" } },
        "most": { "max": { "field": "at" } },
        "different": { "cardinality": { "field": "at" } },
        "years": { "date_histogram": { "field": "at", "calendar_interval": "year", "min_doc_count": 1 } },
        "parts": { "date_range": { "field": "at", "ranges": [
            { "to": "1700-01-01" }, { "from": "1700-01-01", "to": "2262-01-01" }, { "from": "9999-01-01" }
        ] } },
    } });
    let aggs = cluster.search("far", body).await.unwrap().aggregations.unwrap();
    assert_eq!(aggs["least"]["value_as_string"], "0001-01-01T00:00:00.000Z");
    assert_eq!(aggs["most"]["value_as_string"], "9999-12-31T23:59:59.999Z");
    assert_eq!(aggs["different"]["value"], 8);
    let of = |name: &str, key: &str| -> Vec<Value> {
        aggs[name]["buckets"].as_array().unwrap().iter().map(|bucket| bucket[key].clone()).collect()
    };
    let years = ["0001", "1677", "1969", "2024", "2262", "3000", "9999"];
    assert_eq!(of("years", "key_as_string"), years.map(|year| json!(format!("{year}-01-01T00:00:00.000Z"))));
    assert_eq!(of("years", "doc_count"), [1, 1, 2, 3, 1, 1, 1].map(Value::from));
    assert_eq!(of("parts", "doc_count"), [2, 5, 1].map(Value::from));

    let body =
        json!({ "query": { "ids": { "values": ["1", "5"] } }, "sort": "n", "docvalue_fields": ["at"] });
    let hits = cluster.search("far", body).await.unwrap().hits;
    let fields: Vec<Value> =
        hits.iter().map(|hit| serde_json::to_value(hit).unwrap()["fields"]["at"].clone()).collect();
    assert_eq!(fields[0], json!(["9999-12-31T23:59:59.999Z"]));
    assert_eq!(fields[1], json!(["2024-02-28T00:00:00.000Z", "3000-01-01T00:00:00.000Z"]));
}

/// Indexes that count differently answer alike, on their own and together.
#[tokio::test(flavor = "multi_thread")]
async fn older_formats_answer_alike() {
    let dates: Vec<Value> = [
        "2024-02-29T10:11:12.345Z",
        "2024-02-29T10:11:12.346Z",
        "1969-12-31T23:59:59.999Z",
        "1970-01-01T00:00:00Z",
        "2001-09-09T01:46:40Z",
        "2261-01-01T00:00:00Z",
        "1700-01-01T00:00:00Z",
    ]
    .map(Value::from)
    .into();
    let cluster = TestCluster::new();
    index(&cluster, "old", 2, &dates).await;
    index(&cluster, "new", 3, &dates).await;
    for body in [
        json!({ "sort": [{ "at": "asc" }], "size": 10 }),
        json!({ "sort": [{ "at": "desc" }], "size": 2 }),
        json!({ "sort": [{ "at": "desc" }, "n"], "size": 5, "search_after": [1_000_000_000_000_i64, 9] }),
        json!({ "sort": [{ "at": { "order": "asc", "numeric_type": "date_nanos", "missing": 0 } }], "size": 10,
                "query": { "range": { "at": { "gte": "1970-01-01T00:00:00Z" } } } }),
        json!({ "sort": "at", "query": { "range": { "at": { "gt": "2024-02-29T10:11:12.345Z" } } } }),
        json!({ "sort": "at", "query": { "term": { "at": "2024-02-29T10:11:12.345Z" } } }),
        json!({ "sort": "at", "query": { "query_string": { "query": "at:[1970-01-01T00:00:00Z TO *}" } } }),
    ] {
        let (old, new) =
            (found(&cluster, "old", body.clone()).await, found(&cluster, "new", body.clone()).await);
        assert_eq!(old, new, "{body}");
        assert!(!new.is_empty(), "{body}");
        let mut body = body;
        body["size"] = json!(20);
        let both = found(&cluster, "old,new", body.clone()).await;
        let mut each: Vec<Value> = new.iter().flat_map(|(_, by)| [by.clone(), by.clone()]).collect();
        each.truncate(both.len());
        if new.len() == dates.len() {
            assert_eq!(both.iter().map(|(_, by)| by.clone()).collect::<Vec<_>>(), each, "{body}");
        }
    }
    let body = json!({ "size": 0, "aggs": {
        "days": { "date_histogram": { "field": "at", "calendar_interval": "day", "min_doc_count": 1 } },
        "each": { "terms": { "field": "at", "order": { "_key": "asc" } } },
        "different": { "cardinality": { "field": "at" } },
        "sums": { "stats": { "field": "at" } },
    } });
    let aggs = async |name: &str| cluster.search(name, body.clone()).await.unwrap().aggregations.unwrap();
    let (old, new, both) = (aggs("old").await, aggs("new").await, aggs("old,new").await);
    assert_eq!(old, new);
    assert_eq!(both["different"], new["different"]);
    assert_eq!(both["each"]["buckets"].as_array().unwrap().len(), dates.len());
}

/// Elasticsearch 9.6 answers the same to such requests.
#[tokio::test(flavor = "multi_thread")]
async fn dates_with_nanoseconds_have_an_end() {
    let cluster = TestCluster::new();
    let config = json!({ "name": "fine", "format": 3, "mapping": { "properties": {
        "at": { "type": "date" }, "fine": { "type": "date_nanos" }, "n": { "type": "integer" },
    } } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let docs = [
        json!({ "_id": "0", "n": 0, "fine": "1970-01-01T00:00:00Z" }),
        json!({ "_id": "1", "n": 1, "fine": "2024-02-29T10:11:12.345678901Z" }),
        json!({ "_id": "2", "n": 2, "fine": "2024-02-29T10:11:12.345Z" }),
        json!({ "_id": "3", "n": 3, "fine": "2262-04-11T23:47:16.854775807Z", "at": i64::MAX }),
        json!({ "_id": "4", "n": 4 }),
    ];
    for docs in docs.chunks(2) {
        cluster.ingest_docs("fine", docs).await.unwrap();
    }

    // A number of milliseconds says all of that millisecond.
    let millis = 1_709_201_472_345_i64;
    let last = "2262-04-11T23:47:16.854775807Z";
    for (query, wanted) in [
        (json!({ "term": { "fine": millis } }), vec![1, 2]),
        (json!({ "terms": { "fine": [millis] } }), vec![1, 2]),
        (json!({ "match": { "fine": millis } }), vec![1, 2]),
        (json!({ "range": { "fine": { "gt": 0, "lte": millis } } }), vec![1, 2]),
        (json!({ "range": { "fine": { "gt": millis } } }), vec![3]),
        (json!({ "range": { "fine": { "gte": millis } } }), vec![1, 2, 3]),
        (json!({ "range": { "fine": { "lt": millis } } }), vec![0]),
        (json!({ "range": { "fine": { "gte": last } } }), vec![3]),
        (json!({ "range": { "fine": { "gt": last } } }), vec![]),
        (json!({ "range": { "fine": { "lt": 0 } } }), vec![]),
        (json!({ "range": { "at": { "gte": i64::MAX } } }), vec![3]),
        (json!({ "range": { "at": { "gt": i64::MAX } } }), vec![]),
        (json!({ "range": { "at": { "gt": "9999-12-31" } } }), vec![3]),
    ] {
        assert_eq!(ids(&cluster, "fine", &query).await, wanted, "{query}");
    }
    for query in [
        json!({ "range": { "fine": { "gt": "9999-12-31" } } }),
        json!({ "range": { "fine": { "lt": "9999-12-31" } } }),
        json!({ "range": { "fine": { "gte": "1960-01-01" } } }),
        json!({ "term": { "fine": "2300-01-01" } }),
    ] {
        let why = cluster.search("fine", json!({ "query": query })).await.unwrap_err();
        assert!(format!("{why:?}").contains("cannot be stored in nanosecond resolution"), "{query}: {why:?}");
    }

    // Beyond what milliseconds can say.
    for year in [522_000_000, -522_000_000] {
        for end in ["gte", "lt"] {
            let query = json!({ "range": { "at": { end: year, "format": "date_optional_time" } } });
            let why = cluster.search("fine", json!({ "query": query })).await.unwrap_err();
            assert!(format!("{why:?}").contains("in a long milliseconds variable"), "{query}: {why:?}");
        }
    }

    // The first moment there is comes with its date, not as a missing one. The
    // last one does, there and here.
    let format = "strict_date_optional_time_nanos";
    for (order, wanted) in [("asc", [0, 2, 1, 4]), ("desc", [1, 2, 0, 4])] {
        let mut after = None;
        let mut seen = Vec::new();
        while seen.len() < 6 {
            let mut body = json!({ "size": 1, "query": { "bool": { "must_not": { "term": { "n": 3 } } } }, "sort": [{ "fine": { "order": order, "format": format } }, "n"] });
            if let Some(after) = after {
                body["search_after"] = after;
            }
            let hits = cluster.search("fine", body).await.unwrap().hits;
            let Some(hit) = hits.first().map(|hit| serde_json::to_value(hit).unwrap()) else { break };
            if hit["_id"] == "0" {
                assert_eq!(hit["sort"][0], "1970-01-01T00:00:00.000Z");
            }
            seen.push(hit["sort"][1].as_u64().unwrap());
            after = Some(hit["sort"].clone());
        }
        assert_eq!(seen, wanted, "{order}");
    }

    // In milliseconds dates reach further than in nanoseconds.
    let after = |numeric: Option<&str>, order: &str| {
        let mut sort = json!({ "order": order });
        if let Some(kind) = numeric {
            sort["numeric_type"] = kind.into();
        }
        json!({ "sort": [{ "fine": sort }, "n"], "search_after": ["9999-12-31T23:59:59.999Z", 9] })
    };
    let all = |hits: Vec<(usize, Value)>| hits.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(all(found(&cluster, "fine", after(Some("date"), "asc")).await), [4]);
    assert_eq!(all(found(&cluster, "fine", after(Some("date"), "desc")).await), [3, 1, 2, 0, 4]);
    let why = cluster.search("fine", after(None, "asc")).await.unwrap_err();
    assert!(format!("{why:?}").contains("is after 2262-04-11T23:47:16.854775807"), "{why:?}");
}
