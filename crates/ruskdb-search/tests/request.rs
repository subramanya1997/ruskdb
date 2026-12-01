//! Parsing search requests and shaping responses.

use ruskdb_common::Error;
use ruskdb_search::{SearchRequest, SortSpec};
use serde_json::{Value, json};

fn parse(body: Value) -> Result<SearchRequest, Error> {
    SearchRequest::from_json(&body)
}

#[test]
fn defaults() {
    for body in [Value::Null, json!({})] {
        let request = parse(body).unwrap();
        assert_eq!((request.from, request.size), (0, 10));
        assert!(request.query.is_none() && request.sort.is_none() && request.aggs.is_none());
        assert!(request.include_source);
        assert!(request.is_match_all());
    }
}

#[test]
fn match_all_detection() {
    assert!(parse(json!({ "query": { "match_all": {} } })).unwrap().is_match_all());
    assert!(!parse(json!({ "query": { "term": { "a": 1 } } })).unwrap().is_match_all());
    assert!(!parse(json!({ "query": { "bool": {} } })).unwrap().is_match_all());
}

#[test]
fn paging_and_limits() {
    let request = parse(json!({ "from": 20, "size": 5 })).unwrap();
    assert_eq!((request.from, request.size), (20, 5));
    assert!(parse(json!({ "from": 9990, "size": 10 })).is_ok());
    assert!(parse(json!({ "from": 9991, "size": 10 })).is_err());
    assert!(parse(json!({ "size": -1 })).is_err());
    assert!(parse(json!({ "size": "ten" })).is_err());
    assert_eq!(parse(json!({ "size": 0 })).unwrap().size, 0);
}

#[test]
fn sort_forms() {
    let sort = |body: Value| parse(json!({ "sort": body })).map(|r| r.sort);
    let by = |field: &str, descending| Some(SortSpec { field: field.into(), descending });
    assert_eq!(sort(json!("ts")).unwrap(), by("ts", false));
    assert_eq!(sort(json!(["ts"])).unwrap(), by("ts", false));
    assert_eq!(sort(json!([{ "ts": "desc" }])).unwrap(), by("ts", true));
    assert_eq!(sort(json!({ "ts": "ASC" })).unwrap(), by("ts", false));
    assert_eq!(sort(json!([{ "ts": { "order": "desc" } }])).unwrap(), by("ts", true));
    assert_eq!(sort(json!([{ "ts": {} }])).unwrap(), by("ts", false));
    // Relevance is the default ordering, expressed as no sort.
    assert_eq!(sort(json!("_score")).unwrap(), None);
    assert_eq!(sort(json!([{ "_score": "desc" }])).unwrap(), None);
    assert_eq!(sort(json!([])).unwrap(), None);

    assert!(sort(json!([{ "_score": "asc" }])).is_err());
    assert!(sort(json!(["a", "b"])).is_err());
    assert!(sort(json!([{ "ts": "sideways" }])).is_err());
    assert!(sort(json!([{ "ts": 1 }])).is_err());
    assert!(sort(json!(7)).is_err());
}

#[test]
fn options() {
    let request = parse(json!({
        "_source": false, "track_total_hits": true, "timeout": "1s",
        "aggregations": { "a": { "avg": { "field": "x" } } },
    }))
    .unwrap();
    assert!(!request.include_source);
    assert!(request.aggs.is_some());
    assert!(parse(json!({ "aggs": {} })).unwrap().aggs.is_some());
    assert!(parse(json!({ "_source": ["a"] })).unwrap().source_filter.is_some());
    assert!(
        matches!(parse(json!({ "highlight": {} })), Err(Error::InvalidRequest(m)) if m.contains("highlight"))
    );
    assert!(parse(json!([1])).is_err());
}

#[test]
fn source_filters() {
    use ruskdb_search::SourceFilter;
    let doc = json!({
        "name": "ball valve", "brand": "Apollo", "long_desc_search": "ball valve brass ...",
        "price": { "amount": 42.5, "currency": "USD", "tiers": { "bulk": 40 } },
        "images": [{ "url": "a.png" }]
    });
    let keep = |spec: Value| SourceFilter::from_json(&spec).unwrap().apply(&doc);
    assert_eq!(keep(json!("name")), json!({ "name": "ball valve" }));
    assert_eq!(keep(json!(["name", "brand", "missing"])), json!({ "name": "ball valve", "brand": "Apollo" }));
    // Patterns, and leaving things out.
    assert_eq!(
        keep(json!({ "excludes": ["*_search", "images", "price"] })),
        json!({ "name": "ball valve", "brand": "Apollo" })
    );
    assert_eq!(keep(json!({ "includes": ["*a*"], "excludes": ["*_search"] }))["brand"], "Apollo");
    // Paths: an object named keeps everything in it; a path keeps that part.
    assert_eq!(keep(json!(["price"]))["price"]["tiers"]["bulk"], 40);
    assert_eq!(keep(json!(["price.amount"])), json!({ "price": { "amount": 42.5 } }));
    assert_eq!(keep(json!(["price.t*"])), json!({ "price": { "tiers": { "bulk": 40 } } }));
    assert_eq!(
        keep(json!({ "includes": ["price"], "excludes": ["price.tiers"] })),
        json!({ "price": { "amount": 42.5, "currency": "USD" } })
    );

    let request = SearchRequest::from_json(&json!({ "_source": ["name"] })).unwrap();
    assert!(request.include_source && request.source_filter.is_some());
    let request = SearchRequest::from_json(&json!({ "_source": false })).unwrap();
    assert!(!request.include_source);
    assert!(SearchRequest::from_json(&json!({ "_source": 3 })).is_err());
    assert!(SearchRequest::from_json(&json!({ "_source": { "only": ["a"] } })).is_err());
}
