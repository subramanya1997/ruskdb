//! What is shown of nested objects: their sources, the names of the clauses
//! that they match, and their words.

use serde_json::{Value, json};

use super::Api;
use super::names::{index, nested, refused};

fn inner_hits(answer: &Value) -> &Vec<Value> {
    answer["hits"]["hits"][0]["inner_hits"]["o"]["hits"]["hits"].as_array().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn sources_of_objects_are_picked_by_whole_names() {
    let api = Api::new();
    let within = json!({ "k": { "type": "keyword" }, "p": { "properties": { "k": { "type": "keyword" } } } });
    let mapping =
        json!({ "dynamic": false, "properties": { "o": { "type": "nested", "properties": within } } });
    let sub = json!({ "k": "q", "deep": { "k": 3 } });
    let object = json!({ "k": "a", "price_net": 1, "price_gross": 2, "sub": sub });
    index(&api, "i", mapping, json!([{ "o": [object] }])).await;
    let every_k = json!({ "k": "a", "sub": sub });
    for (pattern, expected) in [
        ("*_net", json!({ "price_net": 1 })),
        ("*k", every_k.clone()),
        ("*.k", every_k.clone()),
        ("o.*k", every_k),
        ("*price*", json!({ "price_net": 1, "price_gross": 2 })),
        ("*sub*", json!({ "sub": sub })),
        ("o.sub", json!({ "sub": sub })),
        ("pr*ss", json!({})),
    ] {
        let query = nested("o", json!({ "match_all": {} }), json!({ "_source": [pattern] }));
        let found = api.ok("POST", "/i/_search", json!({ "query": query })).await;
        assert_eq!(inner_hits(&found)[0]["_source"], expected, "{pattern}");
        // The names in documents are taken one by one.
        let whole = api.ok("POST", "/i/_search", json!({ "_source": ["*k", "*_net"] })).await;
        assert_eq!(whole["hits"]["hits"][0]["_source"], json!({}));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_keep_numbers_of_any_length() {
    let api = Api::new();
    let nested_objects = json!({ "type": "nested", "dynamic": false });
    index(&api, "i", json!({ "properties": { "o": nested_objects } }), json!([])).await;
    let (large, low) = ("123456789012345678901234567890", "-18446744073709551616");
    let object = format!(r#"{{"big":{large},"in":[{{"n":{low}}},1.5],"t":"{large} \"{low}\""}}"#);
    let written =
        api.text("PUT", "/i/_doc/1?refresh=true", format!(r#"{{"o":[{{"t":"x"}},{object}]}}"#)).await;
    assert_eq!(written.0, 201, "{}", written.1);
    for (chosen, shown) in [
        (Value::Null, object.clone()),
        (json!({ "excludes": ["o.t"] }), format!(r#"{{"big":{large},"in":[{{"n":{low}}},1.5]}}"#)),
        (json!(["*n"]), format!(r#"{{"in":[{{"n":{low}}}]}}"#)),
    ] {
        let mut hits = json!({ "size": 5 });
        if !chosen.is_null() {
            hits["_source"] = chosen;
        }
        let top = json!({ "o": { "nested": { "path": "o" }, "aggs": { "t": { "top_hits": hits } } } });
        let query = nested("o", json!({ "match_all": {} }), hits);
        let body = json!({ "_source": false, "query": query, "aggs": top });
        let (_, answer) = api.text("POST", "/i/_search", body.to_string()).await;
        assert_eq!(answer.matches(&format!(r#""_source":{shown}"#)).count(), 2, "{shown} in {answer}");
    }
}

async fn animals() -> Api {
    let api = Api::new();
    let (word, text) = (json!({ "type": "keyword" }), json!({ "type": "text" }));
    let object = json!({ "k": word, "n": { "type": "long" }, "t": text });
    let mapping =
        json!({ "properties": { "k": word, "t": text, "o": { "type": "nested", "properties": object } } });
    let docs = json!([
        { "k": "a", "t": "red sky",
          "o": [{ "k": "x", "n": 1, "t": "red fox" }, { "k": "y", "n": 2, "t": "blue" }] },
        { "k": "b", "o": [{ "k": "x", "n": 3, "t": "red dog" }] },
        { "k": "c" },
    ]);
    index(&api, "i", mapping, docs).await;
    api
}

/// A clause with a name is tried on whatever is shown: on the document or on
/// one of its objects.
#[tokio::test(flavor = "multi_thread")]
async fn names_are_those_of_all_clauses_that_match() {
    let api = animals().await;
    let each = json!({ "bool": { "should": [
        { "match": { "o.t": { "query": "red", "_name": "red" } } },
        { "match_all": { "_name": "any" } },
        { "bool": { "_name": "not", "must_not": [{ "term": { "o.k": "y" } }] } },
    ] } });
    let mut objects = nested("o", each, json!({ "sort": ["o.n"] }));
    objects["nested"]["_name"] = json!("outer");
    let query = json!({ "bool": {
        "must": [{ "term": { "k": { "value": "a", "_name": "root" } } }, objects],
        "should": [{ "match_all": { "_name": "every" } }],
    } });
    let hits = json!({ "sort": ["o.n"], "highlight": { "fields": { "o.t": {} } } });
    let top = json!({ "o": { "nested": { "path": "o" }, "aggs": { "t": { "top_hits": hits } } } });
    let body = json!({ "query": query, "aggs": top });
    let names = |hit: &Value| {
        let named = &hit["matched_queries"];
        let mut names: Vec<String> = match named.as_object() {
            Some(scores) => {
                scores.iter().map(|(name, score)| format!("{name}:{:.1}", score.as_f64().unwrap())).collect()
            }
            None => named.as_array().unwrap().iter().map(|name| name.as_str().unwrap().into()).collect(),
        };
        names.sort();
        names.join(" ")
    };
    let look = async |path: &str| {
        let answer = api.ok("POST", path, body.clone()).await;
        let top = answer["aggregations"]["o"]["t"]["hits"]["hits"].as_array().unwrap();
        assert_eq!(top[0]["highlight"], json!({ "o.t": ["<em>red</em> fox"] }));
        assert_eq!(top[1].get("highlight"), None);
        let shown = |hits: &[Value]| hits.iter().map(names).collect::<Vec<_>>();
        (names(&answer["hits"]["hits"][0]), shown(inner_hits(&answer)), shown(top))
    };
    let (document, inner, top) = look("/i/_search").await;
    assert_eq!(document, "any every not outer root");
    assert_eq!(inner, ["any not red", "any"]);
    assert_eq!(top, ["any every not red", "any every"]);
    let (document, inner, top) = look("/i/_search?include_named_queries_score=true").await;
    assert_eq!(document, "any:1.0 every:1.0 not:0.0 outer:1.2 root:1.0");
    assert_eq!(inner, ["any:1.0 not:0.0 red:0.4", "any:1.0"]);
    assert_eq!(top, ["any:1.0 every:1.0 not:0.0 red:0.4", "any:1.0 every:1.0"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn clauses_that_only_exclude_or_weigh_show_no_objects() {
    let api = animals().await;
    let objects = |k: &str| nested("o", json!({ "term": { "o.k": k } }), json!({}));
    let weighed = |of: Value| json!({ "filter": of, "weight": 2 });
    let functions = json!([weighed(objects("y")), weighed(objects("x"))]);
    for (query, expected) in [
        (json!({ "bool": { "must": [objects("x")], "must_not": [objects("y")] } }), json!([["b", 1]])),
        (json!({ "bool": { "must_not": [objects("x"), objects("y")] } }), json!([["c", null]])),
        (
            json!({ "function_score": { "query": objects("x"), "functions": functions } }),
            json!([["a", 1], ["b", 1]]),
        ),
        (
            json!({ "function_score": { "functions": functions } }),
            json!([["a", null], ["b", null], ["c", null]]),
        ),
    ] {
        let found = api.ok("POST", "/i/_search", json!({ "query": query, "sort": ["k"] })).await;
        let hits = found["hits"]["hits"].as_array().unwrap().iter();
        let shown =
            hits.map(|hit| json!([hit["_source"]["k"], hit.pointer("/inner_hits/o/hits/total/value")]));
        assert_eq!(shown.collect::<Value>(), expected, "{query}");
    }
    let both = json!({ "bool": { "must": [objects("x")], "filter": [objects("y")] } });
    let twice = "[inner_hits] already contains an entry for key [o]".to_string();
    assert_eq!(refused(&api, json!({ "query": both })).await, (400, twice));
}
