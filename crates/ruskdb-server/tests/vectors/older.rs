//! `_knn_search`, which clients of version 8 may still use.

use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::Api;

const VERSION_8: &str = "application/vnd.elasticsearch+json;compatible-with=8";

/// The status, the answer, and whether there was a warning.
async fn ask(api: &Api, accept: &str, body: Value) -> (u16, Value, bool) {
    let request = Request::post("/i/_knn_search").header(header::ACCEPT, accept);
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = api.router.clone().oneshot(request).await.unwrap();
    let (status, warned) = (response.status().as_u16(), response.headers().contains_key(header::WARNING));
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), warned)
}

#[tokio::test(flavor = "multi_thread")]
async fn clients_of_version_8_search_as_they_did() {
    let api = Api::new();
    let vector = json!({ "type": "dense_vector", "dims": 2, "similarity": "l2_norm" });
    let mapping = json!({ "mappings": { "properties": { "v": vector, "n": { "type": "integer" } } } });
    api.ok("PUT", "/i", mapping).await;
    for n in 0..9 {
        api.ok("PUT", &format!("/i/_doc/{n}?refresh=true"), json!({ "v": [n, 1], "n": n })).await;
    }
    let section = json!({ "field": "v", "query_vector": [2, 1], "k": 1, "num_candidates": 5 });
    let body = json!({ "knn": section, "fields": ["n"], "_source": false });
    assert_eq!(ask(&api, "application/json", body.clone()).await.0, 404);
    let (status, answer, warned) = ask(&api, VERSION_8, body.clone()).await;
    assert!(status == 200 && warned, "{answer}");
    // All candidates are found, and `k` returned.
    assert_eq!(answer["hits"]["total"]["value"], 5);
    let hits = answer["hits"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!((&hits[0]["_id"], &hits[0]["fields"]), (&json!("2"), &json!({ "n": [2] })));

    let mut filtered = body.clone();
    filtered["filter"] = json!({ "term": { "n": 7 } });
    let (_, answer, _) = ask(&api, VERSION_8, filtered).await;
    assert_eq!(
        (&answer["hits"]["total"]["value"], &answer["hits"]["hits"][0]["_id"]),
        (&json!(1), &json!("7"))
    );

    let with = |name: &str, value: Value| {
        let mut section = section.clone();
        section[name] = value;
        json!({ "knn": section })
    };
    for (body, reason) in [
        (json!({}), "missing required [knn] section"),
        (json!({ "knn": section, "size": 3 }), "unknown field [size]"),
        (json!({ "knn": [section] }), "doesn't support values"),
        (json!({ "knn": { "field": "v", "k": 1 } }), "Required [query_vector, num_candidates]"),
        (with("k", json!(0)), "[k] must be greater than 0"),
        (with("k", json!(1.5)), "failed to parse field [k]"),
        (with("k", json!(6)), "[num_candidates] cannot be less than [k]"),
        (with("num_candidates", json!(10_001)), "[num_candidates] cannot exceed [10000]"),
        (with("boost", json!(2)), "unknown field [boost]"),
    ] {
        let (status, answer, _) = ask(&api, VERSION_8, body.clone()).await;
        let told = answer["error"]["reason"].as_str().unwrap_or_default();
        assert!(status == 400 && told.contains(reason), "{body}: {answer}");
    }
}
