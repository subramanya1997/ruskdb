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
