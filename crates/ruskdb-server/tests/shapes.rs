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

/// The same shapes on the earth and on a flat map, each held in all ways there
/// are.
async fn shapes() -> Api {
    let api = Api::new();
    let ways = |kind: &str| {
        json!({
            "type": "object", "properties": {
                "all": { "type": kind },
                "bare": { "type": kind, "doc_values": false },
                "col": { "type": kind, "index": false }
            }
        })
    };
    let properties = json!({ "geo": ways("geo_shape"), "flat": ways("shape") });
    api.ok("PUT", "/s", json!({ "mappings": { "properties": properties } })).await;
    let square = "(0 0, 10 0, 10 10, 0 10, 0 0)";
    for (id, shape) in [
        ("box", json!(format!("POLYGON ({square})"))),
        ("hole", json!(format!("POLYGON ({square}, (2 2, 2 8, 8 8, 8 2, 2 2))"))),
        ("next", json!("BBOX (10, 20, 10, 0)")),
        ("line", json!("LINESTRING (1 1, 9 9)")),
        ("pin", json!("POINT (5 5)")),
        ("edge", json!("POINT (0 5)")),
        ("two", json!(["POINT (5 5)", "POLYGON ((40 40, 41 40, 41 41, 40 40))"])),
        ("far", json!({ "type": "MultiPoint", "coordinates": [[60, 60], [61, 61]] })),
        ("none", json!([])),
    ] {
        let ways = json!({ "all": shape, "bare": shape, "col": shape });
        api.ok("PUT", &format!("/s/_doc/{id}?refresh"), json!({ "geo": ways, "flat": ways })).await;
    }
    api
}

#[tokio::test(flavor = "multi_thread")]
async fn shapes_lie_to_shapes() {
    let api = shapes().await;
    let circle = |radius: &str| json!({ "type": "circle", "coordinates": [5, 5], "radius": radius });
    for (shape, found) in [
        (
            json!("BBOX (0, 10, 10, 0)"),
            ["box edge hole line next pin two", "far", "box edge hole line pin", ""],
        ),
        (
            json!("POLYGON ((-1 -1, 11 -1, 11 11, -1 11, -1 -1), (3 3, 3 7, 7 7, 7 3, 3 3))"),
            ["box edge hole line next", "far pin two", "edge hole", ""],
        ),
        (json!("BBOX (3, 4, 4, 3)"), ["box line", "edge far hole next pin two", "", "box"]),
        (json!("POINT (0 5)"), ["box edge hole", "far line next pin two", "edge", "box edge hole"]),
        (json!("MULTIPOINT (1 5, 9 9)"), ["box hole line", "edge far next pin two", "", "box hole"]),
        (json!("LINESTRING (0 1, 0 2)"), ["box hole", "edge far line next pin two", "", ""]),
        (
            json!("GEOMETRYCOLLECTION (POINT (60 60), BBOX (4, 6, 6, 4))"),
            ["box far line pin two", "edge hole next", "pin", ""],
        ),
        (circle("0.5"), ["box line pin two", "edge far hole next", "pin", "box"]),
        (json!("POINT EMPTY"), ["", "", "", ""]),
    ] {
        for (kind, clause) in [("geo", "geo_shape"), ("flat", "shape")] {
            for (way, (relation, wanted)) in ["all", "bare", "col"]
                .iter()
                .flat_map(|way| RELATIONS.iter().zip(found).map(move |r| (way, r)))
            {
                let mut shape = shape.clone();
                if kind == "geo" && shape.is_object() {
                    shape = circle("60km");
                }
                let name = format!("{kind}.{way}");
                let query = json!({ clause: { &name: { "shape": shape, "relation": relation } } });
                let (status, answer) = api.call("POST", "/s/_search", json!({ "query": query })).await;
                // On the earth nothing is asked to be within a line.
                if kind == "geo" && *relation == "within" && shape.to_string().contains("LINE") {
                    assert!(answer.to_string().contains("found an unsupported shape Line"), "{answer}");
                } else {
                    assert!(status == 200 && ids(&answer) == wanted, "{query}: {answer}");
                }
            }
        }
    }
}

