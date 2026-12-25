//! How many tokens an index is taken to have, once documents have been
//! replaced and deleted.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{Api, Dice};

const WORDS: u64 = 30;

async fn create(api: &Api, index: &str) {
    let fields = json!({ "v": { "type": "sparse_vector" }, "k": { "type": "keyword" } });
    api.ok("PUT", &format!("/{index}"), json!({ "mappings": { "properties": fields } })).await;
}

/// Each line is an operation: an id, and what to write or nothing to delete.
async fn write(api: &Api, index: &str, lines: impl IntoIterator<Item = (String, Option<Value>)>) {
    let line = |(id, document): (String, Option<Value>)| match document {
        Some(document) => format!("{}\n{document}\n", json!({ "index": { "_id": id } })),
        None => format!("{}\n", json!({ "delete": { "_id": id } })),
    };
    let lines: String = lines.into_iter().map(line).collect();
    let answer = api.ok("POST", &format!("/{index}/_bulk?refresh=true"), Value::String(lines)).await;
    let failed = answer["items"].as_array().unwrap().iter().find(|item| item["index"].get("error").is_some());
    assert_eq!(failed, None);
}

async fn merge(api: &Api, index: &str) {
    api.ok("POST", &format!("/{index}/_forcemerge?max_num_segments=1"), Value::Null).await;
}

/// The hits with their scores.
async fn found(api: &Api, index: &str, query: &Value) -> BTreeMap<String, String> {
    let body = json!({ "size": 1000, "query": query });
    let answer = api.ok("POST", &format!("/{index}/_search"), body).await;
    let hits = answer["hits"]["hits"].as_array().unwrap().iter();
    hits.map(|hit| (hit["_id"].as_str().unwrap().into(), hit["_score"].to_string())).collect()
}

/// Many have no words at all, and most of the others share a few.
fn document(dice: &mut Dice) -> Value {
    if dice.next().is_multiple_of(2) {
        return json!({});
    }
    let mut words = || -> Vec<u64> {
        (0..WORDS).filter(|word| dice.next().is_multiple_of(word * word / 8 + 1)).collect()
    };
    let (tokens, values) = (words(), words());
    let weight = |word: &u64| (format!("w{word}"), json!(word % 7 + 1));
    json!({
        "v": tokens.iter().map(weight).collect::<Value>(),
        "k": values.iter().map(|word| format!("w{word}")).collect::<Value>(),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_find_what_they_would_in_a_new_index() {
    for seed in 1..=6 {
        let (api, mut dice) = (Api::new(), Dice(seed));
        create(&api, "i").await;
        let mut left = BTreeMap::new();
        for _ in 0..12 {
            // The same documents more than once in a request, too.
            let operations: Vec<(String, Option<Value>)> = (0..dice.next() % 60 + 1)
                .map(|_| {
                    let id = (dice.next() % 80).to_string();
                    let is_written = !dice.next().is_multiple_of(5);
                    (id, is_written.then(|| document(&mut dice)))
                })
                .collect();
            for (id, document) in &operations {
                match document {
                    Some(document) => left.insert(id.clone(), document.clone()),
                    None => left.remove(id),
                };
            }
            write(&api, "i", operations).await;
            if dice.next().is_multiple_of(3) {
                merge(&api, "i").await;
            }
        }
        create(&api, "new").await;
        write(&api, "new", left.into_iter().map(|(id, document)| (id, Some(document)))).await;
        merge(&api, "i").await;
        merge(&api, "new").await;
        for word in 0..WORDS {
            let name = format!("w{word}");
            let others = json!({ "w0": 1, "w1": 0.3, "w9": 0.2, name.clone(): 0.3 });
            for query in [
                json!({ "sparse_vector": { "field": "v", "query_vector": { name.clone(): 1 } } }),
                json!({ "sparse_vector": { "field": "v", "query_vector": others } }),
                json!({ "term": { "k": name } }),
            ] {
                let (in_old, in_new) = (found(&api, "i", &query).await, found(&api, "new", &query).await);
                assert_eq!(in_old, in_new, "{seed}: {query}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn few_tokens_stay_when_documents_without_any_are_replaced() {
    let api = Api::new();
    let some = json!({ "v": { "a": 3 }, "k": "a" });
    let of_vector = json!({ "sparse_vector": { "field": "v", "query_vector": { "a": 1 } } });
    let of_keyword = json!({ "term": { "k": "a" } });
    for index in ["i", "once", "new"] {
        create(&api, index).await;
    }
    let to = |id: &str, document: &Value| (id.to_string(), Some(document.clone()));
    write(&api, "i", [to("1", &some), to("2", &json!({}))]).await;
    for _ in 0..3 {
        write(&api, "i", [to("2", &json!({}))]).await;
        merge(&api, "i").await;
        assert_eq!(found(&api, "i", &of_vector).await, BTreeMap::from([("1".into(), "3.0".into())]));
    }
    // Both within a request.
    write(&api, "once", [to("1", &json!({})), to("1", &some)]).await;
    write(&api, "new", [to("1", &some)]).await;
    for query in [of_vector, of_keyword] {
        let (once, new) = (found(&api, "once", &query).await, found(&api, "new", &query).await);
        assert_eq!((once.len(), &once), (1, &new));
    }
}
