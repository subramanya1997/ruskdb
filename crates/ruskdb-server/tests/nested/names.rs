//! Fields of nested objects under other names and names with dots, and what
//! the mapping alone knows of them.

use serde_json::{Value, json};

use super::Api;

pub async fn index(api: &Api, name: &str, mapping: Value, docs: Value) {
    api.ok("PUT", &format!("/{name}"), json!({ "mappings": mapping })).await;
    for (number, doc) in docs.as_array().unwrap().iter().enumerate() {
        api.ok("PUT", &format!("/{name}/_doc/{}", number + 1), doc.clone()).await;
    }
    api.ok("POST", &format!("/{name}/_refresh"), Value::Null).await;
}

/// The status and the first cause of what is wrong with a search.
pub async fn refused(api: &Api, body: Value) -> (u16, String) {
    let (status, answer) = api.call("POST", "/i/_search", body).await;
    let why = answer.pointer("/error/root_cause/0/reason").and_then(Value::as_str);
    (status, why.unwrap_or_else(|| panic!("{answer}")).to_string())
}

/// What there is at `part` of each hit, by its id or its place in its document.
fn shown(section: &Value, part: &str) -> Value {
    let hits = section["hits"]["hits"].as_array().unwrap();
    let place = |hit: &Value| hit.pointer("/_nested/offset").unwrap_or(&hit["_id"]).clone();
    hits.iter().map(|hit| json!([place(hit), hit.pointer(part).unwrap_or(&Value::Null)])).collect()
}

fn inner(answer: &Value, hit: usize, part: &str) -> Value {
    let inner = answer["hits"]["hits"][hit]["inner_hits"].as_object().unwrap();
    shown(inner.values().next().unwrap(), part)
}

fn ids(answer: &Value) -> Vec<&str> {
    answer["hits"]["hits"].as_array().unwrap().iter().map(|hit| hit["_id"].as_str().unwrap()).collect()
}

