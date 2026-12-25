//! Fields whose values are ranges. The answers are those of Elasticsearch
//! 9.6.

mod common;

use common::Api;
use serde_json::{Value, json};

async fn filled() -> Api {
    let api = Api::new();
    let fields = json!({
        "i": { "type": "integer_range" }, "d": { "type": "double_range" }, "ip": { "type": "ip_range" },
        "dt": { "type": "date_range" }, "no": { "type": "long_range", "index": false },
        "bare": { "type": "long_range", "doc_values": false }, "k": { "type": "keyword" },
    });
    api.ok("PUT", "/r", json!({ "mappings": { "properties": fields } })).await;
    for (id, document) in [
        json!({ "k": "a", "i": [{ "gte": 1, "lte": 15 }, { "gte": 12, "lt": 26 }], "d": { "gt": 0.5 },
                "dt": { "gte": "2024-01-01", "lt": "2024-01-03" }, "ip": "10.1.0.0/16" }),
        json!({ "k": "b", "i": { "gte": 41, "lte": 45 }, "no": { "gte": 1 }, "bare": { "gte": 1, "lte": 3 },
                "dt": { "gte": "2024-01-02T12:00:00Z", "lte": "2024-01-05" } }),
        json!({ "k": "a", "i": { "gte": 100, "lte": 100 } }),
        json!({ "k": "c" }),
    ]
    .into_iter()
    .enumerate()
    {
        api.ok("PUT", &format!("/r/_doc/{}?refresh", id + 1), document).await;
    }
    api
}

async fn found(api: &Api, query: Value) -> Vec<String> {
    let answer = api.ok("POST", "/r/_search", json!({ "query": query, "sort": ["_doc"] })).await;
    let hits = answer["hits"]["hits"].as_array().unwrap();
    let mut ids: Vec<_> = hits.iter().map(|hit| hit["_id"].as_str().unwrap().to_string()).collect();
    ids.sort_unstable();
    ids
}

