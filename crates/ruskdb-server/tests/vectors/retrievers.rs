//! Searches made of parts.

use serde_json::{Value, json};

use super::Api;

/// Ten documents in each of two indexes, in several splits: `a0` to `a9` and
/// `b0` to `b9`. Of those, 0 and 1 have vectors that are alike, and so have 2
/// and 3, and so on. `a4` has none.
async fn world() -> Api {
    let api = Api::new();
    let mapping = json!({ "mappings": { "properties": {
        "n": { "type": "integer" },
        "half": { "type": "keyword" },
        "text": { "type": "text" },
        "v": { "type": "dense_vector", "dims": 2, "similarity": "l2_norm" },
        "w": { "type": "sparse_vector" }
    } } });
    for index in ["a", "b"] {
        api.ok("PUT", &format!("/{index}"), mapping.clone()).await;
        for ns in [[0, 1, 2, 3, 4], [5, 6, 7, 8, 9]] {
            let line = |n: i32| {
                let angle = f64::from(n / 2).powi(2) * 0.08 + f64::from(n % 2) * 0.01;
                let mut doc = json!({
                    "n": n, "half": if n < 5 { "low" } else { "high" }, "text": format!("tea number{n}"),
                    "v": [angle.cos(), angle.sin()]
                });
                if (index, n) == ("a", 4) {
                    doc.as_object_mut().unwrap().remove("v");
                }
                format!("{{\"index\":{{\"_id\":\"{index}{n}\"}}}}\n{doc}\n")
            };
            let lines: String = ns.into_iter().map(line).collect();
            api.ok("POST", &format!("/{index}/_bulk?refresh=true"), Value::String(lines)).await;
        }
    }
    api
}

/// Every document, with its number and one as the score.
fn by_number() -> Value {
    json!({ "script_score": {
        "query": { "match_all": {} }, "script": { "source": "doc['n'].value + 1" } } })
}

/// Scores that turn the order round.
fn turned(window: usize) -> Value {
    let query = json!({ "script_score": {
        "query": { "match_all": {} }, "script": { "source": "100 - doc['n'].value" } } });
    json!({ "window_size": window, "query": { "rescore_query": query, "query_weight": 0 } })
}

fn ids(answer: &Value) -> Vec<&str> {
    answer["hits"]["hits"].as_array().unwrap().iter().map(|hit| hit["_id"].as_str().unwrap()).collect()
}

fn total(answer: &Value) -> &Value {
    &answer["hits"]["total"]["value"]
}

