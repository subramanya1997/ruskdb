//! Indexes made for vectors. The answers are those of Elasticsearch 9.6.

use serde_json::{Value, json};

use super::Api;

fn made_for_vectors(more: Value, mappings: Value) -> Value {
    let mut settings = json!({ "index.mode": "vectordb_document" });
    settings.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    json!({ "settings": settings, "mappings": mappings })
}

/// What the numbers of a field are stored as.
async fn element(api: &Api, index: &str, field: &str) -> Value {
    let mapping = api.ok("GET", &format!("/{index}/_mapping"), Value::Null).await;
    mapping[index]["mappings"]["properties"][field]["element_type"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn numbers_take_half_the_room_unless_told_otherwise() {
    let api = Api::new();
    let vector = json!({ "type": "dense_vector", "dims": 4 });
    let float = json!({ "type": "dense_vector", "dims": 4, "element_type": "float" });
    let mappings = json!({
        "dynamic_templates": [
            { "f": { "match": "f_*", "mapping": { "type": "dense_vector", "element_type": "float" } } },
            { "v": { "match": "v_*", "mapping": { "type": "dense_vector" } } }
        ],
        "properties": { "a": vector, "b": float }
    });
    api.ok("PUT", "/i", made_for_vectors(json!({}), mappings.clone())).await;
    api.ok("PUT", "/plain", json!({ "mappings": mappings })).await;
    let document = json!({
        "a": [1, 2, 3, 4], "b": [1.1, 2, 3, 4], "v_x": [1.5, 2], "f_x": [1.5, 2], "long": vec![0.25; 128]
    });
    for index in ["i", "plain"] {
        api.ok("PUT", &format!("/{index}/_doc/1?refresh"), document.clone()).await;
        let more = json!({ "properties": { "c": vector, "d": float, "a": vector, "b": float } });
        api.ok("PUT", &format!("/{index}/_mapping"), more).await;
    }
    for name in ["a", "c", "v_x", "long"] {
        assert_eq!(element(&api, "i", name).await, "bfloat16", "{name}");
        assert_eq!(element(&api, "plain", name).await, Value::Null, "{name}");
    }
    for name in ["b", "d", "f_x"] {
        assert_eq!(element(&api, "i", name).await, "float", "{name}");
        assert_eq!(element(&api, "plain", name).await, Value::Null, "{name}");
    }
    let (status, answer) = api.call("PUT", "/i/_mapping", json!({ "properties": { "a": float } })).await;
    let reason = answer["error"]["reason"].as_str().unwrap();
    assert!(status == 400 && reason.contains("[element_type] from [bfloat16] to [float]"), "{answer}");

    let search = json!({ "query": { "term": { "_index_mode": "vectordb_document" } }, "fields": ["b"] });
    let answer = api.ok("POST", "/_all/_search", search).await;
    assert_eq!(answer["hits"]["total"]["value"], 1);
    assert_eq!(answer["hits"]["hits"][0]["fields"]["b"], json!([1.1, 2.0, 3.0, 4.0]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_for_vectors_leaves_them_out_of_the_source_it_stores() {
    let api = Api::new();
    let mappings = json!({ "properties": { "v": { "type": "dense_vector", "dims": 2 } } });
    let synthetic = json!({ "index.mapping.source.mode": "synthetic" });
    api.ok("PUT", "/i", made_for_vectors(synthetic, mappings.clone())).await;
    let settings = api.ok("GET", "/i/_settings", Value::Null).await["i"]["settings"]["index"].clone();
    assert_eq!(settings["mode"], "vectordb_document");
    assert_eq!(
        settings["mapping"],
        json!({ "exclude_source_vectors": "true", "source": { "mode": "STORED" } })
    );
    // Nothing has to have a time, and lists stay in order.
    let mapping = api.ok("GET", "/i/_mapping", Value::Null).await["i"]["mappings"].clone();
    assert!(
        mapping.get("_data_stream_timestamp").is_none() && mapping["properties"].get("@timestamp").is_none()
    );
    api.ok("PUT", "/i/_doc/1?refresh", json!({ "n": [3, 1], "v": [1, 2] })).await;
    assert_eq!(api.ok("GET", "/i/_doc/1", Value::Null).await["_source"], json!({ "n": [3, 1] }));

    let wrong = json!({ "index.mapping.exclude_source_vectors": false });
    let (status, answer) = api.call("PUT", "/j", made_for_vectors(wrong, mappings)).await;
    assert_eq!((status, &answer["error"]["type"]), (400, &json!("illegal_argument_exception")), "{answer}");
}
