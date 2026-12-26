//! Vectors in indexes that keep their source without them.

use serde_json::{Value, json};

use super::{Api, hits};

fn index(source: Value, settings: Value) -> Value {
    json!({ "settings": settings, "mappings": { "_source": source, "properties": {
        "n": { "type": "integer" },
        "v": { "type": "dense_vector", "dims": 2, "similarity": "l2_norm" },
        "s": { "type": "sparse_vector" },
        "o": { "properties": {
            "c": { "type": "dense_vector", "dims": 3, "similarity": "cosine" },
            "b": { "type": "dense_vector", "dims": 2, "element_type": "byte", "index": false },
            "t": { "type": "keyword" },
        } },
    } } })
}

fn document(id: u32) -> Value {
    json!({
        "n": 1, "v": [id, 0.7], "s": { "a": 1.2345, "b": id },
        "o": { "c": [0.1, 0.2, id], "b": [1, -2], "t": "z" },
    })
}

/// Which documents still have what, by field.
async fn found(api: &Api, index: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    for query in [
        json!({ "knn": { "field": "v", "query_vector": [1, 1], "k": 9 } }),
        json!({ "knn": { "field": "o.c", "query_vector": [1, 1, 1], "k": 9 } }),
        json!({ "exists": { "field": "o.b" } }),
        json!({ "sparse_vector": { "field": "s", "query_vector": { "a": 1 } } }),
    ] {
        let search = json!({ "query": query, "sort": "n" });
        let answer = api.ok("POST", &format!("/{index}/_search"), search).await;
        let mut ids: Vec<String> = hits(&answer).into_iter().map(|(id, _)| id).collect();
        ids.sort();
        all.push(ids);
    }
    all
}

/// Whatever writes a document again writes its vectors with it, though the
/// source does not have them.
#[tokio::test(flavor = "multi_thread")]
async fn documents_written_again_keep_their_vectors() {
    let api = Api::new();
    for (name, source) in [
        ("without", json!({ "excludes": ["v", "s", "o.c", "o.b"] })),
        ("with", json!({ "includes": ["n", "o.t"] })),
        ("nothing", json!({ "includes": ["n"], "excludes": ["o"] })),
    ] {
        api.ok("PUT", &format!("/{name}"), index(source, json!({}))).await;
        for id in 1..=5 {
            api.ok("PUT", &format!("/{name}/_doc/{id}"), document(id)).await;
        }
        api.ok("PUT", &format!("/{name}/_doc/none"), json!({ "n": 1 })).await;
        api.ok("DELETE", &format!("/{name}/_doc/5"), Value::Null).await;

        api.ok("POST", &format!("/{name}/_update/1"), json!({ "doc": { "n": 2 } })).await;
        let script = "ctx._source.n = (int) ctx._source.v[0]; ctx._source.v[1] = 0.25";
        api.ok("POST", &format!("/{name}/_update/2"), json!({ "script": script })).await;
        // One that is there, and one that comes with the same request.
        let steps = [
            json!({ "update": { "_id": "3" } }),
            json!({ "doc": { "n": 5 } }),
            json!({ "index": { "_id": "6" } }),
            document(6),
            json!({ "update": { "_id": "6" } }),
            json!({ "doc": { "n": 6 } }),
            json!({ "update": { "_id": "6" } }),
            json!({ "script": "ctx._source.n += 1" }),
        ];
        let lines: String = steps.iter().map(|step| format!("{step}\n")).collect();
        let answer = api.ok("POST", &format!("/{name}/_bulk"), Value::String(lines)).await;
        assert_eq!(answer["errors"], false, "{answer}");
        let all: Vec<String> = ["1", "2", "3", "4", "6"].map(String::from).into();
        assert_eq!(found(&api, name).await, vec![all.clone(); 4], "{name}");

        let more = json!({ "script": "ctx._source.n += 10", "query": { "match_all": {} } });
        let answer = api.ok("POST", &format!("/{name}/_update_by_query"), more).await;
        assert_eq!(answer["updated"], 6, "{answer}");
        assert_eq!(found(&api, name).await, vec![all.clone(); 4], "{name}");

        let copy = format!("{name}-copy");
        api.ok("PUT", &format!("/{copy}"), index(json!({}), json!({}))).await;
        let request = json!({ "source": { "index": name }, "dest": { "index": copy } });
        api.ok("POST", "/_reindex", request).await;
        assert_eq!(found(&api, &copy).await, vec![all; 4], "{name}");
        api.ok("POST", &format!("/{name}/_forcemerge?max_num_segments=1"), Value::Null).await;

        // Weights keep eight digits after the first, and what a cosine is
        // taken of is kept as a direction and a length.
        for (index, id, n, v) in [(name, 2, 12, json!([2.0, 0.25])), (&copy, 2, 12, json!([2.0, 0.25]))] {
            let path = format!("/{index}/_search");
            let whole =
                json!({ "query": { "ids": { "values": [id] } }, "_source": { "exclude_vectors": false } });
            let answer = api.ok("POST", &path, whole).await;
            let source = &answer["hits"]["hits"][0]["_source"];
            let object = source.get("o").unwrap_or(&Value::Null);
            let inside = |key: &str| object.get(key).unwrap_or(&source[format!("o.{key}")]).clone();
            assert_eq!((&source["n"], &source["v"]), (&json!(n), &v), "{source}");
            assert_eq!(source["s"], json!({ "a": 1.234375, "b": 2.0 }), "{source}");
            assert_eq!(inside("b"), json!([1, -2]), "{source}");
            let cosine: Vec<f64> = serde_json::from_value(inside("c")).unwrap();
            assert!(cosine.iter().zip([0.1, 0.2, 2.0]).all(|(a, b)| (a - b).abs() < 1e-6), "{source}");
        }
    }
}

