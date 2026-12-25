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
        ("bar*", vec!["bare"]),
        ("co*", vec!["col"]),
        ("non*", vec![]),
        ("*u*l", vec!["null"]),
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

/// Points at the ends of the earth and around the middle of it.
async fn world() -> Api {
    let api = Api::new();
    let fields = json!({
        "p": { "type": "geo_point" }, "bare": { "type": "geo_point", "doc_values": false },
        "col": { "type": "geo_point", "index": false },
        "none": { "type": "geo_point", "index": false, "doc_values": false },
        "k": { "type": "keyword" },
    });
    api.ok("PUT", "/w", json!({ "mappings": { "properties": fields } })).await;
    for (id, lat, lon) in [
        ("a", 0.0, 0.0),
        ("b", 1.0, 1.0),
        ("c", -1.0, -1.0),
        ("np", 90.0, 0.0),
        ("np2", 90.0, 180.0),
        ("sp", -90.0, 0.0),
        ("e", 0.0, 180.0),
        ("w", 0.0, -180.0),
        ("e1", 1.0, 179.5),
        ("w1", 1.0, -179.5),
        ("x", 48.8566, 2.3522),
        ("near", 48.86, 2.36),
    ] {
        let point = json!([lon, lat]);
        let document = json!({ "p": point, "bare": point, "col": point, "none": point, "k": id });
        // Some of them in a segment of their own.
        api.ok("PUT", &format!("/w/_doc/{id}?refresh"), document).await;
    }
    let several = json!({ "p": [[10, 10], [-10, -10]], "k": "multi" });
    api.ok("PUT", "/w/_doc/multi", several).await;
    api.ok("PUT", "/w/_doc/nil?refresh", json!({ "k": "nil" })).await;
    api
}

