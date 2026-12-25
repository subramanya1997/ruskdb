//! Shapes, and how documents lie to them. The answers are those of
//! Elasticsearch 9.6.

mod common;

use common::Api;
use serde_json::{Value, json};

fn ids(answer: &Value) -> String {
    let hits = answer["hits"]["hits"].as_array().unwrap();
    let mut ids: Vec<_> = hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect();
    ids.sort_unstable();
    ids.join(" ")
}

const RELATIONS: [&str; 4] = ["intersects", "disjoint", "within", "contains"];

/// Some documents with points, held in all ways there are.
async fn points() -> Api {
    let api = Api::new();
    let script = "for (point in doc['p']) { emit(point.lat, point.lon) }";
    let mappings = json!({
        "runtime": { "made": { "type": "geo_point", "script": script } },
        "properties": {
            "k": { "type": "keyword" }, "p": { "type": "geo_point" },
            "bare": { "type": "geo_point", "doc_values": false },
            "col": { "type": "geo_point", "index": false },
            "none": { "type": "geo_point", "doc_values": false, "index": false }
        }
    });
    api.ok("PUT", "/p", json!({ "mappings": mappings })).await;
    for (id, points) in [
        ("a", json!([[5, 5]])),
        ("b", json!([[0, 0]])),
        ("c", json!([[5, 5], [20, 20]])),
        ("d", json!([[1, 1], [2, 2], [3, 3]])),
        ("e", json!([])),
        ("f", json!([[179.5, 0]])),
        ("g", json!([[-179.5, 0]])),
        ("h", json!([[10, 5]])),
        ("l", json!([[2.5, 2.5], [5, 5], [20, 20]])),
    ] {
        let document = json!({ "k": id, "p": points, "bare": points, "col": points, "none": points });
        api.ok("PUT", &format!("/p/_doc/{id}?refresh"), document).await;
    }
    api
}

