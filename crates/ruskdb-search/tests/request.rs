//! Parsing search requests and shaping responses.

use ruskdb_common::Error;
use ruskdb_search::SearchRequest;
use ruskdb_search::request::{Missing, Mode, SortKey};
use serde_json::{Value, json};

fn parse(body: Value) -> Result<SearchRequest, Error> {
    SearchRequest::from_json(&body)
}

#[test]
fn defaults() {
    for body in [Value::Null, json!({})] {
        let request = parse(body).unwrap();
        assert_eq!((request.from, request.size), (0, 10));
        assert!(request.query.is_none() && request.sort.is_empty() && request.aggs.is_none());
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
    assert!(parse(json!({ "size": -1 })).is_err());
    assert!(parse(json!({ "size": "ten" })).is_err());
    assert_eq!(parse(json!({ "size": 0 })).unwrap().size, 0);
}

#[test]
fn sort_forms() {
    let sort = |body: Value| parse(json!({ "sort": body })).map(|r| r.sort);
    let by = |field: &str, descending| vec![SortKey::by(field, descending)];
    assert_eq!(sort(json!("ts")).unwrap(), by("ts", false));
    assert_eq!(sort(json!(["ts"])).unwrap(), by("ts", false));
    assert_eq!(sort(json!([{ "ts": "desc" }])).unwrap(), by("ts", true));
    assert_eq!(sort(json!({ "ts": "ASC" })).unwrap(), by("ts", false));
    assert_eq!(sort(json!([{ "ts": { "order": "desc" } }])).unwrap(), by("ts", true));
    assert_eq!(sort(json!([{ "ts": {} }])).unwrap(), by("ts", false));
    // Relevance is the default ordering, expressed as no sort.
    assert_eq!(sort(json!("_score")).unwrap(), []);
    assert_eq!(sort(json!([{ "_score": "desc" }])).unwrap(), []);
    assert_eq!(sort(json!([])).unwrap(), []);

    assert_eq!(sort(json!([{ "_score": "asc" }])).unwrap(), by("_score", false));
    assert_eq!(sort(json!(["a", "_score"])).unwrap(), [by("a", false), by("_score", true)].concat());
    let options = json!([{ "a": { "missing": "_first", "mode": "max", "unmapped_type": "long" } }]);
    let key = SortKey {
        missing: Missing::First,
        mode: Some(Mode::Max),
        unmapped_type: Some("long".into()),
        ..SortKey::by("a", false)
    };
    assert_eq!(sort(options).unwrap(), [key]);

    assert!(sort(json!([{ "ts": "sideways" }])).is_err());
    assert!(sort(json!([{ "ts": { "mood": "max" } }])).is_err());
    assert!(sort(json!([{ "ts": 1 }])).is_err());
    assert!(sort(json!([7])).is_err());
    let many: Vec<String> = (0..1000).map(|n| format!("f{n}")).collect();
    assert!(sort(json!(many)).is_err());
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
    assert!(parse(json!({ "highlight": {} })).is_ok());
    assert!(matches!(parse(json!({ "sise": 1 })), Err(Error::Problem(p)) if p.reason.contains("[sise]")));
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

    // Into lists of objects, and wherever a pattern may match.
    let doc = r#"{"a":[{"b":1.10,"c":2},{"c":3}],"include":{"field1":1,"field2":2},"z":[1]}"#;
    let keep =
        |spec: Value| SourceFilter::from_json(&spec).unwrap().apply_to_text(doc).unwrap().get().to_string();
    assert_eq!(keep(json!(["a.b"])), r#"{"a":[{"b":1.10}]}"#);
    let spec = json!({ "includes": ["include"], "excludes": ["*.field2"] });
    assert_eq!(keep(spec), r#"{"include":{"field1":1}}"#);
    assert_eq!(keep(json!({ "excludes": ["a.c", "include"] })), r#"{"a":[{"b":1.10}],"z":[1]}"#);
    assert_eq!(keep(json!({ "excludes": ["zz"] })), doc, "as it was written");

    // A star stands for one name, but for any part of a path if something
    // with a star is left out.
    let doc = r#"{"a":{"b":{"c":{"e":3},"e":2},"e":1,"l":[{"e":4,"f":1}]},"e":0,"x":{"y.e":7}}"#;
    let keep =
        |spec: Value| SourceFilter::from_json(&spec).unwrap().apply_to_text(doc).unwrap().get().to_string();
    for (pattern, kept) in [
        ("*.e", r#"{"a":{"e":1}}"#),
        ("*e", r#"{"e":0}"#),
        ("a.*.e", r#"{"a":{"b":{"e":2},"l":[{"e":4}]}}"#),
        ("*.*.e", r#"{"a":{"b":{"e":2},"l":[{"e":4}]},"x":{"y.e":7}}"#),
        ("*.b.*", r#"{"a":{"b":{"c":{"e":3},"e":2}}}"#),
        ("**.e", r#"{"a":{"b":{"c":{"e":3},"e":2},"e":1,"l":[{"e":4}]},"x":{"y.e":7}}"#),
        ("a.**.e", r#"{"a":{"b":{"c":{"e":3},"e":2},"l":[{"e":4}]}}"#),
    ] {
        assert_eq!(keep(json!(pattern)), kept, "{pattern}");
    }
    let spec = json!({ "includes": ["*.e"], "excludes": ["a.b*"] });
    assert_eq!(keep(spec), r#"{"a":{"e":1,"l":[{"e":4}]},"x":{"y.e":7}}"#);
    assert_eq!(keep(json!(vec!["**"; 200].join("."))), "{}");
    // Dots in a name are like those between objects.
    let keep = |pattern: &str| {
        let doc = r#"{"a.b.c.d":1,"a":{"b.c.d":2,"b":{"c.d":3},"x":4},"a.b":{"c.d":5}}"#;
        let filter = SourceFilter::from_json(&json!({ "excludes": [pattern] })).unwrap();
        filter.apply_to_text(doc).unwrap().get().to_string()
    };
    for pattern in ["*.c", "a.*.c", "a.b.*", "*c"] {
        assert_eq!(keep(pattern), r#"{"a":{"b":{},"x":4},"a.b":{}}"#, "{pattern}");
    }
    assert_eq!(keep("*b"), r#"{"a":{"x":4}}"#);
    assert_eq!(keep("a.b.c"), r#"{"a":{"x":4}}"#);

    let request = SearchRequest::from_json(&json!({ "_source": ["name"] })).unwrap();
    assert!(request.include_source && request.source_filter.is_some());
    let request = SearchRequest::from_json(&json!({ "_source": false })).unwrap();
    assert!(!request.include_source);
    assert!(SearchRequest::from_json(&json!({ "_source": 3 })).is_err());
    assert!(SearchRequest::from_json(&json!({ "_source": { "only": ["a"] } })).is_err());
}
