//! Vectors to look for that are taken from documents.

use serde_json::{Value, json};

use super::{Api, hits};

fn index(source: Value) -> Value {
    json!({ "mappings": { "_source": source, "properties": {
        "n": { "type": "integer" },
        "t": { "type": "text" },
        "v": { "type": "dense_vector", "dims": 2, "similarity": "l2_norm" },
        "o": { "properties": { "b": { "type": "dense_vector", "dims": 2, "element_type": "byte" } } },
        "c": { "type": "dense_vector", "dims": 2, "element_type": "bfloat16", "index": false },
    } } })
}

fn clause(index: &str, id: &str, path: &str) -> Value {
    let lookup = json!({ "lookup": { "index": index, "id": id, "path": path } });
    json!({ "knn": { "field": "v", "query_vector_builder": lookup, "k": 1, "num_candidates": 9 } })
}

async fn fill(api: &Api, name: &str, source: Value) {
    api.ok("PUT", &format!("/{name}"), index(source)).await;
    for id in 1..=3 {
        let near = json!([id * 10, 1]);
        let document = json!({ "n": id, "t": "x", "v": near, "o": { "b": near }, "c": near });
        api.ok("PUT", &format!("/{name}/_doc/{id}"), document).await;
    }
    api.ok("PUT", &format!("/{name}/_doc/none"), json!({ "n": 9 })).await;
}

/// The status, and the reason of the error if it is one.
async fn refused(api: &Api, path: &str, body: Value) -> (u16, String) {
    let (status, answer) = api.call("POST", path, body).await;
    (status, answer["error"]["root_cause"][0]["reason"].as_str().unwrap_or_default().to_string())
}

/// A vector can be looked up by whatever the source has of it.
#[tokio::test(flavor = "multi_thread")]
async fn vectors_are_looked_up_where_they_are_stored() {
    let api = Api::new();
    let sources = [
        ("whole", json!({})),
        ("without", json!({ "excludes": ["v", "o", "c", "n"] })),
        ("nothing", json!({ "enabled": false })),
    ];
    for (name, source) in sources {
        fill(&api, name, source).await;
        for path in ["v", "o.b", "c"] {
            let near = clause(name, "2", path);
            for body in [near.clone(), json!({ "query": near })] {
                let found = api.found(&format!("/{name}"), &body).await;
                assert_eq!(found, [("2".into(), 1.0)], "{name}: {body}");
            }
        }
        let search = format!("/{name}/_search");
        for (id, path, status, why) in [
            ("7", "v", 404, format!("Document with id [7] not found in index [{name}]")),
            ("none", "v", 404, "Field [v] not found in document with id [none]".into()),
            ("1", "o", 404, "Field [o] not found in document with id [1]".into()),
            ("1", "v*", 404, "Field [v*] not found in document with id [1]".into()),
            (
                "1",
                "n",
                400,
                "Field [n] in document with id [1] is of unsupported type [java.lang.Long]".into(),
            ),
            ("1", "t", 400, "Fielddata is disabled on [t]".into()),
        ] {
            let answer = refused(&api, &search, clause(name, id, path)).await;
            assert!(answer.0 == status && answer.1.starts_with(&why), "{id} {path}: {answer:?}");
        }
    }
    let answer = refused(&api, "/whole/_search", clause("gone", "1", "v")).await;
    assert_eq!(answer, (404, "no such index [gone]".into()));
}

/// Who may only see some documents gets no vector of the others.
#[tokio::test(flavor = "multi_thread")]
async fn an_alias_hides_what_its_filter_hides() {
    let api = Api::new();
    fill(&api, "a", json!({})).await;
    let alias = json!({ "index": "a", "alias": "low", "filter": { "range": { "n": { "lt": 3 } } } });
    api.ok("POST", "/_aliases", json!({ "actions": [{ "add": alias }] })).await;

    assert_eq!(api.found("/a", &clause("low", "2", "v")).await, [("2".into(), 1.0)]);
    assert_eq!(api.found("/a", &clause("a", "3", "v")).await, [("3".into(), 1.0)]);
    for path in ["/a/_search", "/low/_search"] {
        let answer = refused(&api, path, clause("low", "3", "v")).await;
        let why = "Document with id [3] not found in index [low] for lookup query vector builder.";
        assert_eq!(answer, (404, why.into()), "{path}");
    }
}