#[tokio::test(flavor = "multi_thread")]
async fn simple_retrievers_find_what_sections_find() {
    let api = world().await;
    let knn = json!({ "field": "v", "query_vector": [1, 0], "k": 5, "num_candidates": 20 });
    let sort = json!([{ "n": "desc" }]);
    let text = json!({ "match": { "text": "number7 number3" } });
    for (retriever, sections) in [
        (json!({ "knn": knn }), json!({ "knn": knn })),
        (json!({ "standard": {} }), json!({})),
        (json!({ "standard": { "query": text, "sort": sort } }), json!({ "query": text, "sort": sort })),
        (
            json!({ "standard": { "query": text, "filter": { "term": { "half": "low" } } } }),
            json!({ "query": { "bool": { "must": [text], "filter": [{ "term": { "half": "low" } }] } } }),
        ),
        (
            json!({ "standard": { "sort": sort, "search_after": [7], "collapse": { "field": "n" } } }),
            json!({ "sort": sort, "search_after": [7], "collapse": { "field": "n" } }),
        ),
    ] {
        let aggs = json!({ "halves": { "terms": { "field": "half" } } });
        let mut answers = Vec::new();
        for mut body in [json!({ "retriever": retriever }), sections] {
            body["aggs"] = aggs.clone();
            let mut answer = api.ok("POST", "/a,b/_search", body).await;
            answer["took"] = json!(0);
            answer.as_object_mut().unwrap().remove("_ruskdb");
            answers.push(answer);
        }
        assert_eq!(answers[0], answers[1], "{retriever}");
    }

    // Every page is of the same.
    let first = json!({ "size": 2, "retriever": { "knn": { "field": "v", "k": 3, "query_vector_builder": {
        "lookup": { "index": "a", "id": "a9", "path": "v" } } } } });
    let first = api.ok("POST", "/a/_search?scroll=1m", first).await;
    assert_eq!(ids(&first), ["a9", "a8"]);
    let next = json!({ "scroll": "1m", "scroll_id": first["_scroll_id"] });
    assert_eq!(ids(&api.ok("POST", "/_search/scroll", next).await), ["a7"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_best_are_scored_once_more() {
    let api = world().await;
    let again = |child: Value, window: usize| json!({ "rescorer": { "retriever": child, "rescore": turned(window), "_name": "again" } });
    let numbers = json!({ "standard": { "query": by_number(), "_name": "numbers" } });
    let halves = json!({ "halves": { "terms": { "field": "half" } } });
    let body = json!({ "retriever": again(numbers.clone(), 6), "size": 6, "aggs": halves });
    let answer = api.ok("POST", "/a,b/_search", body).await;
    // Each index scores its six best, and the least of them is the best then.
    assert_eq!(ids(&answer), ["a4", "b4", "a5", "b5", "a6", "b6"]);
    assert_eq!(answer["hits"]["hits"][0]["_score"], json!(96.0));
    assert_eq!(answer["hits"]["hits"][0]["matched_queries"], json!(["again", "numbers"]));
    // Everything the query finds is counted.
    assert_eq!(total(&answer), 20);
    assert_eq!(answer["aggregations"]["halves"]["buckets"][1]["doc_count"], 10);

    let twice = again(again(numbers.clone(), 6), 3);
    let answer = api.ok("POST", "/a,b/_search", json!({ "retriever": twice, "size": 3 })).await;
    assert_eq!(ids(&answer), ["a4", "b4", "a5"]);

    // What comes on top is about the ranked ones.
    let retriever = again(numbers.clone(), 6);
    for (more, found, of) in [
        (json!({ "collapse": { "field": "n" } }), vec!["a4", "a5", "a6"], 20),
        (json!({ "post_filter": { "term": { "n": 5 } } }), vec!["a5", "b5"], 2),
        (json!({ "min_score": 95 }), vec!["a4", "b4", "a5", "b5"], 4),
        (json!({ "from": 4 }), vec!["a6", "b6"], 20),
        (json!({ "from": 6 }), vec![], 20),
    ] {
        let mut body = more.clone();
        (body["retriever"], body["size"]) = (retriever.clone(), json!(6));
        let answer = api.ok("POST", "/a,b/_search", body).await;
        assert_eq!((ids(&answer), total(&answer)), (found, &json!(of)), "{more}");
    }

    // With a score that they need in the first search, too, there is nothing
    // but the ranked ones.
    let mut good = numbers.clone();
    good["standard"]["min_score"] = json!(6);
    for (window, halves_of, of) in [(6, 6, 6), (20, 10, 10)] {
        let body = json!({ "retriever": again(good.clone(), window), "size": 2, "aggs": halves });
        let answer = api.ok("POST", "/a,b/_search", body).await;
        assert_eq!((ids(&answer), total(&answer)), (vec!["a5", "b5"], &json!(of)));
        let buckets = json!([{ "key": "high", "doc_count": halves_of }]);
        assert_eq!(answer["aggregations"]["halves"]["buckets"], buckets);
    }

    // Of the nearest there are only so many.
    let knn = json!({ "knn": { "field": "v", "query_vector": [1, 0], "k": 4 } });
    let body = json!({ "retriever": again(knn, 10), "aggs": halves });
    let answer = api.ok("POST", "/a,b/_search", body).await;
    assert_eq!((ids(&answer), total(&answer)), (vec!["a0", "b0", "a1", "b1"], &json!(4)));
    assert_eq!(answer["aggregations"]["halves"]["buckets"], json!([{ "key": "low", "doc_count": 4 }]));

    // A page has all that is left if nothing is said, and every part knows
    // the fields that come with the request.
    let late = json!({ "standard": { "query": { "range": { "late": { "gte": 0 } } } } });
    let mut later = again(again(late, 3), 3);
    let by_late = json!({ "script_score": {
        "query": { "match_all": {} }, "script": { "source": "doc['late'].value + 1" } } });
    later["rescorer"]["rescore"]["query"]["rescore_query"] = by_late;
    let fields = json!({ "late": { "type": "long", "script": "emit(doc['n'].value - 5)" } });
    let body = json!({ "retriever": later, "runtime_mappings": fields });
    let answer = api.ok("POST", "/a,b/_search", body).await;
    assert_eq!((ids(&answer), total(&answer)), (vec!["a6", "a5", "b5"], &json!(10)));

    // In a state of the indexes, slice by slice.
    let held = api.ok("POST", "/a,b/_pit?keep_alive=1m", Value::Null).await;
    api.ok("DELETE", "/a/_doc/a9?refresh=true", Value::Null).await;
    let mut all = Vec::new();
    for slice in 0..2 {
        let body = json!({
            "retriever": retriever, "size": 6, "pit": { "id": held["id"] }, "slice": { "id": slice, "max": 2 }
        });
        let answer = api.ok("POST", "/_search", body).await;
        assert_eq!(total(&answer), 10);
        all.extend(ids(&answer).into_iter().map(str::to_string));
    }
    all.sort_unstable();
    assert_eq!(all, ["a4", "a5", "a6", "b4", "b5", "b6"]);

    let explained = json!({
        "retriever": again(json!({ "standard": { "query": { "match": { "text": "number7" } } } }), 10),
        "explain": true, "highlight": { "fields": { "text": {} } }
    });
    let answer = api.ok("POST", "/a/_search", explained).await;
    let hit = &answer["hits"]["hits"][0];
    assert_eq!(hit["highlight"]["text"], json!(["tea <em>number7</em>"]));
    assert_eq!(hit["_explanation"]["value"], json!(93.0));
    assert!(hit["_explanation"]["details"][0].to_string().contains("text:number7"), "{hit}");
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_that_are_alike_make_room_for_others() {
    let api = world().await;
    let differing = |field: &str, more: Value| {
        let mut body = json!({
            "retriever": { "standard": { "query": by_number() } }, "type": "mmr", "field": field, "lambda": 0.5,
            "rank_window_size": 20, "size": 3
        });
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "retriever": { "diversify": body }, "size": 20 })
    };
    // The best, the one furthest from it and one in between, each with the
    // score it had.
    let answer = api.ok("POST", "/a,b/_search", differing("v", json!({}))).await;
    assert_eq!(ids(&answer), ["a9", "a6", "a0"]);
    assert_eq!(answer["hits"]["hits"][0]["_score"], json!(10.0));
    assert_eq!(total(&answer), 20);
    // Only being near counts.
    let near = json!({ "query_vector": [1, 0], "lambda": 1, "size": 4 });
    let mut near = ids(&api.ok("POST", "/a,b/_search", differing("v", near)).await).join(" ");
    assert_eq!(near, "a1 b1 a0 b0");
    // Without a vector there is nothing to say about a document.
    near = ids(&api.ok("POST", "/a,b/_search", differing("v", json!({ "size": 20 }))).await).join(" ");
    assert!(near.starts_with("a9 b9 a8 b8") && !near.contains("a4") && near.contains("b4"), "{near}");
    let answer = api.ok("POST", "/a,b/_search", differing("nowhere", json!({}))).await;
    assert_eq!((ids(&answer).len(), total(&answer)), (0, &json!(20)));

    for (field, more, why) in [
        ("text", json!({}), "Field [text] of type [text] does not support [dense_vector] embeddings"),
        ("w", json!({}), "Field [w] of type [sparse_vector] does not support [dense_vector] embeddings"),
        ("v", json!({ "query_vector": [1, 2, 3] }), "vector dimensions differ: 2!=3"),
    ] {
        let (status, answer) = api.call("POST", "/a,b/_search", differing(field, more)).await;
        let suppressed = &answer["error"]["root_cause"][0]["suppressed"][0];
        assert_eq!((status, &answer["error"]["type"]), (400, &json!("status_exception")), "{answer}");
        assert!(suppressed.to_string().contains(why), "{suppressed}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pinned_documents_come_first() {
    let api = world().await;
    let low = json!({ "standard": { "query": { "bool": {
        "must": [by_number()], "filter": [{ "term": { "half": "low" } }] } }, "_name": "low" } });
    let pinned = |options: Value| {
        let mut body = options;
        body["retriever"] = low.clone();
        json!({ "retriever": { "pinned": body }, "size": 5, "aggs": { "halves": { "terms": { "field": "half" } } } })
    };
    let answer = api.ok("POST", "/a,b/_search", pinned(json!({ "ids": ["b8", "nobody", "a1"] }))).await;
    assert_eq!(ids(&answer), ["b8", "a1", "a4", "b4", "a3"]);
    let hits = &answer["hits"]["hits"];
    assert_eq!(hits[1]["_score"].as_f64().map(|score| score as f32), Some(1.7014122e38));
    assert!(hits[0]["_score"].as_f64() > hits[1]["_score"].as_f64());
    assert_eq!((&hits[0]["matched_queries"], &hits[2]["matched_queries"]), (&Value::Null, &json!(["low"])));
    // Those the query finds, and one more.
    assert_eq!(total(&answer), 11);
    let buckets = json!([{ "key": "low", "doc_count": 10 }, { "key": "high", "doc_count": 1 }]);
    assert_eq!(answer["aggregations"]["halves"]["buckets"], buckets);

    let docs = json!([{ "_index": "b", "_id": "a7" }, { "_index": "b", "_id": "b7" }, { "_id": "a6" }]);
    let answer = api.ok("POST", "/a,b/_search", pinned(json!({ "docs": docs }))).await;
    assert_eq!(ids(&answer), ["b7", "a6", "a4", "b4", "a3"]);
    // Those of the query need the score, those put first do not.
    let mut good = pinned(json!({ "ids": ["a0", "b8"] }));
    good["retriever"]["pinned"]["retriever"]["standard"]["min_score"] = json!(4);
    let answer = api.ok("POST", "/a,b/_search", good).await;
    assert_eq!((ids(&answer), total(&answer)), (vec!["a0", "b8", "a4", "b4", "a3"], &json!(6)));
    // More than there is room for.
    let few =
        pinned(json!({ "ids": (0..10).map(|n| format!("a{n}")).collect::<Vec<_>>(), "rank_window_size": 5 }));
    let answer = api.ok("POST", "/a,b/_search", few).await;
    assert_eq!((ids(&answer), total(&answer)), (vec!["a0", "a1", "a2", "a3", "a4"], &json!(15)));
}

/// A total that is only counted so far is never called exact when it is not.
#[tokio::test(flavor = "multi_thread")]
async fn limited_totals_agree_with_exact_ones() {
    let api = world().await;
    let numbers = json!({ "standard": { "query": by_number() } });
    let again = json!({ "rescorer": { "retriever": numbers, "rescore": turned(4) } });
    let differing = json!({ "diversify": {
        "retriever": numbers, "type": "mmr", "field": "v", "lambda": 0.5, "rank_window_size": 8, "size": 3 } });
    let pinned = json!({ "pinned": { "retriever": numbers, "ids": ["b0", "a1"] } });
    for retriever in [&numbers, &again, &differing, &pinned] {
        for more in
            [json!({}), json!({ "post_filter": { "term": { "half": "low" } } }), json!({ "min_score": 3 })]
        {
            let mut body = more.clone();
            (body["retriever"], body["size"]) = (retriever.clone(), json!(2));
            body["track_total_hits"] = json!(true);
            let all = api.ok("POST", "/a,b/_search", body.clone()).await["hits"]["total"].clone();
            let exact = all["value"].as_u64().unwrap();
            for limit in [1, 2, 3, 4, 5, 10, 16, 19, 20, 21] {
                body["track_total_hits"] = json!(limit);
                let told = &api.ok("POST", "/a,b/_search", body.clone()).await["hits"]["total"];
                if exact <= limit {
                    assert_eq!(told, &all, "{body}");
                } else {
                    assert_eq!(told["relation"], "gte", "{body}: {told}, not {exact}");
                    assert!((limit..=exact).contains(&told["value"].as_u64().unwrap()), "{body}: {told}");
                }
            }
        }
    }
}

/// A retriever says which documents an operation is about, so leaving it out
/// would change all of them.
#[tokio::test(flavor = "multi_thread")]
async fn operations_do_not_overlook_a_retriever() {
    let api = world().await;
    let retriever = json!({ "standard": { "query": { "term": { "n": 3 } } } });
    let copy = json!({ "source": { "index": "a", "retriever": retriever }, "dest": { "index": "c" } });
    for (path, body) in [
        ("/_reindex", copy),
        ("/a/_update_by_query", json!({ "retriever": retriever })),
        ("/a/_delete_by_query", json!({ "retriever": retriever })),
        ("/a/_count", json!({ "retriever": retriever })),
    ] {
        let (status, answer) = api.call("POST", path, body).await;
        assert_eq!(status, 400, "{path}: {answer}");
    }
}
