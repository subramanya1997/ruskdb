//! What the mapping alone knows of fields: names with dots, other names for a
//! field, and values that all documents have. The answers are those of
//! Elasticsearch 9.6.

mod common;

use common::Api;
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread")]
async fn fields_can_have_dots_in_their_names() {
    let api = Api::new();
    let long = json!({ "type": "long" });
    let templates = json!([
        { "m": { "match": "m", "match_mapping_type": "object", "mapping": { "type": "object", "subobjects": false } } },
        { "f": { "match": "*.flat", "match_mapping_type": "object", "mapping": { "type": "flattened" } } },
    ]);
    let body = json!({ "subobjects": false, "dynamic_templates": templates, "properties": { "o": { "properties": { "x": long } } } });
    api.ok("PUT", "/d", json!({ "mappings": body })).await;
    for (id, document) in [
        json!({ "time": 10, "time.max": 100, "o": { "x": 1, "y": { "z": [2, 3] } } }),
        json!({ "time": { "max": 7, "min": 1 }, "o.x": 5, "l": [{ "k": 1 }, { "k": [2] }], "a.flat": { "b": { "c": "v" } } }),
        json!({ "o": 6, "none": {}, "text": "one two", "text.more": true }),
    ]
    .into_iter()
    .enumerate()
    {
        api.ok("PUT", &format!("/d/_doc/{}?refresh", id + 1), document).await;
    }
    let mapping = api.get("/d/_mapping").await["d"]["mappings"].clone();
    let types: Vec<_> = mapping["properties"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, field)| format!("{name}:{}", field["type"].as_str().unwrap()))
        .collect();
    let expected = [
        "a.flat:flattened",
        "l.k:long",
        "o:long",
        "o.x:long",
        "o.y.z:long",
        "text:text",
        "text.more:boolean",
        "time:long",
        "time.max:long",
        "time.min:long",
    ];
    assert_eq!(types, expected);
    for (query, ids) in [
        (json!({ "term": { "time": 10 } }), &["1"][..]),
        (json!({ "range": { "time.max": { "gte": 7 } } }), &["1", "2"]),
        (json!({ "terms": { "l.k": [2] } }), &["2"]),
        (json!({ "term": { "a.flat.b.c": "v" } }), &["2"]),
        (json!({ "exists": { "field": "o.y" } }), &["1"]),
        (json!({ "exists": { "field": "o" } }), &["3"]),
        (json!({ "match": { "text": "two" } }), &["3"]),
    ] {
        let body = json!({ "query": query, "sort": ["_doc"] });
        let answer = api.ok("POST", "/d/_search", body.clone()).await;
        let hits = answer["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits.iter().map(|hit| &hit["_id"]).collect::<Vec<_>>(), ids, "{body}");
    }
    let body = json!({ "fields": ["time*", "o.*", "l.k"], "docvalue_fields": ["o.x"], "sort": ["_doc"], "_source": false });
    let answer = api.ok("POST", "/d/_search", body).await;
    let shown: Vec<_> =
        answer["hits"]["hits"].as_array().unwrap().iter().map(|hit| hit["fields"].clone()).collect();
    assert_eq!(shown[0], json!({ "time": [10], "time.max": [100], "o.x": [1], "o.y.z": [2, 3] }));
    assert_eq!(shown[1], json!({ "time.max": [7], "time.min": [1], "o.x": [5], "l.k": [1, 2] }));
    assert!(answer["hits"]["hits"][1].get("ignored_field_values").is_none(), "{answer}");
    let caps = &api.get("/d/_field_caps?fields=time*,o*").await["fields"];
    assert!(caps["time"]["long"].is_object() && caps["time.max"]["long"].is_object(), "{caps}");
    assert!(caps["o"]["long"].is_object() && caps["o.y"]["object"].is_object(), "{caps}");

    // Objects of a mapping are only another way to write these names.
    let new = json!({ "properties": { "o": { "properties": { "w": { "type": "ip" } } } } });
    api.ok("PUT", "/d/_mapping", new).await;
    let field = &api.get("/d/_mapping/field/o.w").await["d"]["mappings"]["o.w"];
    assert_eq!(*field, json!({ "full_name": "o.w", "mapping": { "o.w": { "type": "ip" } } }));
    for (method, path, body, expected) in [
        (
            "PUT",
            "/d/_mapping",
            json!({ "properties": { "o.w": long } }),
            "mapper [o.w] cannot be changed from type",
        ),
        ("PUT", "/d/_mapping", json!({ "subobjects": true }), "the [subobjects] parameter can't be updated"),
        (
            "PUT",
            "/d/_doc/4",
            json!({ "s": "x", "s.keyword": "y" }),
            "Field [s.keyword] is defined more than once",
        ),
        ("PUT", "/d/_doc/4", json!({ "l": [{ "k": "x" }] }), "failed to parse field [l.k] of type [long]"),
    ] {
        let (status, answer) = api.call(method, path, body).await;
        assert!(status == 400 && answer.to_string().contains(expected), "{answer}");
    }

    // An object of such fields among others, as a template makes it.
    api.ok("PUT", "/e", json!({ "mappings": { "dynamic_templates": templates } })).await;
    api.ok(
        "PUT",
        "/e/_doc/1?refresh",
        json!({ "m": { "a": 1, "a.b": 2 }, "o": { "m": { "x": { "y": 1 } } } }),
    )
    .await;
    api.ok("PUT", "/e/_doc/2?refresh", json!({ "m.e.f": 1, "m": { "e": 3 }, "p.q": 1 })).await;
    let inner = |fields: Value| json!({ "subobjects": false, "properties": fields });
    let expected = json!({
        "m": inner(json!({ "a": long, "a.b": long, "e": long, "e.f": long })),
        "o": { "properties": { "m": inner(json!({ "x.y": long })) } }, "p": { "properties": { "q": long } },
    });
    assert_eq!(api.get("/e/_mapping").await["e"]["mappings"]["properties"], expected);
    let strict = json!({ "properties": { "m": { "dynamic": "strict", "type": "object" } } });
    api.ok("PUT", "/e/_mapping", strict).await;
    for (document, name) in [
        (json!({ "m": { "a": { "c": 1 } } }), "[a.c] within [m]"),
        (json!({ "m.a.c": 1 }), "[a.c] within [m]"),
        (json!({ "m": { "z": { "y": 1 } } }), "[z] within [m]"),
    ] {
        let (status, answer) = api.call("PUT", "/e/_doc/3", document).await;
        assert!(status == 400 && answer.to_string().contains(name), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_field_has_a_blank_name() {
    let api = Api::new();
    let known = json!({ "a": { "type": "long" }, "o": { "properties": { "b": { "type": "long" } } } });
    for dynamic in [json!(true), json!(false), json!("runtime")] {
        let index = format!("/{}", dynamic.as_str().unwrap_or(if dynamic == true { "on" } else { "off" }));
        api.ok("PUT", &index, json!({ "mappings": { "dynamic": dynamic, "properties": known } })).await;
        let (empty, blank) =
            ("field name cannot be an empty string", "Field name cannot contain only whitespace");
        let (part, around) =
            ("field name cannot contain only whitespace: ['", "makes object resolution ambiguous");
        for (document, why) in [
            (json!({ "": 1 }), empty),
            (json!({ " ": 1, "a": 2 }), blank),
            (json!({ "..": 1 }), "field name cannot contain only dots"),
            (json!({ ".a": 1 }), part),
            (json!({ "o": { "\u{1c}\u{2003}": 1 } }), blank),
            (json!({ "o": { "b": 1, "": { "c": 1 } } }), empty),
            (json!({ "o. .b": 1 }), around),
            (json!({ "new": [{ "x": { " ": null } }] }), blank),
            (json!({ "new": { "x..y": 1 } }), part),
            (json!({ "a": 1, "new": { "\t": 1 } }), blank),
        ] {
            // Where nothing is added to the mapping, new objects are not looked into.
            if document.get("new").is_some() && dynamic == false {
                continue;
            }
            let (status, _, reason) = api.refused("PUT", &format!("{index}/_doc/1"), document.clone()).await;
            assert!(status == 400 && reason.contains(why), "{document}: {reason}");
        }
        // None of them has left anything behind.
        assert_eq!(api.get(&format!("{index}/_mapping")).await[&index[1..]]["mappings"]["properties"], known);
        // Dots at the end mean nothing, and not all that is blank is a space.
        let document = json!({ "a..": 1, "o.b.": 2, "o": { " x": 3 }, "new.x.": 4, "new": { "\u{a0}": 5 } });
        api.ok("PUT", &format!("{index}/_doc/1?refresh"), document.clone()).await;
        let query =
            json!({ "query": { "bool": { "filter": [{ "term": { "a": 1 } }, { "term": { "o.b": 2 } }] } } });
        let found = api.ok("POST", &format!("{index}/_search"), query).await;
        assert_eq!(found["hits"]["hits"][0]["_source"], document);
        let long = json!({ "type": "long" });
        let mapping = api.get(&format!("{index}/_mapping")).await[&index[1..]]["mappings"].clone();
        let mut expected = known.clone();
        if dynamic == true {
            expected["o"]["properties"][" x"] = long.clone();
            expected["new"] = json!({ "properties": { "x": long, "\u{a0}": long } });
        }
        assert_eq!(mapping["properties"], expected);
        if dynamic == "runtime" {
            assert_eq!(mapping["runtime"], json!({ "o. x": long, "new.x": long, "new.\u{a0}": long }));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_objects_any_name_will_do() {
    let api = Api::new();
    let long = json!({ "type": "long" });
    api.ok(
        "PUT",
        "/n",
        json!({ "mappings": { "subobjects": false, "properties": { "a": long, "a.": long } } }),
    )
    .await;
    let document = json!({
        "a": 1, "a.": 2, "a..b": 3, ".a": 4, ".": 5, "a. .b": 6, "o": { "": 7, " ": { ".x": 8 } }, "_id.": 9,
    });
    api.ok("PUT", "/n/_doc/1?refresh", document).await;
    let names = ["a", "a.", "a..b", ".a", ".", "a. .b", "o.", "o. ..x", "_id."];
    let mapping = api.get("/n/_mapping").await["n"]["mappings"]["properties"].clone();
    assert_eq!(
        mapping,
        Value::Object(names.map(|name| (name.to_string(), long.clone())).into_iter().collect())
    );
    for (name, value) in names.iter().zip(1..) {
        let body = json!({ "query": { "term": { *name: value } }, "fields": [name], "sort": [name] });
        let hits = api.ok("POST", "/n/_search", body).await["hits"]["hits"].clone();
        assert_eq!(
            (&hits[0]["fields"][*name], &hits[0]["sort"]),
            (&json!([value]), &json!([value])),
            "{name}"
        );
    }
    for name in ["", " ", "\t "] {
        for document in [json!({ name: 1 }), json!({ name: { "x": 1 } })] {
            assert_eq!(api.refused("PUT", "/n/_doc/2", document).await.0, 400);
        }
    }
    // But the way to such an object has to be one.
    let inner = json!({ "properties": { "m": { "type": "object", "subobjects": false } } });
    api.ok("PUT", "/i", json!({ "mappings": inner })).await;
    api.ok("PUT", "/i/_doc/1", json!({ "m": { "a..b": 1, "c.": 2 }, "m.d.": 3 })).await;
    let mapping = api.get("/i/_mapping").await["i"]["mappings"]["properties"]["m"]["properties"].clone();
    assert_eq!(mapping, json!({ "a..b": long, "c.": long, "d": long }));
    assert_eq!(api.refused("PUT", "/i/_doc/2", json!({ "m.a..b": 1 })).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_fields_are_not_objects() {
    let api = Api::new();
    let long = json!({ "type": "long" });
    for name in ["_id.x", "_id.", "_doc_count.x", "_source"] {
        let mapping = json!({ "mappings": { "properties": { name: long } } });
        assert_eq!(api.refused("PUT", "/m", mapping).await.0, 400, "{name}");
        assert_eq!(api.refused("PUT", "/n/_doc/1", json!({ name: 1 })).await.0, 400, "{name}");
    }
    // How many documents it stands for, wherever names have dots.
    for (index, subobjects) in [("/o", true), ("/d", false)] {
        api.ok("PUT", index, json!({ "mappings": { "subobjects": subobjects, "dynamic": "strict" } })).await;
        api.ok("PUT", &format!("{index}/_doc/1?refresh"), json!({ "_doc_count": 5 })).await;
        let body = json!({ "aggs": { "a": { "filters": { "filters": [{ "match_all": {} }] } } } });
        let answer = api.ok("POST", &format!("{index}/_search"), body).await;
        assert_eq!(answer["aggregations"]["a"]["buckets"][0]["doc_count"], 5, "{index}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_field_takes_a_column_of_another() {
    let api = Api::new();
    let range = json!({ "type": "long_range" });
    let index = json!({ "mappings": { "subobjects": false, "properties": { "x": range } } });
    api.ok("PUT", "/c", index).await;
    let more = json!({ "properties": { "x..to": { "type": "long" } } });
    let (status, _, reason) = api.refused("PUT", "/c/_mapping", more).await;
    assert!(status == 400 && reason.contains("beside a field [x..to]"), "{reason}");
    let (status, _, reason) = api.refused("PUT", "/c/_doc/1", json!({ "x..to": 1 })).await;
    assert!(status == 400 && reason.contains("beside a field [x..to]"), "{reason}");
    assert_eq!(api.get("/c/_mapping").await["c"]["mappings"]["properties"], json!({ "x": range }));
    api.ok("PUT", "/c/_doc/1", json!({ "x": { "gte": 1 }, "x..too": 1 })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_go_by_other_names() {
    let api = Api::new();
    let alias = |path: &str| json!({ "type": "alias", "path": path });
    let properties = json!({
        "k": { "type": "keyword", "store": true }, "t": { "type": "text", "fields": { "raw": { "type": "keyword" } } },
        "d": { "type": "date", "format": "yyyy" }, "f": { "type": "flattened" }, "r": { "type": "integer_range" },
        "n": { "type": "long", "index": false }, "c": { "type": "keyword", "index": false },
        "kk": alias("k"), "o.tt": alias("t"), "raw": alias("t.raw"), "dd": alias("d"), "ff": alias("f"),
        "rr": alias("r"), "nn": alias("n"), "cc": alias("c"),
    });
    api.ok("PUT", "/a", json!({ "mappings": { "properties": properties } })).await;
    for (id, n) in [(1, 3), (2, 7)] {
        let document = json!({
            "k": format!("v{id}"), "t": "some words", "d": format!("202{id}"), "f": { "x": { "y": format!("w{id}") } },
            "r": { "gte": n, "lt": n + 2 }, "n": n, "c": format!("c{id}"),
        });
        api.ok("PUT", &format!("/a/_doc/{id}?refresh"), document).await;
    }
    for (query, ids) in [
        (json!({ "term": { "kk": "v1" } }), &["1"][..]),
        (json!({ "prefix": { "kk": "v" } }), &["1", "2"]),
        (json!({ "match_phrase": { "o.tt": "some words" } }), &["1", "2"]),
        (json!({ "multi_match": { "query": "words", "fields": ["o.*"] } }), &["1", "2"]),
        (json!({ "query_string": { "query": "o.tt:words AND kk:v2 AND _exists_:raw" } }), &["2"]),
        (json!({ "range": { "dd": { "gte": "2022" } } }), &["2"]),
        (json!({ "range": { "rr": { "gte": 8 } } }), &["2"]),
        (json!({ "range": { "nn": { "lt": 7 } } }), &["1"]),
        (json!({ "wildcard": { "cc": "*2" } }), &["2"]),
        (json!({ "term": { "ff.x.y": "w2" } }), &["2"]),
        (json!({ "exists": { "field": "o" } }), &["1", "2"]),
        (json!({ "exists": { "field": "ff.x" } }), &[]),
        (json!({ "exists": { "field": "ff.x.y" } }), &["1", "2"]),
    ] {
        let body = json!({ "query": query, "sort": ["nn"] });
        let answer = api.ok("POST", "/a/_search", body.clone()).await;
        let hits = answer["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits.iter().map(|hit| &hit["_id"]).collect::<Vec<_>>(), ids, "{body}");
    }
    let body = json!({
        "query": { "match": { "t": "words" } }, "highlight": { "fields": { "o.tt": {} } }, "size": 1, "_source": false,
        "sort": [{ "ff.x.y": "desc" }, { "kk": "desc" }, "dd"], "collapse": { "field": "kk", "inner_hits": { "name": "same" } },
        "fields": ["kk", "o.*", "raw", "dd", "ff", "ff.x.y", "rr"], "docvalue_fields": ["nn", "cc"],
        "aggs": {
            "words": { "terms": { "field": "kk" } }, "keys": { "terms": { "field": "ff.x.y" } },
            "sum": { "sum": { "field": "nn" } },
            "years": { "date_histogram": { "field": "dd", "calendar_interval": "year" } },
            "spans": { "histogram": { "field": "rr", "interval": 10 } },
        },
    });
    let answer = api.ok("POST", "/a/_search", body).await;
    let hit = &answer["hits"]["hits"][0];
    assert_eq!(hit["sort"], json!(["w2", "v2", 1640995200000_i64]));
    assert_eq!(hit["highlight"], json!({ "o.tt": ["some <em>words</em>"] }));
    assert_eq!(hit["inner_hits"]["same"]["hits"]["total"]["value"], 1);
    let shown = json!({
        "kk": ["v2"], "o.tt": ["some words"], "raw": ["some words"], "dd": ["2022"], "ff": [{ "x": { "y": "w2" } }],
        "ff.x.y": ["w2"], "rr": [{ "gte": 7, "lt": 9 }], "nn": [7], "cc": ["c2"],
    });
    assert_eq!(hit["fields"], shown);
    let keys = |name: &str, key: &str| {
        let buckets = answer["aggregations"][name]["buckets"].as_array().unwrap();
        buckets.iter().map(|bucket| bucket[key].clone()).collect::<Vec<_>>()
    };
    assert_eq!(
        (keys("words", "key"), keys("keys", "key")),
        (vec![json!("v1"), json!("v2")], vec![json!("w1"), json!("w2")])
    );
    assert_eq!(
        (keys("years", "key_as_string"), keys("spans", "doc_count")),
        (vec![json!("2021"), json!("2022")], vec![json!(2)])
    );
    assert_eq!(answer["aggregations"]["sum"]["value"], 10.0);
    let stored = api.ok("POST", "/a/_search", json!({ "stored_fields": ["k*"], "size": 1 })).await;
    assert_eq!(stored["hits"]["hits"][0]["fields"], json!({ "k": ["v1"], "kk": ["v1"] }));
    let caps = &api.get("/a/_field_caps?fields=kk,o.tt,ff,nn&include_empty_fields=false").await["fields"];
    let types = ["kk", "o.tt", "ff", "nn"]
        .map(|name| caps[name].as_object().unwrap().keys().next().unwrap().as_str());
    assert_eq!(types, ["keyword", "text", "flattened", "long"]);
    assert!(caps["ff"]["flattened"].get("passthrough").is_none(), "{caps}");
    let field = &api.get("/a/_mapping/field/o.tt").await["a"]["mappings"]["o.tt"];
    assert_eq!(*field, json!({ "full_name": "o.tt", "mapping": { "tt": alias("t") } }));

    for (method, path, body, expected) in [
        ("PUT", "/a/_doc/3", json!({ "kk": "v" }), "Cannot write to a field alias [kk]."),
        (
            "PUT",
            "/a/_doc/3",
            json!({ "o": { "tt": { "x": null } } }),
            "Cannot write to a field alias [o.tt].",
        ),
        (
            "PUT",
            "/a/_mapping",
            json!({ "properties": { "z": alias("nope") } }),
            "must refer to an existing field",
        ),
        (
            "PUT",
            "/a/_mapping",
            json!({ "properties": { "kk": alias("raw") } }),
            "cannot refer to another alias",
        ),
        (
            "PUT",
            "/a/_mapping",
            json!({ "properties": { "kk": { "type": "keyword" } } }),
            "Cannot merge a field alias mapping [kk]",
        ),
        (
            "PUT",
            "/b",
            json!({ "mappings": { "properties": { "x": alias("x") } } }),
            "an alias cannot refer to itself.",
        ),
    ] {
        let (status, answer) = api.call(method, path, body).await;
        assert!(status == 400 && answer.to_string().contains(expected), "{answer}");
    }
    api.ok(
        "PUT",
        "/a/_mapping",
        json!({ "properties": { "kk": alias("c"), "i": { "type": "long", "copy_to": "nn" } } }),
    )
    .await;
    let moved = api.ok("POST", "/a/_search", json!({ "query": { "term": { "kk": "c1" } } })).await;
    assert_eq!(moved["hits"]["total"]["value"], 1);
    let (status, answer) = api.call("PUT", "/a/_doc/3", json!({ "i": 1 })).await;
    assert!(status == 400 && answer.to_string().contains("Cannot copy to a field alias [nn]."), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_answer_depends_on_the_name_a_field_goes_by() {
    let api = Api::new();
    let vector = json!({ "type": "dense_vector", "dims": 2, "similarity": "l2_norm" });
    let fields = json!({
        "k": { "type": "keyword" }, "b": { "type": "boolean", "index": false }, "v": vector,
        "rf": { "type": "rank_feature" }, "rs": { "type": "rank_features" }, "sv": { "type": "sparse_vector" },
    });
    let mut all = fields.clone();
    for name in fields.as_object().unwrap().keys() {
        all[format!("a_{name}")] = json!({ "type": "alias", "path": name });
    }
    all["p"] = json!({ "type": "passthrough", "priority": 1, "properties": { "s": { "type": "keyword" } } });
    let documents = [
        json!({ "k": ["a", "b"], "p.s": ["a", "b"], "b": true, "v": [0, 1], "rf": 3, "rs": { "x": 2 }, "sv": { "y": 1 } }),
        json!({ "k": "a", "p.s": "a", "b": false, "v": [1, 1] }),
        json!({ "k": "z", "p.s": "z", "b": [true, true], "v": [2, 1] }),
    ];
    api.ok("PUT", "/n", json!({ "mappings": { "properties": all } })).await;
    for (id, document) in documents.iter().enumerate() {
        api.ok("PUT", &format!("/n/_doc/{id}?refresh"), document.clone()).await;
    }

    let near = json!({ "source": "1 / (1 + l2norm(params.q, params.name))", "params": { "q": [2, 1] } });
    for (own, others) in
        [("k", ["a_k", "k"]), ("p.s", ["s", "p.s"]), ("b", ["a_b", "b"]), ("v", ["a_v", "v"])]
    {
        for name in others {
            let mut near = near.clone();
            near["source"] =
                near["source"].as_str().unwrap().replace("params.name", &format!("'{name}'")).into();
            let (query, count) = match own {
                "b" => (json!({ "term": { name: true } }), 2),
                "v" => (json!({ "script_score": { "query": { "match_all": {} }, "script": near } }), 3),
                _ => (json!({ "terms": { name: ["a", "b"] } }), 2),
            };
            let counted = api.ok("POST", "/n/_count", json!({ "query": query })).await;
            assert_eq!(counted["count"], count, "{query}");
            for size in [0, 1] {
                let body = json!({ "query": query, "size": size });
                let found = api.ok("POST", "/n/_search", body).await["hits"].clone();
                assert_eq!(found["total"]["value"], count, "{query}");
                if own == "v" && size > 0 {
                    assert_eq!((&found["hits"][0]["_id"], &found["max_score"]), (&json!("2"), &json!(1.0)));
                }
            }
        }
    }
    let shown = async |body: Value| {
        let answer = api.ok("POST", "/n/_search", body).await;
        answer["hits"]["hits"][0]["fields"].clone()
    };
    let columns = json!({ "docvalue_fields": ["a_v", "a_k"], "sort": ["_doc"] });
    assert_eq!(shown(columns).await, json!({ "a_v": [[0.0, 1.0]], "a_k": ["a", "b"] }));
    let values = json!({
        "a_v": [0.0, 1.0], "a_rf": [3.0], "a_rs": [{ "x": 2 }], "a_sv": [{ "y": 1.0 }], "a_k": ["a", "b"],
        "a_b": [true],
    });
    assert_eq!(shown(json!({ "fields": ["a_*"], "sort": ["_doc"] })).await, values);
    assert_eq!(
        shown(json!({ "fields": ["*rf"], "sort": ["_doc"] })).await,
        json!({ "rf": [3.0], "a_rf": [3.0] })
    );
    let refused = api.refused("POST", "/n/_search", json!({ "docvalue_fields": ["a_rf"] })).await;
    assert_eq!(refused.0, 400);
    let lookup = json!({ "lookup": { "index": "n", "id": "2", "path": "a_v" } });
    let knn = json!({ "field": "a_v", "k": 1, "num_candidates": 5, "query_vector_builder": lookup });
    let nearest = api.ok("POST", "/n/_search", json!({ "knn": knn })).await;
    assert_eq!(nearest["hits"]["hits"][0]["_id"], "2");

    // What goes through all that is found compares it with what was counted.
    let query = json!({ "terms": { "s": ["a", "b"] } });
    let from = json!({ "index": "n", "query": query });
    let done = api.ok("POST", "/_reindex", json!({ "source": from, "dest": { "index": "m" } })).await;
    assert_eq!((&done["total"], &done["created"]), (&json!(2), &json!(2)));
    let done = api.ok("POST", "/n/_update_by_query?refresh", json!({ "query": query })).await;
    assert_eq!((&done["total"], &done["updated"]), (&json!(2), &json!(2)));
    let done = api.ok("POST", "/n/_delete_by_query?refresh", json!({ "query": query })).await;
    assert_eq!((&done["total"], &done["deleted"]), (&json!(2), &json!(2)));
}

#[tokio::test(flavor = "multi_thread")]
async fn mappings_are_read_for_what_they_are_added_to() {
    let api = Api::new();
    let long = json!({ "type": "long" });
    let both = json!({ "t": long, "t.max": long });
    let (dots, fields) = (json!({ "subobjects": false }), json!({ "properties": both }));
    let of = async |index: &str| api.get(&format!("/{index}/_mapping")).await[index]["mappings"].clone();
    let whole = json!({ "subobjects": false, "properties": both });

    api.ok("PUT", "/a", json!({ "mappings": dots })).await;
    api.ok("PUT", "/a/_mapping", fields.clone()).await;
    assert_eq!(of("a").await, whole);
    let object = json!({ "type": "object", "subobjects": false });
    let inner = json!({ "properties": { "m": object, "n": { "type": "object" } } });
    api.ok("PUT", "/b", json!({ "mappings": inner })).await;
    api.ok("PUT", "/b/_mapping", json!({ "properties": { "m": fields } })).await;
    assert_eq!(of("b").await["properties"]["m"]["properties"], both);
    let open = json!({ "type": "passthrough", "priority": 1, "properties": both });
    api.ok("PUT", "/b/_mapping", json!({ "properties": { "q": open } })).await;
    let more = json!({ "properties": { "q": { "properties": { "u": long, "u.max": long } } } });
    api.ok("PUT", "/b/_mapping", more).await;
    let added = &of("b").await["properties"]["q"]["properties"];
    assert_eq!(*added, json!({ "t": long, "t.max": long, "u": long, "u.max": long }));
    // The same request can be right for one index and wrong for another.
    let refused = "can't merge a non object mapping";
    for (path, body) in [
        ("/b/_mapping", fields.clone()),
        ("/a,b/_mapping", fields.clone()),
        ("/b/_mapping", json!({ "properties": { "n": fields } })),
        ("/c", json!({ "mappings": fields })),
        ("/_component_template/two", json!({ "template": { "mappings": fields } })),
        ("/_template/two", json!({ "index_patterns": ["two*"], "mappings": fields })),
        ("/_index_template/two", json!({ "index_patterns": ["two*"], "template": { "mappings": fields } })),
    ] {
        let (status, answer) = api.call("PUT", path, body).await;
        assert!(status == 400 && answer.to_string().contains(refused), "{path}: {answer}");
    }

    api.ok("PUT", "/_component_template/dots", json!({ "template": { "mappings": dots } })).await;
    let template =
        json!({ "index_patterns": ["i*"], "composed_of": ["dots"], "template": { "mappings": fields } });
    api.ok("PUT", "/_index_template/i", template).await;
    let old = json!({ "index_patterns": ["old*"], "mappings": dots });
    api.ok("PUT", "/_template/old", old).await;
    for (index, asked) in [("i1", json!({})), ("i2", fields.clone()), ("old", fields.clone())] {
        api.ok("PUT", &format!("/{index}"), json!({ "mappings": asked })).await;
        assert_eq!(of(index).await, whole);
    }

    // A key with a type of its own has the name of a field beside it.
    let keys = json!({ "l": { "type": "flattened", "properties": { "e": { "type": "keyword" } } } });
    let twice = json!({ "template": { "mappings": { "properties": keys } }, "index_patterns": ["i*"], "composed_of": ["dots"] });
    api.ok("PUT", "/_index_template/i", twice).await;
    let beside = json!({ "mappings": { "properties": { "l.e": { "type": "keyword" } } } });
    let (_, _, reason) = api.refused("PUT", "/i3", beside).await;
    assert_eq!(reason, "Failed to parse mapping: Field [l.e] is defined more than once");
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_whose_names_begin_alike_are_not_each_other() {
    let api = Api::new();
    let word = json!({ "type": "keyword" });
    let fields = |around: &str| {
        json!({
            "host": { "type": "alias", "path": format!("{around}host.name") }, "host.name": word,
            "l": { "type": "flattened" }, "l.env": word, "c": { "type": "constant_keyword" }, "c.a": word,
        })
    };
    api.ok("PUT", "/r", json!({ "mappings": { "subobjects": false, "properties": fields("") } })).await;
    let inner = json!({ "o": { "type": "object", "subobjects": false, "properties": fields("o.") } });
    api.ok("PUT", "/o", json!({ "mappings": { "properties": inner } })).await;
    let documents = [
        json!({ "host.name": "x", "host.other": 1, "c.a": "x" }),
        json!({ "l": { "env": "in", "team": "in" } }),
        json!({ "l.env": "on" }),
        json!({ "l": [{ "env": ["in"] }], "host": [] }),
        json!({ "l.team": "on" }),
    ];
    for (index, around) in [("r", ""), ("o", "o.")] {
        for (id, document) in documents.iter().enumerate() {
            let document = if index == "o" { json!({ "o": document }) } else { document.clone() };
            api.ok("PUT", &format!("/{index}/_doc/{id}?refresh"), document).await;
        }
        for (query, ids) in [
            (json!({ "term": { format!("{around}host"): "x" } }), "0"),
            (json!({ "exists": { "field": format!("{around}host.other") } }), "0"),
            (json!({ "exists": { "field": format!("{around}c") } }), ""),
            (json!({ "exists": { "field": format!("{around}c.a") } }), "0"),
            (json!({ "exists": { "field": format!("{around}l.env") } }), "2"),
            (json!({ "term": { format!("{around}l"): "in" } }), "1 3"),
            (json!({ "exists": { "field": format!("{around}l") } }), "1 3 4"),
            (json!({ "term": { format!("{around}l.team"): "on" } }), "4"),
        ] {
            let body = json!({ "query": query, "sort": ["_doc"] });
            let answer = api.ok("POST", &format!("/{index}/_search"), body).await;
            let hits = answer["hits"]["hits"].as_array().unwrap();
            let found: Vec<&str> = hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect();
            assert_eq!(found.join(" "), ids, "{index} {query}");
        }
        for value in [json!("x"), json!({ "name": "x" }), json!(null)] {
            let document = json!({ format!("{around}host"): value });
            let (_, _, reason) = api.refused("PUT", &format!("/{index}/_doc/9"), document).await;
            assert!(reason.ends_with(&format!("Cannot write to a field alias [{around}host].")), "{reason}");
        }
    }
    let nested = json!({ "properties": { "host": { "type": "alias", "path": "k" }, "k": word } });
    api.ok("PUT", "/n", json!({ "mappings": nested })).await;
    assert_eq!(api.refused("PUT", "/n/_doc/1", json!({ "host.name": "x" })).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_can_be_left_out_of_names() {
    let api = Api::new();
    let (long, keyword) = (json!({ "type": "long" }), json!({ "type": "keyword" }));
    let open = |priority: u64, fields: Value| json!({ "type": "passthrough", "priority": priority, "properties": fields });
    let properties = json!({
        "own": keyword, "low": open(1, json!({ "a": keyword, "b.c": long, "own": long })),
        "o": { "properties": { "high": open(2, json!({ "a": long })) } },
        "l": { "type": "flattened", "passthrough": { "priority": 0 }, "properties": { "status": keyword } },
    });
    api.ok("PUT", "/p", json!({ "mappings": { "properties": properties } })).await;
    let document = json!({
        "own": "x", "low": { "a": "low", "b": { "c": 3 }, "own": 4, "new": 1 }, "o.high.a": 5,
        "l": { "status": "active", "other": "z" },
    });
    api.ok("PUT", "/p/_doc/1?refresh", document).await;
    // Values for such a name are passed over, as the field lies elsewhere.
    api.ok("PUT", "/p/_doc/2?refresh", json!({ "a": "text", "b": { "c": "text", "d": 1 }, "status": 5 }))
        .await;
    let mapping = api.get("/p/_mapping").await["p"]["mappings"]["properties"].clone();
    let names =
        |object: &Value| object["properties"].as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(
        (names(&mapping["low"]), names(&mapping["b"])),
        (vec!["a".into(), "b.c".into(), "new".into(), "own".into()], vec!["d".to_string()])
    );
    assert!(mapping.get("a").is_none() && mapping.get("status").is_none(), "{mapping}");
    for (query, total) in [
        (json!({ "term": { "a": 5 } }), 1),
        (json!({ "range": { "b.c": { "gte": 3 } } }), 1),
        (json!({ "term": { "low.b.c": 3 } }), 1),
        (json!({ "term": { "own": "x" } }), 1),
        (json!({ "term": { "own": "4" } }), 0),
        (json!({ "term": { "new": 1 } }), 1),
        (json!({ "term": { "status": "active" } }), 1),
        (json!({ "exists": { "field": "b" } }), 2),
    ] {
        let answer = api.ok("POST", "/p/_search", json!({ "query": query })).await;
        assert_eq!(answer["hits"]["total"]["value"], total, "{query}");
    }
    let body = json!({ "query": { "ids": { "values": ["1"] } }, "fields": ["*"], "_source": false });
    let answer = api.ok("POST", "/p/_search", body).await;
    let shown = json!({
        "a": [5], "o.high.a": [5], "low.a": ["low"], "b.c": [3], "low.b.c": [3], "own": ["x"], "low.own": [4],
        "new": [1], "low.new": [1], "l": [{ "status": "active", "other": "z" }], "l.status": ["active"],
        "status": ["active"],
    });
    assert_eq!(answer["hits"]["hits"][0]["fields"], shown);
    let caps = &api.get("/p/_field_caps?fields=*").await["fields"];
    assert_eq!(caps["o.high"]["object"]["passthrough"], true);
    assert_eq!(caps["o"]["object"]["passthrough"], false);
    assert_eq!(caps["l"]["flattened"]["passthrough"], true);
    assert_eq!(caps["a"]["long"]["type"], "long");
    assert!(caps.get("b").is_some() && caps.get("low.b").is_none(), "{caps}");
    let of_one = &api.get("/p/_field_caps?fields=a,status").await["fields"];
    assert_eq!(of_one.as_object().unwrap().keys().collect::<Vec<_>>(), ["a", "o", "o.high", "status"]);
    let same = json!({ "properties": { "q": open(2, json!({})) } });
    let (status, answer) = api.call("PUT", "/p/_mapping", same).await;
    assert!(status == 400 && answer.to_string().contains("conflicting param [priority=2]"), "{answer}");

    // Dimensions are what is in the object, known or not.
    let mut dimensions = open(1, json!({ "host": keyword }));
    dimensions["time_series_dimension"] = true.into();
    let properties = json!({ "@timestamp": { "type": "date" }, "at": dimensions });
    let settings = json!({
        "index.mode": "time_series", "index.routing_path": ["at.*"],
        "index.time_series": { "start_time": "2020-01-01T00:00:00Z", "end_time": "2030-01-01T00:00:00Z" },
    });
    let body = json!({ "settings": settings, "mappings": { "properties": properties } });
    api.ok("PUT", "/m", body).await;
    for (host, pod) in [("a", 1), ("a", 2), ("b", 1)] {
        let document = json!({ "@timestamp": "2021-01-01T00:00:00Z", "at": { "host": host, "pod": { "n": pod, "id": "p q" } }, "v": 1 });
        api.ok("POST", "/m/_doc?refresh", document).await;
    }
    let mapping = api.get("/m/_mapping").await["m"]["mappings"]["properties"]["at"]["properties"].clone();
    let dimension = |kind: &str| json!({ "type": kind, "time_series_dimension": true });
    assert_eq!(
        mapping,
        json!({ "host": dimension("keyword"), "pod.id": dimension("keyword"), "pod.n": dimension("long") })
    );
    let aggs = json!({ "series": { "cardinality": { "field": "_tsid" } }, "hosts": { "terms": { "field": "host" } } });
    let answer = api.ok("POST", "/m/_search", json!({ "size": 0, "aggs": aggs })).await;
    assert_eq!(answer["aggregations"]["series"]["value"], 3);
    assert_eq!(answer["aggregations"]["hosts"]["buckets"][0], json!({ "key": "a", "doc_count": 2 }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_field_can_have_one_value_for_all_documents() {
    let api = Api::new();
    let constant = json!({ "type": "constant_keyword" });
    let fixed = |value: &str| json!({ "type": "constant_keyword", "value": value });
    let properties = json!({
        "c": fixed("Foo Bar"), "e": constant, "none": constant, "x": { "type": "alias", "path": "c" },
        "o": { "properties": { "i": constant } }, "s": { "type": "keyword", "copy_to": "to" }, "to": constant,
        "t": { "type": "text", "fields": { "k": fixed("q") } }, "n": { "type": "long" },
    });
    let templates = json!([{ "t": { "match": "k_*", "mapping": constant } }]);
    api.ok("PUT", "/c", json!({ "mappings": { "dynamic_templates": templates, "properties": properties } }))
        .await;
    api.ok("PUT", "/c/_doc/1?refresh", json!({ "n": 1 })).await;
    // What was there before has the value as well.
    api.ok(
        "PUT",
        "/c/_doc/2?refresh",
        json!({ "e": ["one"], "o": { "i": 5 }, "s": "copied", "k_a": "v", "n": 2 }),
    )
    .await;
    let known = api.get("/c/_mapping").await["c"]["mappings"]["properties"].clone();
    let told = json!([known["e"], known["o"]["properties"]["i"], known["to"], known["k_a"], known["none"]]);
    assert_eq!(told, json!([fixed("one"), fixed("5"), fixed("copied"), fixed("v"), constant]));
    for (document, why) in [
        (json!({ "e": "two" }), "values that are equal to the value defined in the mappings, but got [two]"),
        (json!({ "none": ["a", "b"] }), "but got [b]"),
        (json!({ "k_b": ["a", "b"] }), "but got [b]"),
        (json!({ "s": "else" }), "failed to parse field [to] of type [constant_keyword]"),
        (json!({ "t": "p" }), "failed to parse field [t.k] of type [constant_keyword]"),
        (json!({ "c": null }), "field [c] doesn't accept [null] values"),
        (json!({ "c": { "a": 1 } }), "failed to parse field [c] of type [constant_keyword]"),
    ] {
        let (status, answer) = api.call("PUT", "/c/_doc/3", document).await;
        assert!(status == 400 && answer.to_string().contains(why), "{answer}");
    }
    assert_eq!(api.get("/c/_mapping").await["c"]["mappings"]["properties"], known);

    let nothing = json!({ "match_none": {} });
    for (query, score) in [
        (json!({ "term": { "c": "Foo Bar" } }), Some(1.0)),
        (json!({ "term": { "x": { "value": "foo bar", "case_insensitive": true } } }), Some(1.0)),
        (json!({ "terms": { "c": ["a", "Foo"] } }), None),
        (json!({ "terms": { "c": ["a", "Foo Bar"] } }), Some(1.0)),
        // As if it were the name of an index: only `*` is a pattern.
        (json!({ "term": { "c": "F*r" } }), Some(1.0)),
        (json!({ "terms": { "c": ["a", "*Bar"] } }), Some(1.0)),
        (json!({ "match": { "c": "Foo Ba?" } }), None),
        (json!({ "wildcard": { "c": "Foo Ba?" } }), Some(1.0)),
        (json!({ "match_bool_prefix": { "c": "Foo B" } }), None),
        (json!({ "match_bool_prefix": { "c": "Foo B*" } }), Some(1.0)),
        (json!({ "range": { "c": {} } }), Some(1.0)),
        (json!({ "range": { "none": {} } }), None),
        (json!({ "match": { "c": { "query": "Fox Bar", "fuzziness": 1 } } }), Some(1.0)),
        (json!({ "match_phrase": { "c": "Foo" } }), None),
        (json!({ "fuzzy": { "c": { "value": "xoo Bar", "prefix_length": 1 } } }), None),
        (json!({ "prefix": { "c": "Foo" } }), Some(1.0)),
        (json!({ "wildcard": { "c": "foo*" } }), None),
        (json!({ "regexp": { "c": "F.+r" } }), Some(1.0)),
        (json!({ "range": { "c": { "gt": "Foo", "lt": "G" } } }), Some(1.0)),
        (json!({ "range": { "c": { "gt": "Foo Bar" } } }), None),
        (json!({ "multi_match": { "query": "Foo Bar", "fields": ["c*"] } }), Some(1.0)),
        (
            json!({ "query_string": { "query": "c:/F.*/ AND c:[A TO Z] AND e:one AND _exists_:c" } }),
            Some(4.0),
        ),
        (json!({ "query_string": { "query": "NOT e:one" } }), None),
        (json!({ "simple_query_string": { "query": "\"Foo Bar\"" } }), Some(1.0)),
        (json!({ "exists": { "field": "o" } }), Some(1.0)),
        (json!({ "exists": { "field": "none" } }), None),
        (json!({ "wildcard": { "none": "*" } }), None),
        (json!({ "bool": { "must_not": { "term": { "none": "a" } } } }), Some(0.0)),
        (json!({ "bool": { "must": { "term": { "c": "Foo Bar" } }, "must_not": nothing } }), Some(1.0)),
    ] {
        let answer = api.ok("POST", "/c/_search", json!({ "query": query })).await;
        let (total, best) = (&answer["hits"]["total"]["value"], &answer["hits"]["max_score"]);
        let expected = (&json!(score.map_or(0, |_| 2)), &json!(score));
        assert_eq!((total, best), expected, "{query}");
    }

    let terms = |field: &str| json!({ "terms": { "field": field, "missing": "nil" } });
    let answer = api
        .ok(
            "POST",
            "/c/_search",
            json!({
                "_source": false, "fields": ["*"], "docvalue_fields": ["c", "none"], "sort": ["c", "none", "_doc"],
                "aggs": { "c": terms("x"), "none": terms("none"), "n": { "cardinality": { "field": "c" } } },
                "script_fields": { "s": { "script": "doc['e'].value + doc['none'].size()" } },
            }),
        )
        .await;
    let first = &answer["hits"]["hits"][0];
    let shown = json!({
        "c": ["Foo Bar"], "x": ["Foo Bar"], "e": ["one"], "o.i": ["5"], "to": ["copied"], "k_a": ["v"],
        "t.k": ["q"], "n": [1], "s": ["one0"],
    });
    assert_eq!((&first["fields"], &first["sort"]), (&shown, &json!(["Foo Bar", null, 0])));
    let found = &answer["aggregations"];
    let bucket = |key: &str| json!([{ "key": key, "doc_count": 2 }]);
    assert_eq!((&found["c"]["buckets"], &found["none"]["buckets"]), (&bucket("Foo Bar"), &bucket("nil")));
    assert_eq!(found["n"]["value"], 1);
    let caps = &api.get("/c/_field_caps?fields=none").await["fields"]["none"]["keyword"];
    assert_eq!((&caps["searchable"], &caps["aggregatable"]), (&json!(true), &json!(true)));

    for (method, path, body, why) in [
        ("PUT", "/c/_mapping", json!({ "properties": { "c": fixed("a") } }), "[value] from [Foo Bar] to [a]"),
        (
            "PUT",
            "/d",
            json!({ "mappings": { "properties": { "c": fixed("a"), "t": { "type": "text", "fields": { "k": constant } } } } }),
            "without a [value] is not supported yet",
        ),
        (
            "POST",
            "/c/_search",
            json!({ "query": { "match_phrase_prefix": { "c": "F" } } }),
            "is of type [constant_keyword]",
        ),
        (
            "POST",
            "/c/_search",
            json!({ "query": { "intervals": { "c": { "match": { "query": "F" } } } } }),
            "is of type [constant_keyword]",
        ),
        (
            "POST",
            "/c/_search",
            json!({ "aggs": { "a": { "sum": { "field": "c" } } } }),
            "not supported for aggregation [sum]",
        ),
        ("POST", "/c/_search", json!({ "collapse": { "field": "c" } }), "collapse is not supported"),
        (
            "POST",
            "/c/_search",
            json!({ "fields": [{ "field": "c", "format": "yyyy" }] }),
            "doesn't support formats",
        ),
    ] {
        let (status, answer) = api.call(method, path, body).await;
        assert!(status == 400 && answer.to_string().contains(why), "{answer}");
    }

    // A mapping may tell the value, too, and names with dots are no obstacle.
    api.ok("PUT", "/c/_mapping", json!({ "properties": { "none": fixed("now") } })).await;
    let answer = api.ok("POST", "/c/_count", json!({ "query": { "term": { "none": "now" } } })).await;
    assert_eq!(answer["count"], 2);
    let flat = json!({ "subobjects": false, "properties": { "a.b": constant } });
    api.ok("PUT", "/f", json!({ "mappings": flat })).await;
    api.ok("PUT", "/f/_doc/1?refresh", json!({ "a": { "b": "x" } })).await;
    let flat = json!({ "subobjects": false, "properties": { "a.b": fixed("x") } });
    assert_eq!(api.get("/f/_mapping").await["f"]["mappings"], flat);
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_fields_hide_other_names_but_not_from_them() {
    let api = Api::new();
    let long = json!({ "type": "long" });
    let runtime = |kind: &str, script: &str| json!({ "type": kind, "script": script });
    let mapping = json!({
        "runtime": { "r": runtime("long", "emit(doc['n'].value * 2)"), "only": runtime("long", "emit(1)") },
        "properties": {
            "n": long, "r": { "type": "keyword" }, "c": { "type": "constant_keyword", "value": "one" },
            "f": { "type": "flattened" }, "t": { "type": "text" },
            "a": { "type": "alias", "path": "r" }, "b": { "type": "alias", "path": "n" },
            "d": { "type": "alias", "path": "c" }, "k": { "type": "alias", "path": "f.k" },
            "u": { "type": "alias", "path": "t" }, "tt": { "type": "alias", "path": "t" }, "o": { "type": "alias", "path": "only" },
            "p": { "type": "passthrough", "priority": 1, "properties": { "q": { "type": "keyword" } } },
        },
    });
    api.ok("PUT", "/r", json!({ "mappings": mapping })).await;
    for (id, n, word) in [(1, 4, "x"), (2, 1, "y")] {
        let document = json!({ "n": n, "r": word, "p": { "q": word }, "f": { "k": word }, "t": word });
        api.ok("PUT", &format!("/r/_doc/{id}?refresh"), document).await;
    }
    let all = json!({ "match_all": {} });
    for (runtime, query, found) in [
        (json!({}), json!({ "term": { "r": 8 } }), json!([["1", { "r": [8], "a": ["x"] }]])),
        (json!({}), json!({ "term": { "a": "y" } }), json!([["2", { "r": [2], "a": ["y"] }]])),
        // Such a name stands for no field.
        (json!({}), json!({ "exists": { "field": "o" } }), json!([])),
        (
            json!({ "b": runtime("keyword", "emit('B')"), "q": runtime("keyword", "emit(doc['p.q'].value + doc['a'].value)") }),
            json!({ "bool": { "must": [{ "term": { "b": "B" } }, { "term": { "q": "xx" } }] } }),
            json!([["1", { "r": [8], "a": ["x"], "b": ["B"], "q": ["xx"], "p.q": ["x"] }]]),
        ),
        (
            json!({ "n": runtime("keyword", "emit('N')"), "t": runtime("long", "emit(3)") }),
            json!({ "bool": { "must": [{ "range": { "b": { "gte": 2 } } }, { "match": { "u": "x" } }] } }),
            json!([["1", { "a": ["x"], "b": [4], "n": ["N"], "u": ["x"], "t": [3] }]]),
        ),
        (
            json!({ "c": runtime("keyword", "emit('two')"), "f.k": runtime("keyword", "emit('K')") }),
            json!({ "bool": {
                "must": [{ "term": { "c": "two" } }, { "term": { "d": "one" } }],
                "filter": [{ "term": { "f.k": "K" } }, { "term": { "k": "y" } }],
            } }),
            json!([["2", { "c": ["two"], "d": ["one"], "f.k": ["K"], "k": ["y"] }]]),
        ),
        // Only the name itself is taken, not those of the keys under it.
        (
            json!({ "f": runtime("long", "emit(3)") }),
            json!({ "bool": { "must": [{ "term": { "f": 3 } }, { "term": { "f.k": "y" } }] } }),
            json!([["2", { "f": [3], "f.k": ["y"] }]]),
        ),
        // One that is taken is not searched by another name that fits, too.
        (
            json!({ "t": runtime("keyword", "emit('N')") }),
            json!({ "multi_match": { "query": "x", "fields": ["t*"] } }),
            json!([]),
        ),
        (
            json!({ "t": runtime("keyword", "emit('N')") }),
            json!({ "multi_match": { "query": "x", "fields": ["tt*"] } }),
            json!([["1", { "t": ["N"], "tt": ["x"] }]]),
        ),
        (
            json!({ "x": runtime("keyword", "emit(doc['c'].value + doc['d'].value + doc['b'].value)") }),
            all.clone(),
            json!([["2", { "x": ["oneone1"] }], ["1", { "x": ["oneone4"] }]]),
        ),
    ] {
        let hits = found.as_array().unwrap();
        let fields: Vec<&String> = hits.iter().flat_map(|hit| hit[1].as_object().unwrap().keys()).collect();
        let asked = json!({
            "runtime_mappings": runtime, "query": query, "fields": fields, "sort": ["b"], "_source": false,
            "size": if runtime.get("b").is_some() { 1 } else { 9 },
        });
        let answer = api.ok("POST", "/r/_search", asked.clone()).await;
        let hits = answer["hits"]["hits"].as_array().unwrap().iter();
        let hits: Value = hits.map(|hit| json!([hit["_id"], hit["fields"]])).collect();
        assert_eq!(hits, found, "{asked}");
    }
    let asked = json!({
        "size": 0, "runtime_mappings": { "n": runtime("keyword", "emit('N')") },
        "aggs": { "own": { "terms": { "field": "n" } }, "other": { "sum": { "field": "b" } }, "a": { "terms": { "field": "a" } } },
    });
    let found = api.ok("POST", "/r/_search", asked).await["aggregations"].clone();
    assert_eq!(found["own"]["buckets"], json!([{ "key": "N", "doc_count": 2 }]));
    assert_eq!((&found["other"]["value"], found["a"]["buckets"].as_array().unwrap().len()), (&json!(5.0), 2));
    let caps = api.get("/r/_field_caps?fields=a,b,o,r").await["fields"].clone();
    let kinds: Vec<_> = caps
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, kinds)| (name, kinds.as_object().unwrap().keys().next().unwrap()))
        .collect();
    let kinds: Vec<String> = kinds.into_iter().map(|(name, kind)| format!("{name}:{kind}")).collect();
    assert_eq!(kinds, ["a:keyword", "b:long", "r:long"]);
    // An alias holds on to the field it is for.
    let gone = json!({ "runtime": { "only": null } });
    let (status, answer) = api.call("PUT", "/r/_mapping", gone).await;
    assert_eq!(status, 400);
    assert!(answer["error"]["reason"].as_str().unwrap().contains("Invalid [path] value [only]"), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_fields_are_made_where_names_have_dots() {
    let api = Api::new();
    let kinds = |mapping: &Value, of: &str| -> Vec<String> {
        let fields = mapping[of].as_object().into_iter().flatten();
        fields.map(|(name, field)| format!("{name}:{}", field["type"].as_str().unwrap_or("object"))).collect()
    };
    let word = json!({ "type": "keyword" });
    let templates = json!([{ "k": { "match": "k*", "mapping": word } }]);
    let mapping = json!({ "dynamic": "runtime", "subobjects": false, "dynamic_templates": templates });
    api.ok("PUT", "/m", json!({ "mappings": mapping })).await;
    let document = json!({
        "a": { "b": "x", "c": [1, 2] }, "a.d": true, "e.f.g": 1.5, "l": [{ "i": 1 }, { "i": "x" }], "n": null, "kk": 1,
    });
    api.ok("PUT", "/m/_doc/1?refresh", document).await;
    api.ok("PUT", "/m/_doc/2?refresh", json!({ "a": "whole", "a.b": "y" })).await;
    let mapping = api.get("/m/_mapping").await["m"]["mappings"].clone();
    let made = ["a:keyword", "a.b:keyword", "a.c:long", "a.d:boolean", "e.f.g:double", "l.i:keyword"];
    assert_eq!(
        (kinds(&mapping, "runtime"), kinds(&mapping, "properties")),
        (made.map(str::to_owned).into(), vec!["kk:keyword".into()])
    );
    let asked = json!({ "query": { "term": { "a.b": "x" } }, "fields": ["*"], "_source": false });
    let fields = api.ok("POST", "/m/_search", asked).await["hits"]["hits"][0]["fields"].clone();
    let expected =
        json!({ "a.b": ["x"], "a.c": [1, 2], "a.d": [true], "e.f.g": [1.5], "l.i": ["1", "x"], "kk": ["1"] });
    assert_eq!(fields, expected);

    // Nothing is new that a runtime field is there for.
    let inner = json!({ "type": "object", "subobjects": false });
    let known = json!({ "r": word, "o.r": word, "d.e.f": word });
    let mapping = json!({ "dynamic": "strict", "runtime": known, "properties": { "d": inner, "o": { "properties": { "k": word } } } });
    api.ok("PUT", "/s", json!({ "mappings": mapping })).await;
    for document in [json!({ "r": "x" }), json!({ "o": { "r": "x" } }), json!({ "d": { "e.f": "x" } })] {
        api.ok("POST", "/s/_doc", document).await;
    }
    for document in [json!({ "d": { "g": "x" } }), json!({ "o": { "g": "x" } })] {
        assert_eq!(api.call("POST", "/s/_doc", document).await.0, 400);
    }
}

#[tokio::test]
async fn requests_choose_the_templates_of_new_fields() {
    let api = Api::new();
    let templates = json!([
        { "word": { "mapping": { "type": "keyword" } } },
        { "whole": { "match_mapping_type": "string", "match": "no", "mapping": { "type": "integer" } } },
        { "place": { "mapping": { "type": "geo_point" } } },
        { "flat": { "mapping": { "type": "flattened" } } },
        { "shut": { "mapping": { "type": "object", "dynamic": false } } },
        { "made": { "runtime": { "type": "keyword" } } },
        { "open": { "runtime": {} } },
    ]);
    api.ok("PUT", "/d", json!({ "mappings": { "dynamic_templates": templates } })).await;
    let bulk = async |action: &str, options: Value, document: Value| {
        let lines = format!("{}\n{document}\n", json!({ (action): options }));
        let (status, answer) = api.text("POST", "/d/_bulk", lines).await;
        let answer: Value = serde_json::from_str(&answer).unwrap();
        match status {
            200 => answer["items"][0][action].clone(),
            _ => answer,
        }
    };
    for (chosen, document) in [
        // None of them is for a field that it was not chosen for.
        (json!(null), json!({ "text": "x", "o": { "a": "x" } })),
        (json!({}), json!({ "number": 1 })),
        (json!({ "o.b": "word", "c.d": "whole" }), json!({ "o": { "b": 5 }, "c.d": ["7", [8]] })),
        (json!({ "at": "place" }), json!({ "at": { "lat": 1, "lon": 2 } })),
        (json!({ "f": "flat", "s": "shut" }), json!({ "f.a": "x", "s.a": 1 })),
        (json!({ "r": "made", "q": "open" }), json!({ "r": 3, "q": { "a": true } })),
        // It makes no difference where there is nothing new.
        (json!({ "text": "none", "other": "none", "null": "none" }), json!({ "text": "y", "null": null })),
    ] {
        let done = bulk("index", json!({ "dynamic_templates": chosen }), document).await;
        assert_eq!(done["status"], 201, "{done}");
    }
    let mapping = api.get("/d/_mapping").await["d"]["mappings"].clone();
    let long_text =
        json!({ "type": "text", "fields": { "keyword": { "type": "keyword", "ignore_above": 256 } } });
    let expected = json!({
        "text": long_text, "number": { "type": "long" }, "at": { "type": "geo_point" },
        "o": { "properties": { "a": long_text, "b": { "type": "keyword" } } },
        "c": { "properties": { "d": { "type": "integer" } } }, "f": { "type": "flattened" },
        "s": { "type": "object", "dynamic": "false" }, "q": { "properties": { "a": { "type": "boolean" } } },
    });
    assert_eq!(mapping["properties"], expected);
    assert_eq!(mapping["runtime"], json!({ "r": { "type": "keyword" } }));

    // A field that cannot hold the object that its name stands for.
    for (chosen, document, preview) in [
        (
            json!({ "x": "word" }),
            json!({ "x.a": "y" }),
            "[x] of type [keyword] in document with id '1'. Preview of field's value: '{a=y}'",
        ),
        (json!({ "x": "word", "x.a": "word" }), json!({ "x": [{ "a": 1 }] }), "[x] of type [keyword]"),
        (json!({ "x.a": "word" }), json!({ "x.a.b": 1 }), "[x.a] of type [keyword]"),
        (json!({ "x": "made" }), json!({ "x": { "a": 1 } }), "[x] of type [keyword]"),
        (
            json!({ "x": "none" }),
            json!({ "x.a": 1 }),
            "Can't find dynamic template for dynamic template name [none] of field [x]",
        ),
        (json!({ "x": 5 }), json!({ "x": [] }), "template name [5] of field [x]"),
    ] {
        let done = bulk("create", json!({ "_id": "1", "dynamic_templates": chosen }), document).await;
        assert_eq!(
            (&done["status"], &done["error"]["type"]),
            (&json!(400), &json!("document_parsing_exception"))
        );
        assert!(done["error"]["reason"].as_str().unwrap().contains(preview), "{done}");
    }
    assert_eq!(api.get("/d/_mapping").await["d"]["mappings"], mapping);
    // Nor does it matter what documents after it bring.
    let lines = [json!({ "x": "word" }), json!({ "x.a": "word" }), json!({ "x": "word" })].map(|chosen| {
        format!("{}\n{{\"x.a\":\"y\"}}\n", json!({ "index": { "dynamic_templates": chosen } }))
    });
    let (_, answer) = api.text("POST", "/d/_bulk", lines.concat()).await;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    let each = answer["items"].as_array().unwrap().iter().map(|item| &item["index"]["status"]);
    assert_eq!(each.collect::<Vec<_>>(), [400, 201, 201], "{answer}");
    for (action, chosen, why) in [
        ("update", json!({ "x": "word" }), "Update request in line [1] does not accept dynamic_templates"),
        (
            "index",
            json!(["word"]),
            "expected a simple value for field [dynamic_templates] but found [START_ARRAY]",
        ),
        ("index", json!("word"), "contains an unknown parameter [dynamic_templates]"),
        ("index", json!({ "x": null }), "Expected text but found VALUE_NULL"),
    ] {
        let refused =
            bulk(action, json!({ "_id": "1", "dynamic_templates": chosen }), json!({ "doc": {} })).await;
        assert_eq!(refused["status"], 400, "{refused}");
        assert!(refused["error"]["reason"].as_str().unwrap().contains(why), "{refused}");
    }

    // None may be said to be chosen for any operation.
    let none = json!({ "_id": "e", "dynamic_templates": {} });
    let [upsert, delete] = ["update", "delete"].map(|action| json!({ action: none }));
    let lines = format!("{upsert}\n{}\n{delete}\n", json!({ "doc": { "number": 2 }, "doc_as_upsert": true }));
    let (_, answer) = api.text("POST", "/d/_bulk", lines).await;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["items"][0]["update"]["status"], 201, "{answer}");
    assert_eq!(answer["items"][1]["delete"]["status"], 200, "{answer}");

    // Pipelines can choose some as well.
    let set = json!({ "set": { "field": "_dynamic_templates", "value": { "p": "word" } } });
    api.ok("PUT", "/_ingest/pipeline/p", json!({ "processors": [set] })).await;
    let options = json!({ "pipeline": "p", "dynamic_templates": { "p": "flat", "p2": "word" } });
    assert_eq!(bulk("index", options, json!({ "p": 1, "p2": 2 })).await["status"], 201);
    let set = json!({ "set": { "field": "_dynamic_templates.p3", "value": "place" } });
    api.ok("PUT", "/_ingest/pipeline/q", json!({ "processors": [set] })).await;
    let docs = json!({ "docs": [{ "_index": "d", "_source": { "p3": "nowhere" } }] });
    let tried = api.ok("POST", "/_ingest/_simulate?pipeline=q", docs).await;
    let why = tried["docs"][0]["doc"]["error"]["reason"].as_str().unwrap_or_default();
    assert!(why.contains("[p3] of type [geo_point]"), "{tried}");
    let mapping = api.get("/d/_mapping").await["d"]["mappings"]["properties"].clone();
    assert_eq!(
        (&mapping["p"], &mapping["p2"]),
        (&json!({ "type": "keyword" }), &json!({ "type": "keyword" }))
    );
}
