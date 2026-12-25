//! How many vectors there are, as statistics tell.

use serde_json::{Value, json};

use super::Api;

/// The dense vectors that can be searched for with their bytes, and the
/// sparse ones.
async fn counted(api: &Api) -> (u64, u64, u64) {
    let stats = api.ok("GET", "/i/_stats/dense_vector,sparse_vector", Value::Null).await;
    let stats = &stats["indices"]["i"]["primaries"];
    let (dense, sparse) = (&stats["dense_vector"], &stats["sparse_vector"]);
    let bytes = dense["off_heap"]["total_vec_size_bytes"].as_u64().unwrap();
    (dense["value_count"].as_u64().unwrap(), bytes, sparse["value_count"].as_u64().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn vectors_are_counted_by_document() {
    let api = Api::new();
    let mapping = json!({ "mappings": { "properties": {
        "f": { "type": "dense_vector", "dims": 3 },
        "o": { "properties": { "b": { "type": "dense_vector", "dims": 3, "element_type": "byte" } } },
        "x": { "type": "dense_vector", "dims": 3, "index": false },
        "s": { "type": "sparse_vector" },
        "r": { "type": "rank_feature" },
    } } });
    api.ok("PUT", "/i", mapping).await;
    assert_eq!(counted(&api).await, (0, 0, 0));
    let whole =
        json!({ "f": [1, 2, 3], "o": { "b": [1, 2, 3] }, "x": [1, 2, 3], "s": { "a": 1, "b": 2 }, "r": 5 });
    let documents = [
        whole.clone(),
        whole.clone(),
        json!({ "x": [1, 2, 3], "r": 1 }),
        json!({ "s": { "a": 1 }, "f": null }),
        json!({ "s": [], "o": {} }),
    ];
    let line = |(id, document)| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{document}\n");
    let lines: String = (1..).zip(documents).map(line).collect();
    let written = api.ok("POST", "/i/_bulk?refresh=true", Value::String(lines)).await;
    assert_eq!(written["errors"], false, "{written}");
    assert_eq!(counted(&api).await, (4, 2 * 12 + 2 * 3, 3));
    // What is deleted counts until it is gone.
    api.ok("DELETE", "/i/_doc/2?refresh=true", Value::Null).await;
    assert_eq!(counted(&api).await, (4, 30, 3));
    api.ok("POST", "/i/_forcemerge?max_num_segments=1", Value::Null).await;
    assert_eq!(counted(&api).await, (2, 15, 2));

    let cluster = api.ok("GET", "/_cluster/stats", Value::Null).await;
    assert_eq!(cluster["indices"]["dense_vector"], json!({ "value_count": 2 }));
    assert_eq!(cluster["indices"]["sparse_vector"], json!({ "value_count": 2 }));
    let listed = api.ok("GET", "/_cat/indices?h=dvc,svc&format=json", Value::Null).await;
    assert_eq!(listed, json!([{ "dvc": "2", "svc": "2" }]));
    let of_nodes = api.ok("GET", "/_cat/nodes?h=*&format=json", Value::Null).await;
    let node = of_nodes[0].as_object().unwrap();
    assert!(node.contains_key("bulk.avg_size_in_bytes") && !node.contains_key("dense_vector.value_count"));
}

/// Each object may have one, however deep it is.
#[tokio::test(flavor = "multi_thread")]
async fn vectors_in_nested_objects_are_counted_one_by_one() {
    let api = Api::new();
    let sparse = json!({ "type": "sparse_vector" });
    let inner = json!({ "type": "nested", "properties": { "s": sparse } });
    let outer = json!({ "type": "nested", "properties": { "s": sparse, "y": inner } });
    let fields = json!({ "s": sparse, "x": outer, "xs": sparse });
    api.ok("PUT", "/i", json!({ "mappings": { "properties": fields } })).await;
    let count = async || counted(&api).await.2;
    let has = json!({ "s": { "a": 1 } });
    let deep = json!([{ "y": [has, has] }, { "y": [has, {}], "s": { "b": 1 } }]);
    let documents = [
        (1, has.clone()),
        (2, json!({ "x": [has, has, {}], "xs": { "a": 1 } })),
        (3, json!({ "x": deep, "s": { "a": 2 } })),
    ];
    let line = |(id, document)| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{document}\n");
    let lines: String = documents.into_iter().map(line).collect();
    api.ok("POST", "/i/_bulk?refresh=true", Value::String(lines)).await;
    assert_eq!(count().await, 1 + 3 + 5);
    // What is replaced counts until it is gone.
    api.ok("PUT", "/i/_doc/2?refresh=true", json!({ "x": has })).await;
    assert_eq!(count().await, 10);
    api.ok("POST", "/i/_forcemerge?max_num_segments=1", Value::Null).await;
    assert_eq!(count().await, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn dense_vectors_in_nested_objects_are_counted_once() {
    let api = Api::new();
    let floats = json!({ "type": "dense_vector", "dims": 3 });
    let bytes = json!({ "type": "dense_vector", "dims": 4, "element_type": "byte" });
    let unused = json!({ "type": "dense_vector", "dims": 3, "index": false });
    let inner = json!({ "type": "nested", "properties": { "b": bytes, "u": unused } });
    let outer = json!({ "type": "nested", "properties": { "v": floats, "p": inner } });
    api.ok("PUT", "/i", json!({ "mappings": { "properties": { "v": floats, "o": outer } } })).await;
    let count = async || {
        let (vectors, bytes, _) = counted(&api).await;
        (vectors, bytes)
    };
    let deep = json!([{ "b": [1, 2, 3, 4] }, { "b": [1, 2, 3, 4], "u": [1, 1, 1] }]);
    let documents = [
        json!({ "v": [1, 2, 3] }),
        json!({ "o": [{ "v": [1, 2, 3] }, { "v": [3, 2, 1] }, {}] }),
        json!({ "v": [1, 1, 1], "o": [{ "p": deep }, { "v": [0, 0, 1], "p": { "b": [1, 1, 1, 1] } }] }),
    ];
    let line = |(id, document)| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{document}\n");
    let lines: String = (1..).zip(documents).map(line).collect();
    api.ok("POST", "/i/_bulk?refresh=true", Value::String(lines)).await;
    assert_eq!(count().await, (5 + 3, 5 * 12 + 3 * 4));
    api.ok("PUT", "/i/_doc/2?refresh=true", json!({ "o": { "v": [1, 2, 3] } })).await;
    assert_eq!(count().await, (9, 6 * 12 + 3 * 4));
    for _ in 0..2 {
        api.ok("POST", "/i/_forcemerge?max_num_segments=1", Value::Null).await;
        assert_eq!(count().await, (4 + 3, 4 * 12 + 3 * 4));
    }
}