/// Where a name stands for several indexes, the first that has the document
/// counts, whatever it has of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_may_stand_for_several_indexes() {
    let api = Api::new();
    for name in ["a", "b", "c"] {
        api.ok("PUT", &format!("/{name}"), index(json!({ "excludes": ["v"] }))).await;
    }
    api.ok("PUT", "/d", json!({})).await;
    for (path, document) in [
        ("a/_doc/both", json!({ "v": [1, 1] })),
        ("b/_doc/both", json!({ "v": [5, 5] })),
        ("b/_doc/b", json!({ "v": [5, 5] })),
        ("a/_doc/half", json!({ "n": 1 })),
        ("b/_doc/half", json!({ "v": [5, 5] })),
        ("c/_doc/1", json!({ "v": [1, 1] })),
        ("c/_doc/5", json!({ "v": [5, 5] })),
        ("d/_doc/d", json!({ "n": 1 })),
    ] {
        api.ok("PUT", &format!("/{path}?refresh=true"), document).await;
    }
    let add = |index: &str, alias: &str| json!({ "add": { "index": index, "alias": alias } });
    let hides = json!({ "add": { "index": "a", "alias": "hides", "filter": { "term": { "n": 7 } } } });
    let actions = json!([add("a", "two"), add("b", "two"), hides, add("b", "hides")]);
    api.ok("POST", "/_aliases", json!({ "actions": actions })).await;

    for (name, id, nearest) in
        [("two", "b", "5"), ("two", "both", "1"), ("*", "b", "5"), ("*", "both", "1"), ("hides", "both", "5")]
    {
        let near = clause(name, id, "v");
        for body in [near.clone(), json!({ "query": near })] {
            assert_eq!(api.found("/c", &body).await, [(nearest.into(), 1.0)], "{name} {id}");
        }
    }
    let of = "for lookup query vector builder.";
    for (name, id, why) in [
        ("two", "half", format!("Field [v] not found in document with id [half] {of}")),
        ("*", "d", format!("Field [v] not found in document with id [d] {of}")),
        ("two", "d", format!("Document with id [d] not found in index [two] {of}")),
        ("e*", "b", format!("Document with id [b] not found in index [e*] {of}")),
        ("a,b", "b", "no such index [a,b]".into()),
        ("gone", "b", "no such index [gone]".into()),
    ] {
        // The options are about the names in the path.
        for path in ["/c/_search", "/c/_search?ignore_unavailable=true", "/c/_search?allow_no_indices=false"]
        {
            assert_eq!(refused(&api, path, clause(name, id, "v")).await, (404, why.clone()), "{path}");
        }
    }
    let (status, why) = refused(&api, "/c/_search", clause("", "b", "v")).await;
    assert!(status == 400 && why.contains("cannot be empty"), "{why}");
}

/// Queries are sound with a vector that is still to be looked up, wherever
/// they are only looked at first.
#[tokio::test(flavor = "multi_thread")]
async fn queries_with_a_lookup_can_be_validated() {
    let api = Api::new();
    fill(&api, "a", json!({ "excludes": ["v"] })).await;
    let validate = async |query: Value| {
        api.call("POST", "/a/_validate/query?explain=true", json!({ "query": query })).await
    };
    for query in [clause("a", "1", "v"), json!({ "bool": { "must": [clause("a", "1", "v")] } })] {
        let (status, answer) = validate(query).await;
        assert_eq!((status, &answer["valid"]), (200, &json!(true)), "{answer}");
        assert!(answer["explanations"][0]["explanation"].is_string(), "{answer}");
    }
    let (status, answer) = validate(clause("a", "7", "v")).await;
    let why = "Document with id [7] not found in index [a] for lookup query vector builder.";
    let explanations = json!([{ "valid": false, "error": why }]);
    assert_eq!((status, &answer["valid"], &answer["explanations"]), (200, &json!(false), &explanations));
    assert_eq!(validate(clause("gone", "1", "v")).await.0, 404);

    let background = "/a/_delete_by_query?wait_for_completion=false";
    let (status, answer) = api.call("POST", background, json!({ "query": clause("a", "2", "v") })).await;
    assert_eq!(status, 200, "{answer}");
    let task = format!("/_tasks/{}?wait_for_completion=true", answer["task"].as_str().unwrap());
    assert_eq!(api.ok("GET", &task, Value::Null).await["response"]["deleted"], 1);
    api.ok("POST", "/a/_refresh", Value::Null).await;
    let left = api.ok("POST", "/a/_search", json!({ "sort": "n" })).await;
    assert_eq!(hits(&left).into_iter().map(|(id, _)| id).collect::<Vec<_>>(), ["1", "3", "none"]);
}
