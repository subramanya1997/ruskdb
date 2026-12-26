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

/// Vectors of 16 bits are taken as they come out of a model that rounds
/// them, and scripts know how long those were that are rounded here.
#[tokio::test(flavor = "multi_thread")]
async fn rounding_changes_no_length() {
    let api = Api::new();
    let field = |similarity: Value| {
        let mut field = json!({ "type": "dense_vector", "dims": 2, "element_type": "bfloat16" });
        match similarity {
            Value::Null => field["index"] = json!(false),
            named => field["similarity"] = named,
        }
        field
    };
    let properties = json!({ "unit": field(json!("dot_product")), "cosine": field(json!("cosine")),
        "plain": field(Value::Null), "l2": field(json!("l2_norm")) });
    api.ok("PUT", "/a", json!({ "mappings": { "properties": properties } })).await;
    let given = json!([0.1, 0.2]);
    for id in 0..3 {
        // The first shares its segment with one that has no vector.
        let document =
            json!({ "unit": [0.6015625, 0.80078125], "cosine": given, "plain": given, "l2": given });
        let lines = format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{document}\n{{\"index\":{{}}}}\n{{}}\n");
        api.ok("POST", "/a/_bulk", Value::String(lines)).await;
    }
    let near = json!({ "knn": { "field": "unit", "query_vector": [0.6015625, 0.80078125], "k": 1 } });
    assert_eq!(api.found("/a", &near).await.len(), 1);
    assert_eq!(reason(&api, "/a/_doc/x", json!({ "unit": [1.01, 0.0] })).await.0, 400);

    for step in ["written", "merged"] {
        for (field, source, wanted) in [
            ("cosine", "doc['cosine'].magnitude", 0.223_606_81),
            ("plain", "doc['plain'].magnitude", 0.223_606_81),
            ("plain", "field('plain').get().magnitude", 0.223_606_81),
            ("l2", "doc['l2'].magnitude", 0.223_825_16),
            ("cosine", "cosineSimilarity(params.to, 'cosine') + 1", 2.000_116_3),
            ("plain", "cosineSimilarity(params.to, 'plain') + 1", 2.000_976_6),
            ("plain", "field('plain').get().cosineSimilarity(params.to) + 1", 2.000_976_6),
            ("l2", "cosineSimilarity(params.to, 'l2') + 1", 2.0),
            ("plain", "dotProduct(params.to, 'plain')", 0.050_048_828),
        ] {
            let script = json!({ "source": source, "params": { "to": given } });
            let query =
                json!({ "script_score": { "query": { "exists": { "field": field } }, "script": script } });
            let found = api.found("/a", &json!({ "query": query })).await;
            assert_eq!(found.len(), 3, "{step}: {source}");
            assert!(
                found.iter().all(|(_, score)| (score - wanted).abs() < 1e-6),
                "{step}: {source}: {found:?}"
            );
        }
        api.ok("POST", "/a/_forcemerge?max_num_segments=1", Value::Null).await;
    }
}

/// A field has one vector, which is asked for and not gone through.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_do_not_go_through_fields_of_vectors() {
    let api = Api::new();
    let vector = json!({ "type": "dense_vector", "dims": 3 });
    api.ok("PUT", "/i", json!({ "mappings": { "properties": { "v": vector, "none": vector } } })).await;
    api.ok("PUT", "/i/_doc/1?refresh=true", json!({ "v": [1, 1, 2] })).await;
    let sum = |values: &str| format!("double sum = 0; for (def v : {values}) {{ sum += v; }} return sum;");
    let ask = async |values: &str| {
        let script =
            json!({ "script_score": { "query": { "match_all": {} }, "script": { "source": sum(values) } } });
        api.call("POST", "/i/_search", json!({ "query": script })).await
    };
    for (values, reason) in [
        ("field('v')", "Cannot iterate over single valued dense_vector field, use get() instead"),
        ("field('none')", "Cannot iterate over single valued dense_vector field, use get() instead"),
        ("doc['v']", "accessing a vector field's value through 'get' or 'value' is not supported"),
    ] {
        let (status, answer) = ask(values).await;
        let cause = &answer["error"]["failed_shards"][0]["reason"]["caused_by"];
        assert_eq!((status, &cause["type"]), (400, &json!("unsupported_operation_exception")), "{answer}");
        assert!(cause["reason"].as_str().unwrap().starts_with(reason), "{answer}");
    }
    for (values, total) in
        [("doc['v'].vectorValue", 4.0), ("field('v').get().vector", 4.0), ("doc['none']", 0.0)]
    {
        let (_, answer) = ask(values).await;
        assert_eq!(answer["hits"]["max_score"], total, "{values}: {answer}");
    }
}

/// A mapping can say of documents that are there what it would refuse new
/// ones for: that one vector is copied to another.
#[tokio::test(flavor = "multi_thread")]
async fn a_vector_of_its_own_goes_before_those_copied_to_a_field() {
    let api = Api::new();
    let vector = |element: &str, target: Option<&str>| {
        let mut field = json!({ "type": "dense_vector", "dims": 2, "element_type": element });
        if let Some(target) = target {
            field["copy_to"] = target.into();
        }
        field
    };
    let mapping = |target| {
        let fields = json!({
            "a": vector("float", target), "d": vector("byte", target), "b": vector("float", None)
        });
        json!({ "properties": fields })
    };
    api.ok("PUT", "/i", json!({ "mappings": mapping(None) })).await;
    let both = json!({ "a": [1.5, 2], "b": [4, 5.5] });
    for (id, document) in [(1, both), (2, json!({ "a": [1.5, 2], "d": [7, 8] })), (3, json!({ "d": [7, 8] }))]
    {
        api.ok("PUT", &format!("/i/_doc/{id}?refresh"), document).await;
    }
    api.ok("PUT", "/i/_mapping", mapping(Some("b"))).await;

    let ask = async |body: Value| {
        let mut search = json!({ "_source": false, "sort": "_doc" });
        search.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        let answer = api.ok("POST", "/i/_search", search).await;
        let hits = answer["hits"]["hits"].as_array().unwrap().iter();
        hits.map(|hit| (hit["fields"]["b"].clone(), hit["ignored_field_values"]["b"].clone()))
            .collect::<Vec<_>>()
    };
    let (own, a, d) = (json!([4.0, 5.5]), json!([1.5, 2.0]), json!([7.0, 8.0]));
    let none = Value::Null;
    let alone = vec![(own.clone(), none.clone()), (none.clone(), none.clone()), (none.clone(), none.clone())];
    let all = vec![(own, json!([a])), (a, json!([[7, 8]])), (d, none)];
    assert_eq!(ask(json!({ "fields": ["*"] })).await, all);
    assert_eq!(ask(json!({ "fields": ["b"], "_source": { "exclude_vectors": false } })).await, all);
    // Others are not looked for on its account.
    assert_eq!(ask(json!({ "fields": ["b"] })).await, alone);
}