#[tokio::test(flavor = "multi_thread")]
async fn points_are_found_by_where_they_are() {
    let api = world().await;
    let around = |distance: &str, lon: f64, lat: f64| json!({ "geo_distance": { "distance": distance, "p": [lon, lat] } });
    let sides = |top: f64, left: f64, bottom: f64, right: f64| {
        json!({ "geo_bounding_box": {
            "p": { "top": top, "left": left, "bottom": bottom, "right": right }, "validation_method": "COERCE",
        } })
    };
    let polygon = |points: Value| json!({ "geo_polygon": { "p": { "points": points } } });
    let cell = |grid: &str, name: &str| json!({ "geo_grid": { "p": { grid: name } } });
    for (query, wanted) in [
        (around("200km", 0.0, 0.0), "a b c"),
        (around("108nmi", 0.0, 0.0), "a b c"),
        (around("1km", 77.0, 90.0), "np np2"),
        (around("50km", 0.0, 89.9), "np np2"),
        (around("1km", -180.0, 0.0), "e w"),
        (around("200km", 179.9, 1.0), "e e1 w w1"),
        (around("10007km", 0.0, 0.0), "a b c multi near x"),
        (around("30000km", 0.0, 0.0), "a b c e e1 multi near np np2 sp w w1 x"),
        (around("0.01m", 2.3522, 48.8566), "x"),
        (json!({ "geo_distance": { "distance": "200km", "p": { "geohash": "s0" } } }), "a b c"),
        (sides(2.0, -2.0, -2.0, 2.0), "a b c"),
        (sides(2.0, 179.0, -2.0, -179.0), "e e1 w w1"),
        (sides(1.0, 180.0, -1.0, 180.0), "e"),
        (sides(1.0, 1.0, 1.0, 1.0), "b"),
        (sides(1.0, 1.0 + 1e-9, 1.0, 1.0), "b"),
        (sides(90.0, 0.0, 90.0, 0.0), "np"),
        (sides(91.0, 0.0, 89.0, 0.0), ""),
        (sides(2.0, 0.0, -2.0, 360.0), "a b c e e1 w w1"),
        (sides(91.0, -2.0, -2.0, 2.0), "a b c e e1 w w1"),
        (json!({ "geo_bounding_box": { "p": { "top_left": "s0", "bottom_right": "s0" } } }), "a b"),
        (json!({ "geo_bounding_box": { "p": { "wkt": "BBOX (-2, 2, 2, -2)" } } }), "a b c"),
        (polygon(json!([[-2, -2], [2, -2], [2, 2]])), "a c"),
        (polygon(json!([[0, 0], [2, 2], [2, 0], [0, 2]])), "a b"),
        // It does not go the short way.
        (polygon(json!([[170, -5], [-170, -5], [-170, 5], [170, 5]])), "a b c"),
        (cell("geohash", "s"), "a b multi"),
        (cell("geohash", "x"), "e e1"),
        (cell("geohash", "upb"), "np"),
        (cell("geotile", "1/1/1"), "a e"),
        (cell("geotile", "0/0/0"), "a b c e e1 multi near w w1 x"),
        (json!({ "geo_distance": { "distance": 200, "unit": "km", "bare": "0,0" } }), "a b c"),
        (json!({ "geo_distance": { "distance": 200, "unit": "km", "col": "s00000" } }), "a b c"),
        (json!({ "geo_distance": { "distance": "1m", "zz": [0, 0], "ignore_unmapped": true } }), ""),
        (json!({ "bool": { "must_not": around("10007km", 0.0, 0.0) } }), "e e1 nil np np2 sp w w1"),
        (json!({ "bool": { "filter": [around("200km", 0.0, 0.0), { "terms": { "k": ["b", "x"] } }] } }), "b"),
    ] {
        let answer = api.ok("POST", "/w/_search", json!({ "query": query, "size": 50 })).await;
        assert_eq!(ids(&answer).join(" "), wanted, "{query}");
        assert!(answer["hits"]["max_score"].as_f64().is_none_or(|score| score <= 1.0), "{answer}");
        let counted = api.ok("POST", "/w/_count", json!({ "query": query })).await;
        assert_eq!(counted["count"], wanted.split_whitespace().count(), "{query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn places_that_make_no_sense_are_refused() {
    let api = world().await;
    let circle = |more: Value| {
        let mut circle = json!({ "distance": "1km", "p": [0, 0] });
        circle.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "geo_distance": circle })
    };
    let sides = json!({ "top": 1, "left": 0, "bottom": 2, "right": 1 });
    for (query, reason) in [
        (circle(json!({ "distance": "0" })), "distance must be greater than zero"),
        (circle(json!({ "distance": "1 parsec" })), "For input string"),
        (circle(json!({ "unit": "parsec" })), "No distance unit match [parsec]"),
        (circle(json!({ "p": [0, 91] })), "[geo_distance] center point latitude is invalid: 91.0"),
        (circle(json!({ "p": { "type": "Point", "coordinates": [0, 0] } })), "does not support [p]"),
        (circle(json!({ "p": { "geohash": "a" } })), "unsupported symbol [a] in geohash [a]"),
        (circle(json!({ "p": { "geohash": "s0", "lat": 1, "lon": 1 } })), "not supported yet"),
        (circle(json!({ "distance_type": "crow" })), "No geo distance for [crow]"),
        (circle(json!({ "speed": 1 })), "unexpected field [speed]"),
        (json!({ "geo_distance": { "distance": "1km", "k": [0, 0] } }), "unsupported type [keyword]"),
        (json!({ "geo_distance": { "distance": "1km", "zz": [0, 0] } }), "failed to find geo field [zz]"),
        (json!({ "geo_distance": { "distance": "1km", "none": [0, 0] } }), "not indexed nor has doc values"),
        (json!({ "geo_bounding_box": { "p": sides } }), "top is below bottom corner: 1.0 vs. 2.0"),
        (json!({ "geo_bounding_box": { "p": { "top": 1 } } }), "bottom latitude is invalid: NaN"),
        // Over the pole, its upper side comes down on the lower one.
        (
            json!({ "geo_bounding_box": {
                "p": { "top": 100, "left": 0, "bottom": 85, "right": 1 }, "validation_method": "COERCE",
            } }),
            "max y cannot be less than min y",
        ),
        (json!({ "geo_polygon": { "p": { "points": [[0, 0], [1, 1]] } } }), "too few points"),
        (json!({ "geo_grid": { "p": { "geohash": "a" } } }), "unsupported symbol [a] in geohash [a]"),
        (json!({ "geo_grid": { "p": { "geotile": "1/2/0" } } }), "Zoom/X/Y combination is not valid: 1/2/0"),
        (json!({ "geo_grid": { "p": { "geohex": "811fbffffffffff" } } }), "not supported yet"),
    ] {
        let (status, answer) = api.call("POST", "/w/_search", json!({ "query": query })).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{query}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_sorted_by_how_far_they_are() {
    let api = world().await;
    let inf = || json!("Infinity");
    let (b, c) = (157249.5916907891, 157249.6015756357);
    let multi = json!({ "ids": { "values": ["multi", "a"] } });
    let all = json!({ "match_all": {} });
    for (query, sort, after, wanted) in [
        (&all, json!({ "p": [0, 0] }), None, json!({ "a": 0.0, "b": b, "c": c })),
        (&all, json!({ "p": [0, 0] }), Some(json!(b)), json!({ "c": c, "multi": 1568522.7148369243 })),
        (
            &all,
            json!({ "p": [0, 0], "order": "desc" }),
            None,
            json!({ "nil": inf(), "e": 20015114.352186374 }),
        ),
        (&all, json!({ "p": [0, 0], "unit": "mi" }), None, json!({ "a": 0.0, "b": 97.71036626773959 })),
        (&all, json!({ "p": ["0,0", [2.3, 48]] }), None, json!({ "a": 0.0, "x": 95327.53539327119 })),
        (
            &multi,
            json!({ "p": [0, 9] }),
            None,
            json!({ "a": 1000755.7176093169, "multi": 1102270.851205187 }),
        ),
        (&multi, json!({ "p": [0, 9], "mode": "max" }), None, json!({ "multi": 2385059.7811221723 })),
        (&multi, json!({ "p": [0, 9], "mode": "avg" }), None, json!({ "multi": 1743665.3161636796 })),
        (&all, json!({ "zz": [0, 0], "ignore_unmapped": true }), None, json!({ "a": inf() })),
    ] {
        // One way for a page of the nearest, another for everything else.
        for more in [None, Some(json!({ "k": "asc" }))] {
            let mut keys = vec![json!({ "_geo_distance": sort })];
            keys.extend(more.clone());
            let mut body = json!({ "query": query, "sort": keys, "size": 20 });
            if let Some(after) = &after {
                body["search_after"] = json!([after]);
                if more.is_some() {
                    body["search_after"] = json!([after, "b"]);
                }
            }
            let answer = api.ok("POST", "/w/_search", body.clone()).await;
            let hits = answer["hits"]["hits"].as_array().unwrap();
            for (id, distance) in wanted.as_object().unwrap() {
                let hit = hits.iter().find(|hit| hit["_id"] == **id).unwrap();
                assert_eq!(hit["sort"][0], *distance, "{body} {id}");
            }
            // A short page has the same as the start of a long one.
            for size in 1..hits.len() {
                body["size"] = json!(size);
                let page = api.ok("POST", "/w/_search", body.clone()).await;
                assert_eq!(page["hits"]["hits"].as_array().unwrap()[..], hits[..size], "{body}");
            }
        }
    }
    for (sort, reason) in [
        (json!({ "p": [0, 91] }), "illegal latitude value [91.0] for [GeoDistanceSort]"),
        (json!({ "p": [0, 0], "mode": "sum" }), "sort_mode [sum] isn't supported"),
        (
            json!({ "p": [0, 0], "nested": { "path": "k" } }),
            "[nested] failed to find nested object under path [k]",
        ),
        (json!({ "p": [0, 0], "k": [0, 0] }), "takes one field"),
        (json!({ "order": "asc" }), "needs at least one point"),
        (json!({ "k": [0, 0] }), "unable to apply geo distance sort to field [k] of type [keyword]"),
        (json!({ "zz": [0, 0] }), "failed to find mapper for [zz] for geo distance based sort"),
        (json!({ "bare": [0, 0] }), "Can't load fielddata on [bare]"),
    ] {
        let body = json!({ "sort": [{ "_geo_distance": sort }] });
        let (status, answer) = api.call("POST", "/w/_search", body).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{sort}: {answer}");
    }
}

#[tokio::test]
async fn what_is_far_away_counts_for_less() {
    let api = Api::new();
    let fields = json!({ "p": { "type": "geo_point" } });
    api.ok("PUT", "/d", json!({ "mappings": { "properties": fields } })).await;
    for (id, document) in [
        ("a", json!({ "p": [0, 0] })),
        ("b", json!({ "p": [1, 1] })),
        ("date", json!({ "p": [179.95, 0] })),
        ("over", json!({ "p": [-179.95, 0] })),
        ("multi", json!({ "p": [[0, 9], [0, 20], [0, 30]] })),
        ("nil", json!({ "k": 1 })),
    ] {
        api.ok("PUT", &format!("/d/_doc/{id}?refresh"), document).await;
    }
    let search = |functions: &Value| {
        let mut score = functions.clone();
        score["query"] = json!({ "match_all": {} });
        json!({ "query": { "function_score": score } })
    };
    for (functions, wanted) in [
        (
            json!({ "gauss": { "p": { "origin": [0, 0], "scale": "200km" } } }),
            json!({ "a": 1.0, "nil": 1.0, "b": 0.6514896, "multi": 2.9031614e-08, "date": 0.0 }),
        ),
        (
            json!({ "exp": { "p": { "origin": "0,0", "scale": "200km", "offset": "50km", "decay": 0.2 } } }),
            json!({ "a": 1.0, "nil": 1.0, "b": 0.4218701, "multi": 0.00047561043 }),
        ),
        (
            json!({ "linear": { "p": { "origin": [180, 0], "scale": 10000 } } }),
            json!({ "nil": 1.0, "over": 0.7220124, "date": 0.7220119, "a": 0.0 }),
        ),
        (
            json!({ "linear": { "p": { "origin": [0, 9], "scale": "3000km" }, "multi_value_mode": "avg" } }),
            json!({ "nil": 1.0, "b": 0.8505967, "a": 0.83320737, "multi": 0.8023199, "over": 0.0 }),
        ),
        (json!({ "linear": { "p": { "scale": "200km" } } }), json!({ "a": 1.0, "b": 0.606876 })),
    ] {
        let answer = api.ok("POST", "/d/_search", search(&functions)).await;
        let hits = answer["hits"]["hits"].as_array().unwrap();
        for (id, score) in wanted.as_object().unwrap() {
            let hit = hits.iter().find(|hit| hit["_id"] == **id).unwrap();
            let (found, score) = (hit["_score"].as_f64().unwrap(), score.as_f64().unwrap());
            assert!((found - score).abs() <= score * 1e-6, "{functions} {id}: {found}");
        }
    }
    for (about, reason) in [
        (json!({ "origin": [0, 0] }), "[origin] and [scale] must be set for geo fields."),
        (json!({ "origin": "x y", "scale": 1 }), "unsupported symbol [ ] in geohash [x y]"),
        (json!({ "origin": null, "scale": 1 }), "geo_point expected"),
        (json!({ "origin": [0, 0], "scale": 1, "offset": null }), "[offset] is not a length"),
        (json!({ "origin": [0, 0], "scale": "0km" }), "scale must be > 0.0."),
        (json!({ "origin": [0, 0], "scale": "far" }), "For input string"),
        (json!({ "origin": [0, 0], "scale": 1, "offset": "-1km" }), "offset must be > 0.0"),
    ] {
        let body = search(&json!({ "gauss": { "p": about } }));
        let (status, answer) = api.call("POST", "/d/_search", body).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{about}: {answer}");
    }
}

#[tokio::test]
async fn indexes_without_the_field_of_a_decay_fail_alone() {
    let api = Api::new();
    let fields = json!({ "p": { "type": "geo_point" }, "n": { "type": "integer" }, "d": { "type": "date" } });
    api.ok("PUT", "/has", json!({ "mappings": { "properties": fields } })).await;
    api.ok("PUT", "/has/_doc/1?refresh", json!({ "p": [0, 0], "n": 1, "d": "2020-01-01" })).await;
    api.ok("PUT", "/hasnt/_doc/2?refresh", json!({ "k": "x" })).await;
    for (field, origin, scale) in [
        ("p", json!([0, 0]), json!("1km")),
        ("n", json!(1), json!(2)),
        ("d", json!("2020-01-01"), json!("1d")),
    ] {
        let decay = json!({ "gauss": { field: { "origin": origin, "scale": scale } } });
        let body = json!({ "query": { "function_score": decay } });
        let answer = api.ok("POST", "/has,hasnt/_search", body.clone()).await;
        assert_eq!((ids(&answer), &answer["_shards"]["failed"]), (vec!["1"], &json!(1)), "{answer}");
        let reason = &answer["_shards"]["failures"][0]["reason"];
        assert_eq!(
            (&reason["type"], &reason["reason"]),
            (&json!("parsing_exception"), &json!(format!("unknown field [{field}]")))
        );
        let (status, answer) = api.call("POST", "/hasnt/_search", body).await;
        assert_eq!((status, &answer["error"]["type"]), (400, &json!("search_phase_execution_exception")));
    }
}

/// Answers to documents that each have one value for `p`: the points that
/// are indexed, or the reason why it is refused.
async fn read_as(api: &Api, index: &str, value: &Value) -> Result<(Vec<[f64; 2]>, bool), String> {
    let (status, answer) = api.call("PUT", &format!("/{index}/_doc/1?refresh"), json!({ "p": value })).await;
    if status != 200 && status != 201 {
        assert_eq!(status, 400, "{value}: {answer}");
        return Err(answer.to_string());
    }
    let body = json!({ "docvalue_fields": ["p"] });
    let answer = api.ok("POST", &format!("/{index}/_search"), body).await;
    let hit = &answer["hits"]["hits"][0];
    let round = |n: &str| (n.parse::<f64>().unwrap() * 1000.0).round() / 1000.0;
    let points = hit["fields"]["p"].as_array().into_iter().flatten().map(|point| {
        let (lat, lon) = point.as_str().unwrap().split_once(", ").unwrap();
        [round(lon), round(lat)]
    });
    Ok((points.collect(), hit["_ignored"] == json!(["p"])))
}

#[tokio::test]
async fn a_list_is_one_point_or_has_several() {
    let api = Api::new();
    for (index, soft) in [("strict", false), ("soft", true)] {
        let fields = json!({ "p": { "type": "geo_point", "ignore_malformed": soft } });
        api.ok("PUT", &format!("/{index}"), json!({ "mappings": { "properties": fields } })).await;
    }
    for (value, points, reason) in [
        (json!([1, "2"]), json!([[1.0, 2.0]]), None),
        (json!(["1", "2"]), json!([[-180.0, -45.0], [-135.0, -90.0]]), None),
        (json!([[1, 2], [3, 4, 5], null, "6,7"]), json!([[1.0, 2.0], [3.0, 4.0], [7.0, 6.0]]), None),
        (json!([]), json!([]), None),
        (json!([["1", "2"]]), json!([]), Some("numeric value expected")),
        (json!([[1, "2"]]), json!([]), Some("numeric value expected")),
        (json!([[1, 2], ["3", "4"]]), json!([[1.0, 2.0]]), Some("numeric value expected")),
        (json!([[[1, 2], [3, 4]], [5, 6]]), json!([[5.0, 6.0]]), Some("numeric value expected")),
        (json!([[{ "lat": 1, "lon": 2 }]]), json!([]), Some("numeric value expected")),
        (json!([[null]]), json!([]), Some("numeric value expected")),
        (json!([[], [1, 2]]), json!([[1.0, 2.0]]), Some("at least two values")),
        (json!([[1, 2], 3, 4]), json!([[1.0, 2.0]]), Some("geo_point expected")),
    ] {
        let points: Vec<[f64; 2]> = serde_json::from_value(points).unwrap();
        let (mut found, is_ignored) = read_as(&api, "soft", &value).await.unwrap();
        found.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!((found, is_ignored), (points, reason.is_some()), "{value}");
        let strict = read_as(&api, "strict", &value).await;
        match reason {
            None => assert!(strict.is_ok(), "{value}: {strict:?}"),
            Some(reason) => {
                assert!(strict.as_ref().is_err_and(|why| why.contains(reason)), "{value}: {strict:?}")
            }
        }
        // A field that is new has the same rules.
        let rules = json!([{ "p": { "match": "p", "mapping": { "type": "geo_point" } } }]);
        let _ = api.call("DELETE", "/new", Value::Null).await;
        api.ok("PUT", "/new", json!({ "mappings": { "dynamic_templates": rules } })).await;
        let new = read_as(&api, "new", &value).await;
        assert_eq!(new.is_ok(), strict.is_ok(), "{value}: {new:?}");
    }
}

#[tokio::test]
async fn a_position_is_one_point() {
    let api = Api::new();
    let position = json!({ "type": "geo_point", "time_series_metric": "position", "ignore_malformed": true });
    let fields = json!({ "p": position, "o": { "properties": { "p": position } } });
    api.ok("PUT", "/f", json!({ "mappings": { "properties": fields } })).await;
    for document in [
        json!({ "p": [1, 2] }),
        json!({ "p": [[1, 2]] }),
        json!({ "p": [] }),
        json!({ "o": [{ "p": [1, 2] }, { "p": [3, 4] }] }),
    ] {
        api.ok("PUT", "/f/_doc/1", document).await;
    }
    for value in
        [json!([[1, 2], [3, 4]]), json!(["1,2", null]), json!(["1,2", "x y"]), json!([[["x"]], "1,2"])]
    {
        let (status, _, reason) = api.refused("PUT", "/f/_doc/1", json!({ "p": value })).await;
        let expected = "failed to parse: field type for [p] does not accept more than single value";
        assert_eq!((status, reason.as_str()), (400, expected), "{value}");
    }
}

#[tokio::test]
async fn sub_fields_show_what_was_given() {
    let api = Api::new();
    let subs = json!({
        "k": { "type": "keyword" }, "t": { "type": "text" }, "i": { "type": "keyword", "ignore_above": 10 },
    });
    let fields = json!({ "s": { "type": "geo_point", "fields": subs } });
    api.ok("PUT", "/f", json!({ "mappings": { "properties": fields } })).await;
    for (value, shown) in [
        (json!({ "lat": 41.12, "lon": -71.34 }), json!(["{lat=41.12, lon=-71.34}"])),
        (
            json!({ "type": "Point", "coordinates": [-71.34, 41.12] }),
            // Elasticsearch has the names in the order in which they were sent.
            json!(["{coordinates=[-71.34, 41.12], type=Point}"]),
        ),
        (json!("1,2"), json!(["1,2"])),
        (json!([[1, 2], [3, 4]]), json!(["1", "2", "3", "4"])),
    ] {
        api.ok("PUT", "/f/_doc/1?refresh", json!({ "s": value })).await;
        let answer = api.ok("POST", "/f/_search", json!({ "fields": ["s.*"] })).await;
        let hit = &answer["hits"]["hits"][0];
        assert_eq!((&hit["fields"]["s.k"], &hit["fields"]["s.t"]), (&shown, &shown), "{hit}");
        // This one is too long for the field, and is not in the index either.
        let left_out = if value.is_object() { json!({ "s.i": [value] }) } else { Value::Null };
        assert_eq!(hit["ignored_field_values"], left_out, "{hit}");
    }
}

#[tokio::test]
async fn sub_fields_get_what_the_point_was_read_as() {
    let api = Api::new();
    let subs = json!({
        "n": { "type": "geo_point", "null_value": "1,1" }, "m": { "type": "geo_point" },
        "k": { "type": "keyword" },
    });
    let fields = json!({
        "s": { "type": "geo_point", "fields": subs },
        "t": { "type": "geo_point", "fields": subs, "null_value": "2,2" },
    });
    api.ok("PUT", "/f", json!({ "mappings": { "properties": fields } })).await;
    let (point, hash) = ("4.987654164433479, 3.1234565377235413", "s0fhr5frjy4h");
    let (two, two_hash) = ("1.9999998807907104, 1.9999998807907104", "s037ms06g7h0");
    for (document, expected) in [
        (json!({ "s": null }), json!({})),
        (json!({ "s": [null] }), json!({})),
        (
            json!({ "s": [null, [3.123456789, 4.987654321]] }),
            json!({ "s.n": [point], "s.m": [point], "s.k": [hash] }),
        ),
        (json!({ "t": null }), json!({ "t.n": [two], "t.m": [two], "t.k": [two_hash] })),
    ] {
        api.ok("PUT", "/f/_doc/1?refresh", document.clone()).await;
        let names = ["s.n", "s.m", "s.k", "t.n", "t.m", "t.k"];
        let answer = api.ok("POST", "/f/_search", json!({ "docvalue_fields": names })).await;
        let found = answer["hits"]["hits"][0].get("fields").cloned().unwrap_or(json!({}));
        assert_eq!(found, expected, "{document}");
    }
}

#[tokio::test]
async fn documents_score_by_how_near_they_are() {
    let api = Api::new();
    let fields = json!({
        "p": { "type": "geo_point" }, "k": { "type": "keyword" }, "bare": { "type": "geo_point", "doc_values": false },
    });
    api.ok("PUT", "/f", json!({ "mappings": { "properties": fields } })).await;
    let points = [
        json!({ "p": [-71.34, 41.12] }),
        json!({ "p": [-71.30, 41.15] }),
        json!({ "p": [[-80, 41], [-71.34, 41.13]] }),
        json!({ "k": "none" }),
        json!({ "p": [108.65, -41.12] }),
    ];
    for (id, document) in points.into_iter().enumerate() {
        api.ok("PUT", &format!("/f/_doc/{id}?refresh"), document).await;
    }
    let search = async |body: Value| {
        let answer = api.ok("POST", "/f/_search", body).await;
        let hits = answer["hits"]["hits"].as_array().unwrap().clone();
        let score = |hit: &Value| hit["_score"].as_f64().unwrap() as f32;
        hits.iter().map(|hit| (hit["_id"].as_str().unwrap().to_string(), score(hit))).collect::<Vec<_>>()
    };
    let near = |origin: Value, pivot: &str| json!({ "field": "p", "origin": origin, "pivot": pivot });
    let place = json!([-71.35, 41.12]);
    // Scores of Elasticsearch 9.6.
    for (origin, pivot, scores) in [
        (place.clone(), "1km", [0.54416835, 0.41803837, 0.15738851, 4.9959748e-05]),
        (json!("41.12,-71.35"), "2000", [0.7048044, 0.5896009, 0.2719718, 9.9914505e-05]),
        (json!("drm3btev3e86"), "1 km", [1.0, 0.47349408, 0.17459373, 4.9961836e-05]),
        (json!({ "lat": 41.12, "lon": -71.35 }), "20000km", [0.9999581, 0.9999304, 0.9997324, 0.49981114]),
    ] {
        let found = search(json!({ "query": { "distance_feature": near(origin, pivot) } })).await;
        let ids: Vec<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["0", "2", "1", "4"], "{pivot}");
        for ((id, score), expected) in found.iter().zip(scores) {
            assert!((score - expected).abs() <= expected * 1e-6, "{pivot} {id}: {score} {expected}");
        }
    }
    let found = search(
        json!({ "query": { "bool": { "filter": { "distance_feature": near(place.clone(), "1km") } } } }),
    );
    assert_eq!(found.await.iter().map(|(_, score)| *score).collect::<Vec<_>>(), [0.0; 4]);

    let mut boosted = near(place.clone(), "1km");
    boosted["boost"] = 2.into();
    let query = json!({ "query": { "distance_feature": boosted } });
    let told = api.ok("GET", "/f/_explain/0", query.clone()).await;
    assert!((told["explanation"]["value"].as_f64().unwrap() - 1.0883367).abs() < 1e-6, "{told}");
    let told = api.ok("GET", "/f/_validate/query?explain=true", query).await;
    let text =
        "(LatLonPointDistanceFeatureQuery(field=,originLat=41.12,originLon=-71.35,pivotDistance=1000.0))^2.0";
    assert_eq!(told["explanations"][0]["explanation"], text);

    for (field, origin, pivot, reason) in [
        ("p", place.clone(), "0km", "pivotDistance must be > 0, got 0.0"),
        ("p", place.clone(), "-1km", "pivotDistance must be > 0, got -1000.0"),
        ("p", place.clone(), "1xx", "For input string"),
        ("p", place.clone(), "Infinity", "For input string"),
        ("p", json!("x y"), "1km", "unsupported symbol [ ] in geohash [x y]"),
        ("p", json!([[1, 2]]), "1km", "failed to parse field [origin]"),
        ("p", json!(["1", "2"]), "1km", "numeric value expected"),
        ("p", json!([200, 10]), "1km", "invalid longitude 200.0"),
        ("p", json!(5), "1km", "Illegal type"),
        ("bare", place.clone(), "1km", "is not supported yet"),
        ("k", place.clone(), "1km", "Illegal data type of [keyword]"),
    ] {
        let clause = json!({ "field": field, "origin": origin, "pivot": pivot });
        let body = json!({ "query": { "distance_feature": clause } });
        let (status, answer) = api.call("POST", "/f/_search", body).await;
        assert!(status == 400 && answer.to_string().contains(reason), "{clause}: {answer}");
    }
}

#[tokio::test]
async fn the_nearest_are_the_same_whether_all_are_scored_or_not() {
    let api = Api::new();
    for (index, several) in [("one", false), ("many", true)] {
        api.ok(
            "PUT",
            &format!("/{index}"),
            json!({ "mappings": { "properties": { "p": { "type": "geo_point" } } } }),
        )
        .await;
        let mut state = 7u64;
        let mut number = |most: f64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 40) as f64 / (1u64 << 24) as f64 * 2.0 * most - most
        };
        let mut lines = String::new();
        for id in 0..4000 {
            // Half of them close to each other, and some without a point.
            let mut point = |near: bool| match near {
                true => json!([10.0 + number(0.5), 50.0 + number(0.5)]),
                false => json!([number(180.0), number(90.0)]),
            };
            let document = match id % 40 {
                39 => json!({}),
                _ if several => json!({ "p": [point(id % 2 == 0), point(false)] }),
                _ => json!({ "p": point(id % 2 == 0) }),
            };
            lines += &format!("{}\n{document}\n", json!({ "index": { "_id": id.to_string() } }));
        }
        let (status, answer) = api.text("POST", &format!("/{index}/_bulk?refresh"), lines).await;
        assert!(status == 200 && answer.contains(r#""errors":false"#), "{index}: {status}");
        for (origin, pivot) in [
            (json!([10, 50]), "1km"),
            (json!([10, 50]), "5000km"),
            (json!([10.4, 49.6]), "1m"),
            (json!([180, 0]), "100km"),
            (json!([0, 90]), "20000km"),
        ] {
            let query =
                json!({ "distance_feature": { "field": "p", "origin": origin, "pivot": pivot, "boost": 3 } });
            let search = async |more: Value| {
                let mut body = json!({ "query": query, "size": 25, "_source": false });
                body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
                api.ok("POST", &format!("/{index}/_search"), body).await["hits"]["hits"].clone()
            };
            let best = search(json!({ "track_total_hits": false })).await;
            assert_eq!(best.as_array().unwrap().len(), 25);
            assert_eq!(best, search(json!({ "track_total_hits": true })).await, "{index} {origin} {pivot}");
            // Aggregations need every document.
            let all = json!({ "aggs": { "n": { "value_count": { "field": "p" } } } });
            assert_eq!(best, search(all).await, "{index} {origin} {pivot}");
        }
    }
}

#[tokio::test]
async fn values_that_are_made_have_distances_as_well() {
    let api = Api::new();
    let script = |emits: &str| json!({ "source": emits });
    let mapping = json!({
        "runtime": {
            "points": { "type": "geo_point", "script": script("for (def x : params._source.at) emit(x[1], x[0])") },
            "days": { "type": "date", "script": script("emit(doc['day'].value.millis)") },
        },
        "properties": { "at": { "type": "geo_point" }, "day": { "type": "date" } },
    });
    api.ok("PUT", "/f", json!({ "mappings": mapping })).await;
    for (id, at, day) in [
        (0, json!([[-71.34, 41.12]]), "2020-01-01"),
        (1, json!([[-80, 41], [-71.34, 41.13]]), "2020-01-05"),
        (2, json!([[108.65, -41.12]]), "2020-03-01"),
    ] {
        api.ok("PUT", &format!("/f/_doc/{id}?refresh"), json!({ "at": at, "day": day })).await;
    }
    for (column, made, origin, pivot) in
        [("at", "points", json!([-71.35, 41.12]), "1km"), ("day", "days", json!("2020-01-04"), "2d")]
    {
        let scores = async |field: &str| {
            let clause = json!({ "field": field, "origin": origin, "pivot": pivot });
            let body = json!({ "_source": false, "query": { "distance_feature": clause } });
            api.ok("POST", "/f/_search", body).await["hits"].clone()
        };
        let expected = scores(column).await;
        assert_eq!(expected["total"]["value"], 3, "{column}");
        assert_eq!(scores(made).await, expected, "{made}");
    }
}