/// Sums of floating point numbers end a little beyond the poles.
#[tokio::test(flavor = "multi_thread")]
async fn polygons_reach_the_poles() {
    let api = Api::new();
    let fields = json!({ "g": { "type": "geo_shape" }, "p": { "type": "geo_point" } });
    api.ok("PUT", "/s", json!({ "mappings": { "properties": fields } })).await;
    let to = |lat: &str| format!("POLYGON ((-30 0, 40 0, 40 {lat}, -30 {lat}, -30 0))");
    let north = to("90.00000000000001");
    for (id, document) in [
        ("a", json!({ "g": north })),
        ("b", json!({ "g": to("-90.00000000000001") })),
        ("c", json!({ "g": to("95") })),
        ("d", json!({ "p": [10, 75] })),
        ("e", json!({ "p": [100, 75] })),
    ] {
        api.ok("PUT", &format!("/s/_doc/{id}?refresh"), document).await;
    }
    for (field, shape, found) in [
        ("g", "POINT (10 75)", "a c"),
        ("g", "POINT (10 89.99)", "a"),
        ("g", "POINT (10 -75)", "b"),
        ("g", "POINT (100 75)", ""),
        ("g", "POINT (-170 89.99)", ""),
        ("p", &north, "d"),
    ] {
        let query = json!({ "query": { "geo_shape": { field: { "shape": shape } } } });
        assert_eq!(ids(&api.ok("POST", "/s/_search", query).await), found, "{shape}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn boxes_on_a_flat_map_may_be_turned_round() {
    let api = Api::new();
    let fields = json!({ "s": { "type": "shape" }, "g": { "type": "geo_shape" } });
    api.ok("PUT", "/s", json!({ "mappings": { "properties": fields } })).await;
    let turned = json!({ "type": "envelope", "coordinates": [[10, 10], [0, 0]] });
    for (id, shape) in [
        ("a", &turned),
        ("b", &json!("BBOX (170, -170, 10, 0)")),
        ("c", &json!("GEOMETRYCOLLECTION (BBOX (10, 0, 10, 0), POINT (50 50))")),
        ("d", &json!("BBOX (0, 10, 10, 0)")),
    ] {
        api.ok("PUT", &format!("/s/_doc/{id}?refresh"), json!({ "s": shape, "g": shape })).await;
    }
    let asked = |field: &str, asked: Value| {
        let clause = if field == "s" { "shape" } else { "geo_shape" };
        json!({ "query": { clause: { field: asked } }, "fields": [{ "field": "s", "format": "wkt" }] })
    };
    for (at, on_flat, on_earth) in
        [("POINT (5 5)", "a b c d", "d"), ("POINT (-100 5)", "b", "a c"), ("POINT (175 5)", "", "a b c")]
    {
        for (field, found) in [("s", on_flat), ("g", on_earth)] {
            let answer = api.ok("POST", "/s/_search", asked(field, json!({ "shape": at }))).await;
            assert_eq!(ids(&answer), found, "{field} {at}");
        }
    }
    let answer = api.ok("POST", "/s/_search", asked("s", json!({ "shape": "POINT (-100 5)" }))).await;
    assert_eq!(answer["hits"]["hits"][0]["fields"]["s"], json!(["BBOX (170.0, -170.0, 10.0, 0.0)"]));
    // To ask for one is an error, wherever it is from.
    for from in
        [json!({ "shape": turned }), json!({ "indexed_shape": { "index": "s", "id": "a", "path": "s" } })]
    {
        let (status, answer) = api.call("POST", "/s/_search", asked("s", from)).await;
        assert!(status == 400 && answer.to_string().contains("minX must be lower than maxX"), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn polygons_on_a_flat_map_are_judged_as_they_are_held() {
    let api = Api::new();
    let fields = json!({ "s": { "type": "shape" }, "g": { "type": "geo_shape" } });
    api.ok("PUT", "/s", json!({ "mappings": { "properties": fields } })).await;
    // Rounded to the numbers of the index it does not cross itself any more.
    let small = "POLYGON ((13.447958077342353 52.2299347118983, 13.447995730677894 52.229943938527654, \
                 13.448011986319868 52.229916349884114, 13.448063515637257 52.22995567378255, \
                 13.447958077342353 52.2299347118983))";
    api.ok("PUT", "/s/_doc/a", json!({ "s": small })).await;
    let flat = "POLYGON ((16777216 0, 16777217 0, 16777217 1, 16777216 0))";
    for (document, reason) in [
        (json!({ "g": small }), "Polygon self-intersection"),
        (json!({ "s": flat }), "at least three non-collinear points required"),
        (json!({ "s": "BBOX (5, 9, 5, 5)" }), "at least three non-collinear points required"),
    ] {
        let (status, answer) = api.call("PUT", "/s/_doc/b", document).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_shapes_of_a_field_may_be_a_list() {
    let api = Api::new();
    let point = json!({ "type": "Point", "coordinates": [1, 2] });
    for kind in ["geo_shape", "shape"] {
        let index = format!("/{kind}");
        let template = json!({
            "match_mapping_type": "object", "match": "at*", "mapping": { "type": kind }
        });
        api.ok("PUT", &index, json!({ "mappings": { "dynamic_templates": [{ "s": template }] } })).await;
        for (list, reason) in [
            (json!([1, 2]), "shape must be an object consisting of type and coordinates"),
            (json!(["nonsense"]), "Unknown geometry type: nonsense"),
            (json!([{}]), "Required [type]"),
        ] {
            let (status, answer) = api.call("PUT", &format!("{index}/_doc/0"), json!({ "at": list })).await;
            assert!(status == 400 && answer.to_string().contains(reason), "{answer}");
        }
        let mapping = api.ok("GET", &format!("{index}/_mapping"), json!(null)).await;
        assert_eq!(mapping[kind]["mappings"]["properties"], Value::Null);
        // One shape may stand for a list of them.
        let alone = json!({ "type": "GeometryCollection", "geometries": point });
        for (id, document) in [
            ("a", json!({ "at": ["POINT (3 4)", point] })),
            ("b", json!({ "at": point })),
            ("c", json!({ "at": alone })),
        ] {
            api.ok("PUT", &format!("{index}/_doc/{id}?refresh"), document).await;
        }
        for (shape, found) in [(json!("POINT (3 4)"), "a"), (point.clone(), "a b c"), (alone, "a b c")] {
            let query = json!({ "query": { kind: { "at": { "shape": shape } } } });
            assert_eq!(ids(&api.ok("POST", &format!("{index}/_search"), query).await), found, "{shape}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn other_clauses_find_shapes_on_the_earth() {
    let api = shapes().await;
    let distance =
        |distance: &str, name: &str, at: Value| json!({ "geo_distance": { "distance": distance, name: at } });
    let sides = |name: &str, top: i32, left: i32, bottom: i32, right: i32| {
        let sides = json!({ "top": top, "left": left, "bottom": bottom, "right": right });
        json!({ "geo_bounding_box": { name: sides } })
    };
    for way in ["all", "bare", "col"] {
        let name = &format!("geo.{way}");
        for (query, wanted) in [
            (distance("600km", name, json!([14, 5])), "box hole next"),
            (distance("100km", name, json!([5, 5])), "box line pin two"),
            (sides(name, 61, 59, 40, 60), "far"),
            // Across the date line.
            (sides(name, 6, 175, 4, 1), "box edge hole"),
            (json!({ "geo_grid": { name: { "geotile": "3/4/3" } } }), "box edge hole line next pin two"),
            (json!({ "exists": { "field": name } }), "box edge far hole line next pin two"),
            (json!({ "bool": { "must_not": { "exists": { "field": name } } } }), "none"),
        ] {
            let answer = api.ok("POST", "/s/_search", json!({ "query": query })).await;
            assert_eq!(ids(&answer), wanted, "{query}");
        }
    }
    let triangle = json!([[0, 0], [1, 0], [1, 1]]);
    let point = json!({ "shape": "POINT (1 2)" });
    for (query, reason) in [
        (json!({ "geo_polygon": { "geo.all": { "points": triangle } } }), "is not a geo_point field"),
        (
            distance("1km", "flat.all", json!([1, 2])),
            "Field [flat.all] is of unsupported type [shape] for [geo_distance] query",
        ),
        (json!({ "geo_shape": { "flat.all": point } }), "unsupported type [shape] for [geo_shape] query"),
        (json!({ "shape": { "geo.all": point } }), "unsupported type [geo_shape] for [shape] query"),
        (json!({ "term": { "geo.all": "POINT (1 2)" } }), "Geometry fields do not support exact searching"),
        (json!({ "range": { "flat.all": { "gte": 1 } } }), "of type [shape] does not support range queries"),
        (json!({ "match": { "geo.all": "a" } }), "of type [geo_shape] does not support match queries"),
    ] {
        let (status, answer) = api.call("POST", "/s/_search", json!({ "query": query.clone() })).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{query}: {answer}");
    }
    for (more, reason) in [
        (json!({ "sort": ["geo.all"] }), "geo_shape"),
        (
            json!({ "aggs": { "a": { "terms": { "field": "geo.all" } } } }),
            "not supported for aggregation [terms]",
        ),
        (json!({ "docvalue_fields": ["flat.all"] }), "not supported by geo_shape or shape doc values"),
        (json!({ "script_fields": { "a": { "script": "doc['geo.all'].size()" } } }), "cannot be read"),
    ] {
        let (status, answer) = api.call("POST", "/s/_search", more.clone()).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{more}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn places_on_a_flat_map_lie_to_shapes() {
    let api = Api::new();
    let properties = json!({
        "all": { "type": "point" }, "bare": { "type": "point", "doc_values": false },
        "col": { "type": "point", "index": false }, "or": { "type": "point", "null_value": "1000,1000" }
    });
    api.ok("PUT", "/f", json!({ "mappings": { "properties": properties } })).await;
    for (id, places) in [
        ("a", json!({ "x": 500, "y": 5 })),
        ("b", json!("POINT (500 5)")),
        ("c", json!([[500, 5], "-2e9, 7"])),
        ("d", json!([0.5, -300])),
    ] {
        let document = json!({ "all": places, "bare": places, "col": places, "or": null });
        api.ok("PUT", &format!("/f/_doc/{id}?refresh"), document).await;
    }
    for (shape, found) in [
        (json!("BBOX (400, 600, 10, 0)"), ["a b c", "d", "a b", ""]),
        (json!("POINT (500 5)"), ["a b c", "d", "a b", "a b c"]),
        (json!("LINESTRING (0 0, 1000 10)"), ["a b c", "d", "a b", ""]),
        (json!("CIRCLE (0 -300 0.5)"), ["d", "a b c", "d", ""]),
        (json!("MULTIPOINT (500 5, -2000000000 7)"), ["a b c", "d", "a b c", "c"]),
    ] {
        for name in ["all", "bare", "col"] {
            for (relation, wanted) in RELATIONS.iter().zip(found) {
                let query = json!({ "shape": { name: { "shape": shape, "relation": relation } } });
                let answer = api.ok("POST", "/f/_search", json!({ "query": query })).await;
                assert_eq!(ids(&answer), wanted, "{query}");
            }
        }
    }
    let query = json!({ "shape": { "or": { "shape": "POINT (1000 1000)" } } });
    assert_eq!(ids(&api.ok("POST", "/f/_search", json!({ "query": query })).await), "a b c d");
    for (shape, reason) in [
        ("POINT EMPTY", "geometries must not be empty"),
        ("BBOX (179, -179, 1, 0)", "minX must be lower than maxX, got 179.0 > -179.0"),
    ] {
        let query = json!({ "shape": { "all": { "shape": shape } } });
        let (status, answer) = api.call("POST", "/f/_search", json!({ "query": query })).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{shape}: {answer}");
    }
    let bad = json!({ "all": { "x": 1e39, "y": 0 } });
    let (status, answer) = api.call("PUT", "/f/_doc/e", bad).await;
    assert!(status == 400 && answer.to_string().contains("invalid value 1e39"), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn shapes_are_shown_as_asked() {
    let api = Api::new();
    let properties = json!({
        "g": { "type": "geo_shape", "store": true, "ignore_malformed": true },
        "s": { "type": "shape", "ignore_malformed": true }, "x": { "type": "point" }
    });
    api.ok("PUT", "/w", json!({ "mappings": { "properties": properties } })).await;
    let across = "LINESTRING (170 0, 190 10)";
    let crossed = "POLYGON ((0 0, 9 9, 9 0, 0 9, 0 0))";
    let documents = [
        json!({ "g": across, "s": across, "x": "1,2" }),
        json!({ "g": crossed, "s": crossed, "x": [3, 4, 5] }),
        json!({ "g": "BBOX (1, 2, 4, 3)", "s": "POINT EMPTY" }),
    ];
    for (id, document) in documents.iter().enumerate() {
        api.ok("PUT", &format!("/w/_doc/{id}?refresh"), document.clone()).await;
    }
    let shown = async |id: usize, format: &str| {
        let fields = ["g", "s", "x"].map(|field| json!({ "field": field, "format": format }));
        let query = json!({ "ids": { "values": [id.to_string()] } });
        let answer = api.ok("POST", "/w/_search", json!({ "query": query, "fields": fields })).await;
        let hit = &answer["hits"]["hits"][0];
        (hit["fields"].clone(), hit["_ignored"].clone())
    };
    // On the earth it is cut in two, and what is left out is not shown.
    let halves = "MULTILINESTRING ((170.0 0.0, 180.0 5.0),(-180.0 5.0, -170.0 10.0))";
    let given = "LINESTRING (170.0 0.0, 190.0 10.0)";
    let wanted = json!({ "g": [halves], "s": [given], "x": ["POINT (1.0 2.0)"] });
    assert_eq!(shown(0, "wkt").await, (wanted, Value::Null));
    let crossed = "POLYGON ((0.0 0.0, 9.0 9.0, 9.0 0.0, 0.0 9.0, 0.0 0.0))";
    let wanted = json!({ "s": [crossed], "x": ["POINT (3.0 4.0)"] });
    assert_eq!(shown(1, "wkt").await, (wanted, json!(["g", "s"])));
    let wanted = json!({
        "g": [{ "type": "Envelope", "coordinates": [[1.0, 4.0], [2.0, 3.0]] }],
        "s": [{ "type": "Point", "coordinates": [0.0, 0.0] }]
    });
    assert_eq!(shown(2, "geojson").await, (wanted, Value::Null));
    let answer = api.ok("GET", "/w/_doc/2?stored_fields=g", json!(null)).await;
    let stored = answer["fields"]["g"][0].as_str().unwrap();
    assert!(stored.starts_with("ARIAAAA"), "{answer}");
}

/// Large shapes are often left out of the source.
#[tokio::test(flavor = "multi_thread")]
async fn stored_shapes_are_shown_without_the_source() {
    let api = Api::new();
    let stored = json!({ "type": "geo_shape", "store": true });
    let properties = json!({
        "g": stored, "o": { "properties": { "g": stored } }, "from": { "type": "geo_shape", "copy_to": "g" },
        "bare": { "type": "geo_shape" }, "p": { "type": "geo_point", "store": true }
    });
    let document = json!({
        "g": ["LINESTRING (170 0, 190 10)", "POINT (1 2)"], "o": { "g": "BBOX (1, 2, 2, 1)" },
        "from": "POINT (5 6)", "bare": "POINT (1 2)", "p": [1, 2]
    });
    for (index, source) in [("/less", json!({ "excludes": ["*"] })), ("/off", json!({ "enabled": false }))] {
        let mappings = json!({ "_source": source, "properties": properties });
        api.ok("PUT", index, json!({ "mappings": mappings })).await;
        api.ok("PUT", &format!("{index}/_doc/1?refresh"), document.clone()).await;
        let fields = json!([{ "field": "*g", "format": "wkt" }, "p", "bare", "from"]);
        let answer = api.ok("POST", &format!("{index}/_search"), json!({ "fields": fields })).await;
        let mut found = answer["hits"]["hits"][0]["fields"].clone();
        found["g"].as_array_mut().unwrap().sort_by_key(Value::to_string);
        let halves = "MULTILINESTRING ((170.0 0.0, 180.0 5.0),(-180.0 5.0, -170.0 10.0))";
        let wanted = json!({
            "g": [halves, "POINT (1.0 2.0)", "POINT (5.0 6.0)"], "o.g": ["BBOX (1.0, 2.0, 2.0, 1.0)"]
        });
        assert_eq!(found, wanted, "{index}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn costly_shapes_are_stopped() {
    let api = Api::new();
    let properties = json!({ "g": { "type": "geo_shape" }, "s": { "type": "shape" } });
    api.ok("PUT", "/g", json!({ "mappings": { "properties": properties } })).await;
    api.ok("PUT", "/g/_doc/1?refresh", json!({ "g": "POINT (1 1)", "s": "POINT (1 1)" })).await;

    // Ten times around the earth and back, so that each edge is cut into ten.
    let around: Vec<_> = (0..100_000).map(|n| json!([3590 * (n % 2), 0])).collect();
    let around = json!({ "type": "LineString", "coordinates": around });
    let too_often = "a shape must not cross the date line that often";
    let (status, answer) = api.call("PUT", "/g/_doc/2", json!({ "g": around })).await;
    assert!(status == 400 && answer.to_string().contains(too_often), "{answer}");
    // It is not cut on a flat map.
    api.ok("PUT", "/g/_doc/2?refresh", json!({ "s": around })).await;

    let search =
        |shape: &Value| json!({ "timeout": "1nanos", "query": { "geo_shape": { "g": { "shape": shape } } } });
    for shape in [&around, &json!("BBOX (0, 2, 2, 0)")] {
        let answer = api.ok("POST", "/g/_search", search(shape)).await;
        assert_eq!((&answer["timed_out"], ids(&answer)), (&json!(true), String::new()));
    }
    let query = json!({ "geo_shape": { "g": { "shape": around } } });
    let (status, answer) = api.call("POST", "/g/_search", json!({ "query": query })).await;
    assert!(status == 400 && answer.to_string().contains(too_often), "{answer}");
}

/// Each object has shapes of its own, and what includes them has all of them.
#[tokio::test(flavor = "multi_thread")]
async fn shapes_in_nested_objects_lie_by_themselves() {
    let api = Api::new();
    let kinds = json!({ "g": { "type": "geo_shape" }, "s": { "type": "shape" }, "x": { "type": "point" } });
    let inner = json!({ "type": "nested", "include_in_root": true, "properties": kinds });
    let mappings = json!({ "properties": {
        "o": { "type": "nested", "properties": kinds },
        "all": { "type": "nested", "include_in_parent": true, "properties": kinds },
        "far": { "type": "nested", "properties": { "in": inner } }
    } });
    api.ok("PUT", "/n", json!({ "mappings": mappings })).await;
    let object = |shapes: Value, places: Value| json!({ "g": shapes, "s": shapes, "x": places });
    let (low, high) = ("BBOX (0, 10, 10, 0)", "BBOX (20, 30, 30, 20)");
    for (id, objects) in [
        ("a", json!([object(json!(low), json!([5, 5])), object(json!(high), json!([25, 25]))])),
        ("b", json!([object(json!([low, high]), json!([[5, 5], [25, 25]]))])),
        ("c", json!([object(json!("LINESTRING (1 1, 2 2)"), json!([])), {}])),
        ("d", json!([object(json!("POINT (5 5)"), json!([5, 5]))])),
        ("e", json!([])),
    ] {
        let document = json!({ "o": objects, "all": objects, "far": [{ "in": objects }, {}] });
        api.ok("PUT", &format!("/n/_doc/{id}?refresh"), document).await;
    }
    let both = "GEOMETRYCOLLECTION (POINT (5 5), POINT (25 25))";
    // By single objects, and by all of a document together: each time for the
    // shapes, and for the places, which `c` has none of. Elasticsearch does
    // not take `a` where all are included, as it has two objects with shapes.
    let asked = [
        ("BBOX (15, 40, 40, 15)", "intersects", ["a b", "a b"], ["a b", "a b"]),
        ("BBOX (15, 40, 40, 15)", "within", ["a", "a"], ["", ""]),
        ("BBOX (-1, 11, 11, -1)", "within", ["a c d", "a d"], ["c d", "d"]),
        (both, "contains", ["b", "b"], ["a b", "a b"]),
        ("POINT (5 5)", "disjoint", ["a c", "a"], ["c", ""]),
    ];
    for merged in [false, true] {
        if merged {
            api.ok("POST", "/n/_forcemerge?max_num_segments=1", json!({})).await;
        }
        for (shape, relation, by_object, whole) in &asked {
            for (kind, field, number) in [("geo_shape", "g", 0), ("shape", "s", 0), ("shape", "x", 1)] {
                let clause = |path: &str| json!({ kind: { format!("{path}.{field}"): { "shape": shape, "relation": relation } } });
                for path in ["o", "all", "far.in"] {
                    let query = json!({ "nested": { "path": path, "query": clause(path) } });
                    let answer = api.ok("POST", "/n/_search", json!({ "query": query })).await;
                    assert_eq!(ids(&answer), by_object[number], "{query}");
                }
                for (path, wanted) in [("o", ""), ("all", whole[number]), ("far.in", whole[number])] {
                    let query = clause(path);
                    let answer = api.ok("POST", "/n/_search", json!({ "query": query })).await;
                    assert_eq!(ids(&answer), wanted, "{query}");
                }
            }
        }
    }
    let shown = json!({ "_source": false, "fields": [{ "field": "o.g", "format": "wkt" }] });
    let query = json!({ "geo_shape": { "o.g": { "shape": "POINT (25 25)" } } });
    let query = json!({ "nested": { "path": "o", "query": query, "inner_hits": shown } });
    let filter = json!({ "bool": { "filter": [query, { "ids": { "values": ["a"] } }] } });
    let answer = api.ok("POST", "/n/_search", json!({ "query": filter })).await;
    let hits = &answer["hits"]["hits"][0]["inner_hits"]["o"]["hits"]["hits"];
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["_nested"], json!({ "field": "o", "offset": 1 }));
    assert_eq!(hits[0]["fields"]["o"][0]["g"], json!(["BBOX (20.0, 30.0, 30.0, 20.0)"]));
}