#[tokio::test(flavor = "multi_thread")]
async fn points_lie_to_shapes() {
    let api = points().await;
    let square = "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))";
    let both = json!({ "type": "GeometryCollection", "geometries": [
        { "type": "Point", "coordinates": [20, 20] },
        { "type": "Polygon", "coordinates": [[[0, 0], [6, 0], [6, 6], [0, 6], [0, 0]]] }
    ] });
    for (shape, found) in [
        (json!(square), ["a b c d h l", "f g", "a b d h", ""]),
        // The edges of a hole are not found.
        (
            json!("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0), (1 1, 1 5, 5 5, 5 1, 1 1))"),
            ["b h", "a c d f g l", "b h", ""],
        ),
        (json!("POINT (5 5)"), ["a c l", "b d f g h", "a", "a c l"]),
        (json!("MULTIPOINT (5 5, 20 20)"), ["a c l", "b d f g h", "a c", "c l"]),
        (both, ["a b c d l", "f g h", "a b c d l", ""]),
        (json!("BBOX (179, -179, 1, -1)"), ["f g", "a b c d h l", "f g", ""]),
        (
            json!({ "type": "circle", "coordinates": [180, 0], "radius": "100km" }),
            ["f g", "a b c d h l", "f g", ""],
        ),
        (json!("POINT EMPTY"), ["", "", "", ""]),
    ] {
        for field in ["p", "bare", "col", "made"] {
            for (relation, wanted) in RELATIONS.iter().zip(found) {
                let asked = json!({ "shape": shape, "relation": relation });
                let query = json!({ "query": { "geo_shape": { field: asked } } });
                let answer = api.ok("POST", "/p/_search", query).await;
                assert_eq!(ids(&answer), wanted, "{field} {relation} {shape}");
            }
        }
    }
    // Nothing is added to a score that is not asked for.
    let clause = |more: Value| {
        let mut clause = json!({ "p": { "shape": "POINT (5 5)" } });
        clause.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "geo_shape": clause })
    };
    for (query, score) in [
        (clause(json!({})), 0.0),
        (clause(json!({ "boost": 2 })), 2.0),
        (json!({ "constant_score": { "filter": clause(json!({})), "boost": 3 } }), 3.0),
    ] {
        let answer = api.ok("POST", "/p/_search", json!({ "query": query })).await;
        assert_eq!((ids(&answer), &answer["hits"]["max_score"]), ("a c l".into(), &json!(score)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shapes_that_make_no_sense_are_refused() {
    let api = points().await;
    let point = json!({ "shape": "POINT (5 5)" });
    let of = |shape: Value| json!({ "geo_shape": { "p": { "shape": shape } } });
    let with = |key: &str, value: Value| {
        let mut asked = point.clone();
        asked[key] = value;
        json!({ "geo_shape": { "p": asked } })
    };
    for (query, reason) in [
        (json!({ "geo_shape": {} }), "fieldName is required"),
        (json!({ "geo_shape": { "p": "POINT (5 5)" } }), "query does not support [p]"),
        (json!({ "geo_shape": { "k": point, "p": point } }), "point specified twice. [p]"),
        (json!({ "geo_shape": { "p": {} } }), "either shape or indexedShapeId is required"),
        (with("more", json!(1)), "query does not support [more]"),
        (with("relation", json!("beside")), "Unknown shape operation [beside ]"),
        (with("strategy", json!("fast")), "Unknown strategy [fast]"),
        (json!({ "geo_shape": { "no": point } }), "failed to find type for field [no]"),
        (
            json!({ "geo_shape": { "k": point } }),
            "Field [k] is of unsupported type [keyword] for [geo_shape] query",
        ),
        (
            json!({ "shape": { "p": point } }),
            "Field [p] is of unsupported type [geo_point] for [shape] query",
        ),
        (
            json!({ "geo_shape": { "none": point } }),
            "Cannot search on field [none] since it is not indexed nor has doc values.",
        ),
        (
            json!({ "geo_shape": { "p": { "shape": "LINESTRING (0 0, 5 5)", "relation": "within" } } }),
            "Exception creating query on Field [p] found an unsupported shape Line",
        ),
        (of(json!(5)), "shape must be an object consisting of type and coordinates"),
        (of(json!("nonsense")), "Unknown geometry type: nonsense"),
        (of(json!("BBOX (170, 190, 1, -1)")), "invalid longitude 190.0; must be between -180.0 and 180.0"),
        (of(json!("POLYGON ((0 0, 10 0, 0 0))")), "at least 4 polygon points required"),
    ] {
        let (status, answer) = api.call("POST", "/p/_search", json!({ "query": query.clone() })).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{query}: {answer}");
    }
    let ignored = json!({ "geo_shape": { "no": point, "ignore_unmapped": true } });
    assert_eq!(ids(&api.ok("POST", "/p/_search", json!({ "query": ignored })).await), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn shapes_are_taken_from_documents() {
    let api = points().await;
    let kept = json!({ "shape": "BBOX (0, 10, 10, 0)", "in": { "here": "POINT (5 5)" }, "n": 5 });
    api.ok("PUT", "/shapes/_doc/a?refresh", kept).await;
    let query = |from: Value| json!({ "geo_shape": { "p": { "indexed_shape": from } } });
    for (query, wanted) in [
        (query(json!({ "id": "a" })), "a b c d h l"),
        (query(json!({ "id": "a", "index": "shapes", "path": "in.here", "more": 1 })), "a c l"),
        (json!({ "bool": { "must_not": [query(json!({ "id": "a" }))] } }), "e f g"),
    ] {
        let answer = api.ok("POST", "/p/_search", json!({ "query": query })).await;
        assert_eq!(ids(&answer), wanted, "{query}");
    }
    let aggs = json!({ "f": { "filter": query(json!({ "id": "a", "path": "in.here" })) } });
    let answer = api.ok("POST", "/p/_search", json!({ "size": 0, "aggs": aggs })).await;
    assert_eq!(answer["aggregations"]["f"]["doc_count"], 3);
    for (from, wanted, reason) in [
        (json!({ "id": "b" }), 400, "Shape with ID [b] not found"),
        (
            json!({ "id": "a", "path": "in.there" }),
            400,
            "Shape with name [a] found but missing in.there field",
        ),
        (
            json!({ "id": "a", "path": "n" }),
            400,
            "shape must be an object consisting of type and coordinates",
        ),
        (json!({ "id": "a", "index": "none" }), 404, "no such index [none]"),
        (json!({ "index": "shapes" }), 400, "either shape or indexedShapeId is required"),
    ] {
        let (status, answer) = api.call("POST", "/p/_search", json!({ "query": query(from.clone()) })).await;
        assert!(status == wanted && answer.to_string().contains(reason), "{from}: {answer}");
    }
}