async fn refused(api: &Api, body: Value) -> String {
    let (status, answer) = api.call("POST", "/r/_search", body.clone()).await;
    assert_eq!(status, 400, "{body}: {answer}");
    answer["error"]["root_cause"][0]["reason"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_are_found_by_how_they_lie() {
    let api = filled().await;
    for (query, ids) in [
        (json!({ "term": { "i": 15 } }), vec!["1"]),
        (json!({ "terms": { "i": [26, 41, 100] } }), vec!["2", "3"]),
        (json!({ "range": { "i": { "gte": 25, "lte": 41 } } }), vec!["1", "2"]),
        (json!({ "range": { "i": { "gt": 25, "lt": 41 } } }), vec![]),
        (json!({ "range": { "i": { "gte": 40, "relation": "WITHIN" } } }), vec!["2", "3"]),
        // No single range of the first document has all of this.
        (json!({ "range": { "i": { "gte": 5, "lte": 20, "relation": "contains" } } }), vec![]),
        (json!({ "range": { "i": { "gte": 13, "lte": 20, "relation": "contains" } } }), vec!["1"]),
        (json!({ "term": { "d": 0.5 } }), vec![]),
        (json!({ "term": { "d": 1e300 } }), vec!["1"]),
        (json!({ "term": { "ip": "10.1.200.3" } }), vec!["1"]),
        (json!({ "term": { "dt": "2024-01-02" } }), vec!["1", "2"]),
        (json!({ "range": { "dt": { "gte": "2024-01-03||/d", "relation": "within" } } }), vec![]),
        (json!({ "term": { "bare": 2 } }), vec!["2"]),
        (json!({ "query_string": { "query": "i:15" } }), vec!["1"]),
        (json!({ "query_string": { "query": "i:[25 TO 41]" } }), vec!["1", "2"]),
        (json!({ "query_string": { "query": "i:>40" } }), vec!["2", "3"]),
        (json!({ "exists": { "field": "i" } }), vec!["1", "2", "3"]),
        (json!({ "exists": { "field": "bare" } }), vec!["2"]),
        (json!({ "exists": { "field": "no" } }), vec!["2"]),
        (
            json!({ "bool": { "must_not": { "term": { "i": 15 } }, "filter": { "term": { "k": "a" } } } }),
            vec!["3"],
        ),
    ] {
        assert_eq!(found(&api, query.clone()).await, ids, "{query}");
    }
    for (query, reason) in [
        (json!({ "range": { "i": { "gte": 9, "lte": 1 } } }), "Range query `from` value (9) is greater than"),
        (
            json!({ "range": { "i": { "gte": 1, "relation": "disjoint" } } }),
            "does not support relation [disjoint]",
        ),
        (json!({ "range": { "i": { "gte": 1, "relation": "nope" } } }), "nope is not a valid relation"),
        (
            json!({ "range": { "k": { "gte": 1, "relation": "contains" } } }),
            "does not support relation [contains]",
        ),
        (json!({ "term": { "no": 1 } }), "Cannot search on field [no] since it is not indexed."),
    ] {
        let told = refused(&api, json!({ "query": query })).await;
        assert!(told.contains(reason), "{query}: {told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_are_shown_with_both_ends() {
    let api = filled().await;
    let asked = json!({ "query": { "ids": { "values": ["1"] } }, "_source": false,
        "docvalue_fields": ["i", "d", "ip", { "field": "dt", "format": "yyyy-MM-dd" }], "fields": ["ip"] });
    let answer = api.ok("POST", "/r/_search", asked).await;
    let fields = &answer["hits"]["hits"][0]["fields"];
    assert_eq!(fields["i"], json!([{ "gte": 1, "lte": 15 }, { "gte": 12, "lte": 25 }]));
    assert_eq!(fields["d"], json!([{ "gte": 0.5_f64.next_up(), "lte": null }]));
    assert_eq!(fields["dt"], json!([{ "gte": "2024-01-01", "lte": "2024-01-02" }]));
    let synthetic = api.ok("GET", "/r/_doc/2?force_synthetic_source=true", Value::Null).await;
    assert_eq!(synthetic["_source"]["i"], json!({ "gte": 41, "lte": 45 }));
    let told = refused(&api, json!({ "sort": ["i"] })).await;
    assert_eq!(told, "Sorting by range field [i] is not supported");
    let told = refused(&api, json!({ "docvalue_fields": ["bare"] })).await;
    assert!(told.contains("Can't load fielddata on [bare]"), "{told}");
    let (status, _) = api.call("PUT", "/r/_doc/9", json!({ "i": { "gte": 2, "lte": 1 } })).await;
    assert_eq!(status, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_range_is_in_every_bucket_it_touches() {
    let api = filled().await;
    let buckets = async |kind: &str, options: Value| {
        let body = json!({ "size": 0, "aggs": { "a": { kind: options } } });
        let answer = api.ok("POST", "/r/_search", body).await;
        let buckets = answer["aggregations"]["a"]["buckets"].as_array().unwrap().clone();
        let of = |bucket: &Value| {
            let key = bucket.get("key_as_string").unwrap_or(&bucket["key"]);
            (
                key.as_str().map_or_else(|| key.to_string(), |text| text[..10].to_string()),
                bucket["doc_count"].as_u64(),
            )
        };
        buckets.iter().map(of).map(|(key, count)| format!("{key}: {}", count.unwrap())).collect::<Vec<_>>()
    };
    let tens = json!({ "field": "i", "interval": 10, "min_doc_count": 1 });
    assert_eq!(buckets("histogram", tens).await, ["0.0: 1", "10.0: 1", "20.0: 1", "40.0: 1", "100.0: 1"]);
    let bounded = json!({ "field": "i", "interval": 10, "hard_bounds": { "min": 11, "max": 40 } });
    assert_eq!(buckets("histogram", bounded).await, ["10.0: 1", "20.0: 1", "30.0: 0", "40.0: 1"]);
    let open = json!({ "field": "d", "interval": 1, "hard_bounds": { "min": 0, "max": 2 } });
    assert_eq!(buckets("histogram", open).await, ["0.0: 1", "1.0: 1", "2.0: 1"]);
    let days = json!({ "field": "dt", "calendar_interval": "day" });
    let wanted = ["2024-01-01: 1", "2024-01-02: 2", "2024-01-03: 1", "2024-01-04: 1", "2024-01-05: 1"];
    assert_eq!(buckets("date_histogram", days).await, wanted);

    let missing = json!({ "size": 0, "aggs": { "a": { "missing": { "field": "ip" } } } });
    let answer = api.ok("POST", "/r/_search", missing).await;
    assert_eq!(answer["aggregations"]["a"]["doc_count"], 3);
    for (kind, options, reason) in [
        (
            "terms",
            json!({ "field": "i" }),
            "Field [i] of type [integer_range] is not supported for aggregation",
        ),
        ("value_count", json!({ "field": "i" }), "is not supported yet"),
        ("histogram", json!({ "field": "d", "interval": 1 }), "too many buckets"),
        ("histogram", json!({ "field": "ip", "interval": 1 }), "found non-numeric range [ip_range]"),
        (
            "date_histogram",
            json!({ "field": "i", "fixed_interval": "1d" }),
            "found range type [integer_range]",
        ),
        ("histogram", json!({ "field": "i", "interval": 1, "missing": 1 }), "Can't apply missing values"),
    ] {
        let body = json!({ "size": 0, "aggs": { "a": { kind: options } } });
        let (status, answer) = api.call("POST", "/r/_search", body).await;
        assert!(
            (400..500).contains(&status) && answer.to_string().contains(reason),
            "{kind}: {status} {answer}"
        );
    }
}
