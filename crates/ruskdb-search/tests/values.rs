//! What looking for a value or a range of values finds, by type of field.

use ruskdb_common::IndexConfig;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

fn config(format: u32) -> IndexConfig {
    let fields = json!({
        "day": { "type": "date" },
        "exact": { "type": "date_nanos" },
        "compact": { "type": "date", "format": "yyyyMMdd" },
        "count": { "type": "long" },
        "big": { "type": "unsigned_long" },
        "price": { "type": "scaled_float", "scaling_factor": 100 },
        "strict": { "type": "double", "coerce": false },
        "flag": { "type": "boolean" },
        "ip": { "type": "ip" },
    });
    // The older formats know only some of the types.
    let fields = match format {
        3 => fields,
        _ => json!({ "day": fields["day"], "count": fields["count"], "ip": fields["ip"] }),
    };
    serde_json::from_value(json!({ "name": "v", "format": format, "mapping": { "properties": fields } }))
        .unwrap()
}

/// The ids of the documents that `query` finds, together.
async fn found(cluster: &TestCluster, query: Value) -> String {
    let mut ids = cluster.search_ids("v", json!({ "query": query, "size": 100 })).await;
    ids.sort();
    ids.concat()
}

const DAYS: [&str; 6] = [
    "2024-01-01T00:00:00Z",
    "2024-01-01T15:00:00Z",
    "2024-01-01T23:59:59.999Z",
    "2024-01-02T00:00:00Z",
    "2024-01-31T12:00:00Z",
    "2024-02-01T00:00:00Z",
];

async fn days(format: u32) -> TestCluster {
    let cluster = TestCluster::new();
    cluster.create_index(config(format)).await;
    let doc = |(n, day): (usize, &&str)| match format {
        3 => json!({ "_id": n.to_string(), "day": day, "exact": day }),
        _ => json!({ "_id": n.to_string(), "day": day }),
    };
    let docs: Vec<Value> = DAYS.iter().enumerate().map(doc).collect();
    cluster.ingest_docs("v", &docs).await.unwrap();
    cluster
}

#[tokio::test(flavor = "multi_thread")]
async fn a_date_is_as_long_as_it_is_vague() {
    let cluster = days(3).await;
    for field in ["day", "exact"] {
        for (value, wanted) in [
            (json!("2024-01-01"), "012"),
            (json!("2024-01-01||/d"), "012"),
            (json!("2024-01-15||/M"), "01234"),
            (json!("2024-01-01T15:00:00Z"), "1"),
            (json!(1_704_121_200_000i64), "1"),
            (json!("2023-01-01"), ""),
        ] {
            for query in [
                json!({ "term": { field: value } }),
                json!({ "match": { field: value } }),
                json!({ "terms": { field: [value, "1999-01-01"] } }),
            ] {
                assert_eq!(found(&cluster, query.clone()).await, wanted, "{query}");
            }
        }
        for (end, wanted) in [("gte", "012345"), ("gt", "345"), ("lte", "012"), ("lt", "")] {
            let query = json!({ "range": { field: { end: "2024-01-01" } } });
            assert_eq!(found(&cluster, query.clone()).await, wanted, "{query}");
        }
        for (range, wanted) in [
            (json!({ "gte": "02/01/2024", "format": "dd/MM/yyyy" }), "345"),
            (json!({ "gte": "2024-01-02", "time_zone": "+10:00" }), "12345"),
            (json!({ "gte": "2024-01-01||+1M/M" }), "5"),
            (json!({ "gt": "now" }), ""),
        ] {
            assert_eq!(found(&cluster, json!({ "range": { field: range } })).await, wanted, "{range}");
        }
    }
}

/// Indexes that are there keep their answers.
#[tokio::test(flavor = "multi_thread")]
async fn older_indexes_take_a_date_for_its_first_moment() {
    let cluster = days(2).await;
    assert_eq!(found(&cluster, json!({ "term": { "day": "2024-01-01" } })).await, "0");
    assert_eq!(found(&cluster, json!({ "range": { "day": { "lte": "2024-01-01" } } })).await, "0");
    assert_eq!(found(&cluster, json!({ "range": { "day": { "gt": "2024-01-01" } } })).await, "12345");
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_may_end_where_no_value_can_be() {
    let cluster = TestCluster::new();
    cluster.create_index(config(3)).await;
    let docs = [
        json!({ "_id": "a", "count": 5, "big": 5, "price": 1.23, "strict": 5, "flag": true, "ip": "::" }),
        json!({ "_id": "b", "big": u64::MAX, "price": -0.0, "flag": false,
            "ip": "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff" }),
    ];
    cluster.ingest_docs("v", &docs).await.unwrap();
    for (field, range, wanted) in [
        ("big", json!({ "gt": 1e39 }), ""),
        ("big", json!({ "lt": 1e39 }), "ab"),
        ("big", json!({ "lt": -1e39 }), ""),
        ("big", json!({ "gt": u64::MAX }), ""),
        ("ip", json!({ "lt": "::" }), ""),
        ("ip", json!({ "gt": "::" }), "b"),
        ("ip", json!({ "gt": "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff" }), ""),
        ("price", json!({ "gte": 1.234 }), ""),
        ("price", json!({ "lte": 1.234 }), "ab"),
        ("price", json!({ "gte": 0, "lt": 1 }), "b"),
        ("strict", json!({ "gte": "4.5" }), "a"),
        ("flag", json!({ "gte": true }), "a"),
        ("flag", json!({ "lt": true }), "b"),
        ("flag", json!({ "gte": false }), "ab"),
    ] {
        assert_eq!(found(&cluster, json!({ "range": { field: range } })).await, wanted, "{field} {range}");
    }
    assert_eq!(found(&cluster, json!({ "term": { "strict": "5" } })).await, "a");
    assert_eq!(found(&cluster, json!({ "term": { "price": 0 } })).await, "b");
    for end in ["gt", "gte", "lt", "lte"] {
        let query = json!({ "query": { "range": { "count": { end: 1e39 } } } });
        let error = cluster.search("v", query).await.unwrap_err();
        let why = format!("{error:?}");
        assert!(why.contains("is out of range for a long"), "{why}");
    }
}