pub fn nested(path: &str, query: Value, hits: Value) -> Value {
    json!({ "nested": { "path": path, "query": query, "inner_hits": hits } })
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_of_objects_go_by_other_names() {
    let api = Api::new();
    let (word, long) = (json!({ "type": "keyword" }), json!({ "type": "long" }));
    let alias = |path: &str| json!({ "type": "alias", "path": path });
    let fixed = |value: &str| json!({ "type": "constant_keyword", "value": value });
    let mapping = json!({ "properties": {
        "n": long, "kind": fixed("order"),
        "a": { "type": "nested", "properties": {
            "k": word, "t": { "type": "text" }, "m": long,
            "z": alias("a.k"), "zt": alias("a.t"), "c": fixed("line"),
            "p": { "type": "passthrough", "priority": 1, "properties": { "x": word, "m": long } },
        } },
    } });
    let docs = json!([
        { "n": 1, "a": [{ "k": "red", "t": "red wine", "m": 4, "p": { "x": "u", "m": 7 } },
                        { "k": "blue", "t": "blue", "p.x": "v" }] },
        { "n": 2, "a": { "k": "red" } },
        { "n": 3 },
    ]);
    index(&api, "i", mapping, docs).await;
    let search = async |body: Value| api.ok("POST", "/i/_search", body).await;

    let fields = json!({ "fields": ["a.z", "a.c", "kind", "x"] });
    let found =
        search(json!({ "query": nested("a", json!({ "term": { "a.z": "red" } }), fields), "sort": ["n"] }))
            .await;
    assert_eq!(ids(&found), ["1", "2"]);
    let object = json!([{ "z": ["red"], "c": ["line"] }]);
    assert_eq!(inner(&found, 0, "/fields"), json!([[0, { "a": object, "kind": ["order"], "x": ["u"] }]]));
    assert_eq!(inner(&found, 1, "/fields"), json!([[0, { "a": object, "kind": ["order"] }]]));
    let marked = json!({ "highlight": { "fields": { "a.zt": {} } } });
    let found = search(json!({ "query": nested("a", json!({ "match": { "a.zt": "wine" } }), marked) })).await;
    assert_eq!(inner(&found, 0, "/highlight"), json!([[0, { "a.zt": ["red <em>wine</em>"] }]]));
    let found = search(json!({ "query": nested("a", json!({ "term": { "x": "v" } }), json!({})) })).await;
    assert_eq!(inner(&found, 0, "/_source/k"), json!([[1, "blue"]]));

    // A short name does not say in what objects the field is.
    let asked = json!({ "fields": ["x", "m", "a.m", "a.z", "a.c"], "_source": false, "sort": ["n"] });
    let (red, blue) =
        (json!({ "m": [4], "z": ["red"], "c": ["line"] }), json!({ "z": ["blue"], "c": ["line"] }));
    let expected = json!([
        ["1", { "x": ["u", "v"], "m": [7], "a": [red, blue] }],
        ["2", { "a": object }],
        ["3", null],
    ]);
    assert_eq!(shown(&search(asked).await, "/fields"), expected);

    let sort = json!([{ "a.z": { "nested": { "path": "a" } } }, "n"]);
    let sorted = json!([["1", ["blue", 1]], ["2", ["red", 2]], ["3", [null, 3]]]);
    assert_eq!(shown(&search(json!({ "sort": sort })).await, "/sort"), sorted);
    let grouped = search(json!({ "collapse": { "field": "a.z" }, "sort": ["n"] })).await;
    assert_eq!(shown(&grouped, "/fields"), json!([["1", null]]));
    let terms = |field: &str| json!({ "terms": { "field": field } });
    let within = json!({ "z": terms("a.z"), "c": terms("a.c"), "kind": terms("kind"), "x": terms("x") });
    let aggs =
        json!({ "a": { "nested": { "path": "a" }, "aggs": within }, "c": terms("a.c"), "z": terms("a.z") });
    let answer = search(json!({ "size": 0, "aggs": aggs })).await;
    let counts = |of: &str| -> Value {
        let buckets = answer["aggregations"].pointer(of).unwrap()["buckets"].as_array().unwrap();
        buckets.iter().map(|bucket| json!([bucket["key"], bucket["doc_count"]])).collect()
    };
    assert_eq!(counts("/a/z"), json!([["red", 2], ["blue", 1]]));
    assert_eq!(counts("/a/x"), json!([["u", 1], ["v", 1]]));
    assert_eq!((counts("/a/c"), counts("/c")), (json!([["line", 3]]), json!([["line", 3]])));
    assert_eq!((counts("/a/kind"), counts("/z")), (json!([["order", 3]]), json!([])));

    for (field, all, with_objects) in
        [("a.z", "", "1 2"), ("x", "", "1"), ("a.c", "1 2 3", "1 2"), ("a", "1 2 3", "1 2")]
    {
        let query = json!({ "exists": { "field": field } });
        let found = search(json!({ "query": query, "sort": ["n"] })).await;
        assert_eq!(ids(&found).join(" "), all, "{field}");
        let found = search(json!({ "query": nested("a", query, json!({})), "sort": ["n"] })).await;
        assert_eq!(ids(&found).join(" "), with_objects, "{field}");
    }
    let caps = api.get("/i/_field_caps?fields=a.z,a.c,x,a.zt").await["fields"].take();
    let kinds: Vec<String> = caps
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, of)| format!("{name}:{}", of.as_object().unwrap().keys().next().unwrap()))
        .collect();
    assert_eq!(kinds.join(" "), "a:nested a.c:keyword a.p:object a.z:keyword a.zt:text x:keyword");

    for (body, reason) in [
        (
            json!({ "sort": ["a.z"] }),
            "it is mandatory to set the [nested] context on the nested sort field: [a.z].",
        ),
        (
            json!({ "sort": ["a.c"] }),
            "it is mandatory to set the [nested] context on the nested sort field: [a.c].",
        ),
        (json!({ "sort": [{ "a.c": { "nested": { "path": "a" } } }] }), "is not supported yet"),
        (
            json!({ "suggest": { "s": { "text": "wime", "term": { "field": "a.zt" } } } }),
            "is not supported yet",
        ),
    ] {
        let (status, answer) = api.call("POST", "/i/_search", body.clone()).await;
        let why = answer["error"]["root_cause"][0]["reason"].as_str().unwrap_or_default();
        assert!(status == 400 && why.contains(reason), "{body}: {why}");
    }
    let elsewhere = [
        json!({ "out": alias("a.k") }),
        json!({ "b": { "type": "nested", "properties": { "z": alias("n") } } }),
    ];
    for fields in elsewhere {
        let (_, _, why) = api.refused("PUT", "/i/_mapping", json!({ "properties": fields })).await;
        assert!(why.contains("an alias must have the same nested scope as its target"), "{why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_have_names_with_dots() {
    let api = Api::new();
    let (word, long) = (json!({ "type": "keyword" }), json!({ "type": "long" }));
    let rule =
        json!({ "path_match": "r.*", "match_mapping_type": "object", "mapping": { "type": "nested" } });
    let mapping = json!({ "subobjects": false, "properties": {
        "n": long, "o.ab": word,
        "o.a": { "type": "nested", "properties": { "k": word, "q": { "properties": { "m": long } } } },
        "w": { "type": "nested", "subobjects": false, "properties": { "x": word, "x.y": long } },
    } });
    let docs = json!([
        { "n": 1, "o.a": [{ "k": "red", "q": { "m": 1 } }, { "k": "blue", "q": { "m": 5 } }], "o.ab": "s",
          "w": [{ "x": "s", "x.y": 3 }, { "x.y": 4 }] },
        { "n": 2, "o": { "a": { "k": "red" }, "ab": "t" }, "w": { "x": "s", "x.y": 9, "new.f": 1 } },
        { "n": 3, "o.a": [{ "k": "green", "new": { "l": 1 } }] },
    ]);
    index(&api, "i", mapping, docs).await;
    let search = async |body: Value| api.ok("POST", "/i/_search", body).await;
    let both =
        |word: Value, number: Value| json!({ "bool": { "filter": [{ "term": word }, { "range": number }] } });

    let above_two = json!({ "o.a.q.m": { "gt": 2 } });
    let query = both(json!({ "o.a.k": "red" }), above_two.clone());
    assert!(ids(&search(json!({ "query": nested("o.a", query, json!({})) })).await).is_empty());
    let query = both(json!({ "o.a.k": "blue" }), above_two);
    let found = search(json!({ "query": nested("o.a", query, json!({ "fields": ["o.a.*"] })) })).await;
    assert_eq!(inner(&found, 0, "/fields"), json!([[1, { "o.a": [{ "k": ["blue"], "q.m": [5] }] }]]));
    let query = both(json!({ "w.x": "s" }), json!({ "w.x.y": { "gt": 3 } }));
    let found = search(json!({ "query": nested("w", query, json!({})) })).await;
    assert_eq!(ids(&found), ["2"]);
    assert_eq!(inner(&found, 0, "/_source"), json!([[0, { "x": "s", "x.y": 9, "new.f": 1 }]]));

    let sort = json!([{ "w.x.y": { "order": "desc", "nested": { "path": "w" } } }, "n"]);
    let found = search(json!({ "sort": sort, "fields": ["*"], "_source": false })).await;
    let of_first = json!({ "n": [1], "o.ab": ["s"],
        "o.a": [{ "k": ["red"], "q.m": [1] }, { "k": ["blue"], "q.m": [5] }],
        "w": [{ "x": ["s"], "x.y": [3] }, { "x.y": [4] }] });
    assert_eq!(ids(&found), ["2", "1", "3"]);
    assert_eq!(shown(&found, "/fields")[1][1], of_first);
    let back = json!({ "reverse_nested": {}, "aggs": { "ab": { "terms": { "field": "o.ab" } } } });
    let aggs = json!({ "o": { "nested": { "path": "o.a" }, "aggs": { "back": back } } });
    let counted = &search(json!({ "size": 0, "aggs": aggs })).await["aggregations"]["o"];
    assert_eq!((&counted["doc_count"], &counted["back"]["doc_count"]), (&json!(4), &json!(3)));
    assert_eq!(counted["back"]["ab"]["buckets"].as_array().unwrap().len(), 2);
    let mapped = api.get("/i/_mapping").await["i"]["mappings"]["properties"].take();
    assert_eq!(mapped["w"]["properties"]["new.f"], long);
    assert_eq!(mapped["o.a"]["properties"]["new"], json!({ "properties": { "l": long } }));

    // Rules for new fields can make such objects.
    let docs =
        json!([{ "r.a": [{ "x": 1, "y": 2 }, { "x": 3, "y": 4 }] }, { "r": { "a": { "x": 1, "y": 4 } } }]);
    index(&api, "j", json!({ "dynamic_templates": [{ "r": rule }] }), docs).await;
    let query = json!({ "bool": { "filter": [{ "term": { "r.a.x": 1 } }, { "term": { "r.a.y": 4 } }] } });
    let found = api.ok("POST", "/j/_search", json!({ "query": nested("r.a", query, json!({})) })).await;
    assert_eq!(ids(&found), ["2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn sources_have_what_columns_of_objects_have_not() {
    let api = Api::new();
    let (word, text) = (json!({ "type": "keyword" }), json!({ "type": "text" }));
    let makers = json!([{ "id": "m1", "name": "One" }, { "id": "m2", "name": "Two" }]);
    index(&api, "makers", json!({ "properties": { "id": word, "name": word } }), makers).await;
    let maker = |input: &str| {
        json!({ "type": "lookup", "target_index": "makers", "target_field": "id", "input_field": input,
            "fetch_fields": ["name"] })
    };
    let mapping = json!({ "runtime": { "by": maker("m"), "each": maker("a.m") }, "properties": {
        "n": { "type": "long" }, "m": word, "all": text, "r": text,
        "a": { "type": "nested", "properties": {
            "m": word, "t": { "type": "text", "copy_to": ["all", "a.sum"] }, "sum": text,
            "s": { "type": "long", "doc_values": false },
            "b": { "type": "nested", "properties": { "u": { "type": "text", "copy_to": "a.sum" } } },
        } },
    } });
    let docs = json!([
        { "n": 1, "m": "m1", "r": "root", "a": [
            { "m": "m1", "t": "red wine", "s": [3, 1] },
            { "m": "m2", "t": "white", "s": 2, "b": [{ "u": "deep" }, {}] },
        ] },
        { "n": 2, "m": "m2", "a": { "t": "more" } },
        { "n": 3 },
    ]);
    index(&api, "i", mapping, docs).await;
    let search = async |body: Value| api.ok("POST", "/i/_search", body).await;

    let (one, two) = (json!({ "name": ["One"] }), json!({ "name": ["Two"] }));
    let found = search(json!({ "fields": ["by", "each"], "sort": ["n"] })).await;
    let expected = json!([["1", { "by": [one], "each": [one, two] }], ["2", { "by": [two] }], ["3", null]]);
    assert_eq!(shown(&found, "/fields"), expected);
    let fields = json!({ "fields": ["by", "each", "a.m"] });
    let found = search(json!({ "query": nested("a", json!({ "term": { "a.m": "m2" } }), fields) })).await;
    assert_eq!(inner(&found, 0, "/fields"), json!([[1, { "a": [{ "m": ["m2"] }] }]]));
    let found =
        search(json!({ "query": { "match": { "all": "wine" } }, "highlight": { "fields": { "all": {} } } }));
    assert_eq!(shown(&found.await, "/highlight"), json!([["1", { "all": ["red <em>wine</em>"] }]]));

    // Each is asked for all values that the source has in it.
    for (field, documents, objects) in [
        ("a.s", json!([1, 2, 3]), json!([[0, [1, 3]], [1, [2]]])),
        ("a.t", json!(["red wine", "white"]), json!([[0, ["red wine"]], [1, ["white"]]])),
        ("a.sum", json!(["deep", "red wine", "white"]), json!([[0, ["red wine"]], [1, ["deep", "white"]]])),
        ("a.m", Value::Null, json!([[0, ["m1"]], [1, ["m2"]]])),
        ("r", json!(["root"]), json!([[0, null], [1, null]])),
    ] {
        let script = format!("def all = []; for (def v : field('{field}')) {{ all.add(v) }} return all");
        let scripted = json!({ "script_fields": { "v": { "script": script } } });
        let mut body = scripted.clone();
        body["query"] = nested("a", json!({ "match_all": {} }), scripted);
        body["sort"] = json!(["n"]);
        let found = search(body).await;
        assert_eq!(shown(&found, "/fields/v")[0][1], documents, "{field}");
        assert_eq!(inner(&found, 0, "/fields/v"), objects, "{field}");
    }
    // Where there is no object, the greatest number there is counts.
    let sort = json!({ "type": "number", "order": "desc", "nested": { "path": "a" }, "script": "field('a.s').get(0)" });
    let found = search(json!({ "sort": [{ "_script": sort }] })).await;
    assert_eq!(shown(&found, "/sort"), json!([["3", [f64::MAX]], ["1", [2.0]], ["2", [0.0]]]));
}
