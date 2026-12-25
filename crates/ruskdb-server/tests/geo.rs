//! Fields whose values are points on Earth. The answers are those of
//! Elasticsearch 9.6.

mod common;

use common::Api;
use serde_json::{Value, json};

async fn filled() -> Api {
    let api = Api::new();
    let fields = json!({
        "p": { "type": "geo_point" }, "bare": { "type": "geo_point", "doc_values": false },
        "col": { "type": "geo_point", "index": false },
        "none": { "type": "geo_point", "doc_values": false, "index": false },
        "soft": { "type": "geo_point", "ignore_malformed": true },
        "nul": { "type": "geo_point", "null_value": "POINT (3 4)" },
        "flat": { "type": "geo_point", "ignore_z_value": false },
    });
    api.ok("PUT", "/g", json!({ "mappings": { "properties": fields } })).await;
    for (id, document) in [
        ("object", json!({ "p": { "lat": 41.12, "lon": -71.34 } })),
        ("text", json!({ "p": "41.12,-71.34" })),
        ("hash", json!({ "p": "drm3btev3e86" })),
        ("list", json!({ "p": [-71.34, 41.12] })),
        ("wkt", json!({ "p": "POINT (-71.34 41.12)" })),
        ("geojson", json!({ "p": { "type": "Point", "coordinates": [-71.34, 41.12] } })),
        ("height", json!({ "p": [-71.34, 41.12, 7] })),
        ("many", json!({ "p": [{ "lat": 41.12, "lon": -71.34 }, [1, 2], "5,6"] })),
        ("null", json!({ "p": null, "nul": null })),
        ("bare", json!({ "bare": "1,2" })),
        ("col", json!({ "col": "1,2" })),
        ("none", json!({ "none": "1,2" })),
        ("soft", json!({ "soft": ["nowhere", "1,2"] })),
    ] {
        api.ok("PUT", &format!("/g/_doc/{id}?refresh"), document).await;
    }
    api
}

fn ids(answer: &Value) -> Vec<&str> {
    let hits = answer["hits"]["hits"].as_array().unwrap();
    let mut ids: Vec<_> = hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect();
    ids.sort_unstable();
    ids
}

