//! What is asked in one place about fields that are in another: in the
//! documents, in their nested objects, or in others.

use serde_json::{Value, json};

use super::Api;
use super::names::{index, nested};

const NONE: i64 = i64::MAX;

#[tokio::test(flavor = "multi_thread")]
async fn sorting_goes_by_what_is_in_the_objects() {
    let api = Api::new();
    let number = json!({ "type": "long" });
    let copied = |option: &str| json!({ "type": "nested", option: true, "properties": { "v": number } });
    let object = json!({ "k": { "type": "keyword" }, "v": number, "b": copied("include_in_parent") });
    let mapping = json!({ "properties": {
        "a": { "type": "nested", "properties": object },
        "r": copied("include_in_root"),
        "up": copied("include_in_parent"),
    } });
    let several =
        json!([{ "k": "x" }, { "k": "y", "v": 7, "b": [{ "v": 5 }, { "v": 8 }] }, { "k": "z", "v": 3 }]);
    let docs = json!([
        { "a": several, "r": { "v": 5 } },
        { "a": [{ "k": "x", "v": 9, "b": { "v": 2 } }], "r": [{ "v": 2 }, { "v": 8 }] },
        {},
    ]);
    index(&api, "i", mapping, docs).await;

    let inside = |more: Value| {
        let mut nested = json!({ "path": "a" });
        nested.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        nested
    };
    let (one, two) = (json!({ "max_children": 1 }), json!({ "max_children": 2 }));
    let chosen = json!({ "max_children": 1, "filter": { "terms": { "a.k": ["x", "z"] } } });
    for (field, order, within, expected) in [
        // The objects around have them, too.
        ("a.b.v", "asc", inside(json!({})), [("2", 2), ("1", 5), ("3", NONE)]),
        ("a.b.v", "desc", inside(json!({})), [("1", 8), ("2", 2), ("3", i64::MIN)]),
        ("r.v", "asc", Value::Null, [("2", 2), ("1", 5), ("3", NONE)]),
        ("r.v", "desc", Value::Null, [("2", 8), ("1", 5), ("3", i64::MIN)]),
        // An object without a value is none of the children.
        ("a.v", "asc", inside(one.clone()), [("1", 7), ("2", 9), ("3", NONE)]),
        ("a.v", "asc", inside(two), [("1", 3), ("2", 9), ("3", NONE)]),
        ("a.v", "desc", inside(one), [("2", 9), ("1", 7), ("3", i64::MIN)]),
        ("a.v", "asc", inside(chosen), [("1", 3), ("2", 9), ("3", NONE)]),
    ] {
        let mut by = json!({ "order": order });
        if !within.is_null() {
            by["nested"] = within;
        }
        let sort = json!({ "sort": [{ field: by }] });
        let found = api.ok("POST", "/i/_search", sort.clone()).await;
        let hits = found["hits"]["hits"].as_array().unwrap().iter();
        let hits: Vec<_> =
            hits.map(|hit| (hit["_id"].as_str().unwrap(), hit["sort"][0].as_i64().unwrap())).collect();
        assert_eq!(hits, expected, "{sort}");
    }
    for field in ["a.v", "a.b.v", "up.v"] {
        let (status, _, why) = api.refused("POST", "/i/_search", json!({ "sort": [field] })).await;
        let expected =
            format!("it is mandatory to set the [nested] context on the nested sort field: [{field}].");
        assert_eq!((status, why), (400, expected));
    }

    let further_in = json!({ "path": "a", "nested": { "path": "a.b" } });
    for (field, within, expected) in [
        ("a.b.v", Value::Null, [(1, 5), (0, NONE), (2, NONE)]),
        ("a.b.v", json!({ "path": "a.b" }), [(1, 5), (0, NONE), (2, NONE)]),
        ("a.b.v", further_in, [(1, 5), (0, NONE), (2, NONE)]),
        // They are in the document and not in themselves.
        ("a.v", json!({ "path": "a" }), [(0, NONE), (1, NONE), (2, NONE)]),
        ("a.v", json!({ "path": "r" }), [(0, NONE), (1, NONE), (2, NONE)]),
    ] {
        let mut by = json!({ "order": "asc" });
        if !within.is_null() {
            by["nested"] = within;
        }
        let sort = json!({ "sort": [{ field: by }] });
        let query = json!({ "bool": {
            "must": nested("a", json!({ "match_all": {} }), sort.clone()),
            "filter": { "ids": { "values": ["1"] } },
        } });
        let found = api.ok("POST", "/i/_search", json!({ "query": query })).await;
        let hits = found["hits"]["hits"][0]["inner_hits"]["a"]["hits"]["hits"].as_array().unwrap().iter();
        let hits =
            hits.map(|hit| (hit["_nested"]["offset"].as_u64().unwrap(), hit["sort"][0].as_i64().unwrap()));
        assert_eq!(hits.collect::<Vec<_>>(), expected, "{sort}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn aggregations_know_fields_that_are_elsewhere() {
    let api = Api::new();
    let (word, number) = (json!({ "type": "keyword" }), json!({ "type": "long" }));
    let inner = json!({ "type": "nested", "properties": { "k": word } });
    let object = json!({ "k": word, "n": number, "t": { "type": "text" }, "p": inner });
    let mapping = json!({ "properties": { "k": word, "o": { "type": "nested", "properties": object } } });
    let docs = json!([
        { "k": "a", "o": [{ "k": "x", "n": 1, "p": { "k": "i" } }, { "k": "y", "n": 2 }] },
        { "k": "b" },
    ]);
    index(&api, "i", mapping, docs).await;
    let ask = async |aggs: Value| {
        let path =
            "/i/_search?filter_path=aggregations.**.buckets,aggregations.**.value,aggregations.**.*count";
        let answer = api.ok("POST", path, json!({ "size": 0, "aggs": aggs })).await;
        answer["aggregations"].clone()
    };
    let terms = |field: &str, more: Value| {
        let mut terms = json!({ "field": field });
        terms.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "terms": terms })
    };
    let all = json!({ "min_doc_count": 0 });
    let last = json!({ "min_doc_count": 0, "order": { "_key": "desc" }, "size": 1 });
    let found = ask(json!({
        "words": terms("o.k", all.clone()), "last": terms("o.n", last), "only_found": terms("o.k", json!({})),
        "missing": terms("o.n", json!({ "missing": 7 })), "nix": terms("nix", all.clone()),
        "o": { "nested": { "path": "o" }, "aggs": { "k": terms("k", all) } },
    }))
    .await;
    let counts = |of: &str| -> Value {
        let buckets = found.pointer(of).unwrap()["buckets"].as_array().unwrap();
        buckets.iter().map(|bucket| json!([bucket["key"], bucket["doc_count"]])).collect()
    };
    assert_eq!(counts("/words"), json!([["x", 0], ["y", 0]]));
    assert_eq!(counts("/last"), json!([[2, 0]]));
    assert_eq!((counts("/only_found"), counts("/nix")), (json!([]), json!([])));
    assert_eq!(counts("/missing"), json!([[7, 2]]));
    assert_eq!(counts("/o/k"), json!([["a", 0], ["b", 0]]));
    let found = ask(json!({ "s": { "significant_terms": { "field": "o.k" } } })).await;
    assert_eq!(found["s"], json!({ "doc_count": 2, "bg_count": 2, "buckets": [] }));
    for (aggs, expected) in [
        (
            json!({ "x": { "avg": { "field": "o.k" } } }),
            "Field [o.k] of type [keyword] is not supported for aggregation [avg]",
        ),
        (json!({ "x": terms("o.t", json!({})) }), "Fielddata is disabled on [o.t] in [i]."),
    ] {
        let (status, _, why) = api.refused("POST", "/i/_search", json!({ "size": 0, "aggs": aggs })).await;
        assert!(status == 400 && why.starts_with(expected), "{status} {why}");
    }
}