/// They are shown to whoever asks for them, and to nobody else.
#[tokio::test(flavor = "multi_thread")]
async fn vectors_that_are_left_out_are_there_for_the_asking() {
    let api = Api::new();
    let source = json!({ "excludes": ["v", "s", "*.c", "*.b"] });
    api.ok("PUT", "/i", index(source, json!({}))).await;
    api.ok("PUT", "/i/_doc/1", document(1)).await;
    let (v, s) = (json!([1.0, 0.7]), json!({ "a": 1.234375, "b": 1.0 }));

    let read = async |options: &str| {
        api.ok("GET", &format!("/i/_doc/1{options}"), Value::Null).await["_source"].clone()
    };
    assert_eq!(read("").await, json!({ "n": 1, "o": { "t": "z" } }));
    assert_eq!(read("?_source=v,s").await, json!({ "v": v, "s": s }));
    assert_eq!(read("?_source=n").await, json!({ "n": 1 }));
    // Where a pattern finds one, its star reaches into objects.
    assert_eq!(read("?_source=o*b").await, json!({ "o": { "b": [1, -2] } }));
    assert_eq!(read("?_source=o*t").await, json!({}));
    let all = read("?_source_exclude_vectors=false").await;
    assert_eq!((&all["v"], &all["s"], &all["o"]["b"]), (&v, &s, &json!([1, -2])));

    let script = json!({ "script": "params._source.v[1] + params._source.s.b" });
    let search = json!({ "_source": false, "fields": ["v", "s"], "script_fields": { "x": script } });
    let answer = api.ok("POST", "/i/_search", search).await;
    let hit = &answer["hits"]["hits"][0];
    assert_eq!(hit["_source"], Value::Null);
    assert_eq!((&hit["fields"]["v"], &hit["fields"]["s"]), (&v, &json!([s])));
    let sum = hit["fields"]["x"][0].as_f64().unwrap();
    assert!((sum - 1.7).abs() < 1e-6, "{sum}");

    // An index that returns what was written has lost what it leaves out.
    let settings = json!({ "index.mapping.exclude_source_vectors": false });
    api.ok("PUT", "/lost", index(json!({ "excludes": ["v", "s"] }), settings)).await;
    api.ok("PUT", "/lost/_doc/1", document(1)).await;
    let all = |source: Value| (source["v"].clone(), source["s"].clone(), source["o"]["b"].clone());
    let shown = api.ok("GET", "/lost/_doc/1", Value::Null).await["_source"].clone();
    assert_eq!(all(shown), (Value::Null, Value::Null, json!([1, -2])));
}