#[tokio::test(flavor = "multi_thread")]
async fn points_are_read_in_every_form() {
    let api = filled().await;
    let body = json!({ "size": 20, "docvalue_fields": ["p", "nul", "soft"] });
    let answer = api.ok("POST", "/g/_search", body).await;
    let here = "41.1199999647215, -71.34000004269183";
    for hit in answer["hits"]["hits"].as_array().unwrap() {
        let fields = &hit["fields"];
        let wanted = match hit["_id"].as_str().unwrap() {
            "many" => {
                json!({ "p": ["1.9999999646097422, 0.9999999403953552", "4.999999995343387, 5.999999977648258", here] })
            }
            "null" => json!({ "nul": ["3.999999971129, 2.999999988824129"] }),
            "soft" => json!({ "soft": ["0.9999999823048711, 1.9999999646097422"] }),
            "bare" | "col" | "none" => Value::Null,
            "hash" => json!({ "p": ["41.119999922811985, -71.34000029414892"] }),
            _ => json!({ "p": [here] }),
        };
        assert_eq!(*fields, wanted, "{hit}");
    }
    for (document, reason) in [
        (json!({ "p": "91,0" }), "illegal latitude value [91.0]"),
        (json!({ "p": [190, 0] }), "illegal longitude value [190.0]"),
        (json!({ "p": "nowhere" }), "unsupported symbol [o] in geohash [nowhere]"),
        (json!({ "p": { "lat": 1 } }), "Required [lon]"),
        (json!({ "p": true }), "geo_point expected"),
        (json!({ "flat": [1, 2, 3] }), "found Z value [3.0] but [ignore_z_value] parameter is [false]"),
    ] {
        let (status, answer) = api.call("PUT", "/g/_doc/new", document.clone()).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{document}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn points_are_shown_the_way_they_are_asked_for() {
    let api = filled().await;
    let of = async |id: &str, options: Value| {
        let mut body = json!({ "query": { "ids": { "values": [id] } }, "_source": false });
        body.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        api.ok("POST", "/g/_search", body).await["hits"]["hits"][0].clone()
    };
    let many = of("many", json!({ "fields": ["p", { "field": "p", "format": "wkt" }] })).await;
    assert_eq!(many["fields"]["p"], json!(["POINT (-71.34 41.12)", "POINT (1.0 2.0)", "POINT (6.0 5.0)"]));
    let bare = of("bare", json!({ "fields": ["*"] })).await;
    assert_eq!(bare["fields"], json!({ "bare": [{ "type": "Point", "coordinates": [2.0, 1.0] }] }));
    let soft = of("soft", json!({ "fields": ["soft"] })).await;
    assert_eq!(soft["_ignored"], json!(["soft"]));
    assert_eq!(soft["fields"]["soft"], json!([{ "type": "Point", "coordinates": [2.0, 1.0] }]));
    let script = "doc['p'].size() + ' ' + doc['p'].arcDistance(41.0, -71.0)";
    let list = of("list", json!({ "script_fields": { "f": { "script": script } } })).await;
    assert_eq!(list["fields"]["f"], json!(["1 31475.113454432205"]));

    for (body, reason) in [
        (
            json!({ "docvalue_fields": ["bare"] }),
            "Can't load fielddata on [bare] because fielddata is unsupported on fields of type [geo_point]",
        ),
        (
            json!({ "docvalue_fields": [{ "field": "p", "format": "x" }] }),
            "Field [p] of type [geo_point] does not support custom formats",
        ),
        (json!({ "sort": ["p"] }), "can't sort on geo_point or point field"),
        (json!({ "query": { "term": { "p": "1,2" } } }), "Geometry fields do not support exact searching"),
        (json!({ "query": { "match": { "p": "x" } } }), "does not support match queries"),
        (json!({ "query": { "range": { "p": { "gte": 1 } } } }), "does not support range queries"),
        (json!({ "aggs": { "a": { "avg": { "field": "p" } } } }), "is not supported for aggregation [avg]"),
    ] {
        let (status, answer) = api.call("POST", "/g/_search", body.clone()).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{body}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_with_a_point_are_known() {
    let api = filled().await;
    for (field, wanted) in [
        ("p", vec!["geojson", "hash", "height", "list", "many", "object", "text", "wkt"]),
        ("bare", vec!["bare"]),
        ("col", vec!["col"]),
        ("none", vec![]),
        ("soft", vec!["soft"]),
        ("nul", vec!["null"]),
    ] {
        let body = json!({ "size": 20, "query": { "exists": { "field": field } } });
        assert_eq!(ids(&api.ok("POST", "/g/_search", body).await), wanted, "{field}");
    }
    let aggs = json!({
        "count": { "value_count": { "field": "p" } }, "kinds": { "cardinality": { "field": "p" } },
        "without": { "missing": { "field": "p" } },
    });
    let answer = api.ok("POST", "/g/_search", json!({ "size": 0, "aggs": aggs })).await;
    let found = ["count", "kinds"].map(|name| answer["aggregations"][name]["value"].as_u64());
    assert_eq!(found, [Some(10), Some(4)]);
    assert_eq!(answer["aggregations"]["without"]["doc_count"], 5);

    let known = api.ok("GET", "/g/_field_caps?fields=p,bare,none", Value::Null).await;
    for (field, searchable, aggregatable) in
        [("p", true, true), ("bare", true, false), ("none", false, false)]
    {
        let told = &known["fields"][field]["geo_point"];
        assert_eq!((&told["searchable"], &told["aggregatable"]), (&searchable.into(), &aggregatable.into()));
    }
}