/// An index may have the objects that an aggregation goes back to, but not
/// those that it comes from.
#[tokio::test(flavor = "multi_thread")]
async fn aggregations_go_back_to_objects_from_none() {
    let api = Api::new();
    let number = json!({ "type": "long" });
    let deep = json!({ "n": number, "p": { "type": "nested", "properties": { "n": number } } });
    let mapping =
        |object: Value| json!({ "properties": { "o": { "type": "nested", "properties": object } } });
    index(&api, "deep", mapping(deep), json!([{ "o": [{ "n": 1, "p": { "n": 5 } }, { "n": 2 }] }, {}])).await;
    index(&api, "flat", mapping(json!({ "n": number })), json!([{ "o": { "n": 3 } }])).await;
    let top = json!({ "top_hits": { "size": 1, "sort": [{ "o.n": "asc" }] } });
    let back = json!({ "reverse_nested": { "path": "o" }, "aggs": { "top": top } });
    let aggs = json!({ "p": { "nested": { "path": "o.p" }, "aggs": { "back": back } } });
    for (indexes, documents, found) in
        [("deep,flat", 3, json!([1])), ("deep", 2, json!([1])), ("flat", 1, json!([]))]
    {
        let body = json!({ "size": 0, "aggs": aggs });
        let answer = api.ok("POST", &format!("/{indexes}/_search"), body).await;
        assert_eq!(
            (&answer["hits"]["total"]["value"], &answer["_shards"]["failed"]),
            (&json!(documents), &json!(0))
        );
        let back = &answer["aggregations"]["p"]["back"];
        let hits = back["top"]["hits"]["hits"].as_array().unwrap().iter();
        let sorted: Value = hits.map(|hit| hit["sort"][0].clone()).collect();
        assert_eq!(
            (&back["doc_count"], sorted),
            (&json!(found.as_array().unwrap().len()), found),
            "{indexes}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn term_vectors_cover_all_objects_of_a_document() {
    let api = Api::new();
    let text = json!({ "type": "text" });
    let mapping =
        json!({ "properties": { "t": text, "o": { "type": "nested", "properties": { "t": text } } } });
    let docs = json!([
        { "t": "red dog", "o": [{ "t": "red fox" }, { "t": "red cat" }] },
        { "o": { "t": "blue red" } },
    ]);
    index(&api, "i", mapping, docs).await;
    let path = "/i/_termvectors/1?term_statistics=true&fields=";
    let found = api.get(&format!("{path}o.t")).await["term_vectors"].take();
    let token = |position: u32, start: u32| json!({ "position": position, "start_offset": start, "end_offset": start + 3 });
    let word = |documents: u32, tokens: Value| {
        let count = tokens.as_array().unwrap().len();
        json!({ "doc_freq": documents, "ttf": documents, "term_freq": count, "tokens": tokens })
    };
    let terms = json!({
        "cat": word(1, json!([token(103, 12)])),
        "fox": word(1, json!([token(1, 4)])),
        "red": word(3, json!([token(0, 0), token(102, 8)])),
    });
    let statistics = json!({ "sum_doc_freq": 6, "doc_count": 3, "sum_ttf": 6 });
    assert_eq!(found, json!({ "o.t": { "field_statistics": statistics, "terms": terms } }));
    let names = |answer: &Value| -> Vec<String> {
        answer["term_vectors"].as_object().unwrap().keys().cloned().collect()
    };
    assert_eq!(names(&api.get(&format!("{path}*")).await), ["o.t", "t"]);
    assert_eq!(names(&api.get(&format!("{path}t")).await), ["t"]);
    let given = json!({ "doc": { "t": "red dog", "o": { "t": "blue" } } });
    assert_eq!(names(&api.ok("POST", "/i/_termvectors", given).await), ["o.t", "t"]);
}
