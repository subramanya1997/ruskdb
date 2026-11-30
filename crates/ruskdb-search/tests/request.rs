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
    assert!(parse(json!({ "_source": ["a"] })).is_err());
    assert!(
        matches!(parse(json!({ "highlight": {} })), Err(Error::InvalidRequest(m)) if m.contains("highlight"))
    );
    assert!(parse(json!([1])).is_err());
}
