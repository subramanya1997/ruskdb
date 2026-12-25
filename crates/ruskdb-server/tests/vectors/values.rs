//! What documents may give as a vector, and what is kept of it.

use serde_json::{Value, json};

use super::Api;

async fn reason(api: &Api, path: &str, document: Value) -> (u16, String) {
    let (status, answer) = api.call("PUT", path, document).await;
    let error = &answer["error"];
    let cause = if error["caused_by"].is_object() { &error["caused_by"] } else { error };
    (status, cause["reason"].as_str().unwrap_or_default().to_string())
}

/// Many clients write 0.0 as 0.
#[tokio::test(flavor = "multi_thread")]
async fn a_whole_number_among_others_is_no_reason_against_a_vector() {
    let api = Api::new();
    let with = |at: usize, value: Value| {
        let mut numbers: Vec<Value> = (0..128).map(|n| json!(0.5 + f64::from(n) / 1000.0)).collect();
        numbers[at] = value;
        numbers
    };
    for (index, numbers, wanted) in [
        ("middle", with(5, json!(0)), "dense_vector"),
        ("last", with(127, json!(1)), "dense_vector"),
        ("first", with(0, json!(0)), "long"),
        ("gap", with(5, Value::Null), "float"),
        ("short", with(5, json!(0))[..127].to_vec(), "float"),
    ] {
        api.ok("PUT", &format!("/{index}/_doc/1"), json!({ "e": numbers })).await;
        let mapping = api.ok("GET", &format!("/{index}/_mapping"), Value::Null).await;
        assert_eq!(mapping[index]["mappings"]["properties"]["e"]["type"], wanted, "{index}");
    }
}

/// A value that is no vector is refused wherever it is, and so is a second
/// one, even if it is nothing.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_no_vector_is_refused() {
    let api = Api::new();
    let vector = json!({ "type": "dense_vector", "dims": 2 });
    let properties = json!({ "v": vector, "o": { "properties": { "v": vector, "p": {
        "properties": { "w": vector } } } } });
    api.ok("PUT", "/a", json!({ "mappings": { "properties": properties } })).await;
    for document in [
        json!({ "v.x": 1 }),
        json!({ "v": { "x": 1 } }),
        json!({ "v.x": null }),
        json!({ "v.x.y": [1, 2] }),
        json!({ "o.p.w.x": 1 }),
        json!({ "o": { "v.x": 1 } }),
        json!({ "o": { "p": { "w.x": { "y": 1 } } } }),
    ] {
        let (status, why) = reason(&api, "/a/_doc/1", document.clone()).await;
        assert!(status == 400 && why.contains("START_OBJECT"), "{document}: {status} {why}");
    }
    for document in [
        json!({ "o": [{ "v": [1, 2] }, { "v": null }] }),
        json!({ "o": [{ "v": [1, 2] }, { "v": [1, 2] }] }),
        json!({ "v": [1, 2], "v.x": 1 }),
    ] {
        let (status, why) = reason(&api, "/a/_doc/1", document.clone()).await;
        assert!(status == 400 && why.contains("multiple values"), "{document}: {status} {why}");
    }
    for document in [
        json!({ "v": null, "o": [{ "v": null }, { "v": null }] }),
        json!({ "v": [1, 2], "o": [{ "v": null }, { "v": [1, 2] }] }),
    ] {
        api.ok("PUT", "/a/_doc/1", document).await;
    }
}
