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
    // They are chosen in another order than they are in.
    let some = json!({ "query_vector": [1, 0], "lambda": 1, "size": 6 });
    let mut inner = differing("v", some);
    inner["size"] = json!(3);
    let pinned =
        json!({ "pinned": { "retriever": inner["retriever"], "ids": ["nobody"], "rank_window_size": 3 } });
    let all = ids(&api.ok("POST", "/a,b/_search", inner).await).join(" ");
    let of_pinned = api.ok("POST", "/a,b/_search", json!({ "retriever": pinned, "size": 3 })).await;
    assert_eq!((all.as_str(), ids(&of_pinned).join(" ")), ("a2 b2 a1", "a2 b2 a1".to_string()));
    // Ten are chosen unless something is said, however long the page is.
    let mut many = differing("v", json!({}));
    many["retriever"]["diversify"].as_object_mut().unwrap().remove("size");
    assert_eq!(ids(&api.ok("POST", "/a,b/_search", many).await).len(), 10);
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
    // An index may go by another name, and several by the same.
    let actions = json!([
        { "add": { "index": "b", "alias": "only-b", "filter": { "term": { "half": "low" } } } },
        { "add": { "indices": ["a", "b"], "alias": "both" } }
    ]);
    api.ok("POST", "/_aliases", json!({ "actions": actions })).await;
    let named =
        [("only-b", "a7"), ("only-b", "b7"), ("both", "a6"), ("_all", "b6"), ("nowhere", "b5"), ("a", "a6")];
    let docs = named.map(|(index, id)| json!({ "_index": index, "_id": id }));
    let answer = api.ok("POST", "/a,b/_search", pinned(json!({ "docs": docs }))).await;
    assert_eq!(ids(&answer), ["b7", "a6", "b6", "a4", "b4"]);
    // The outer ones go before the inner ones.
    let inner = pinned(json!({ "ids": ["a0", "b8"] }))["retriever"].clone();
    let twice = json!({ "pinned": { "retriever": inner, "ids": ["b0", "a9"] } });
    let answer = api.ok("POST", "/a,b/_search", json!({ "retriever": twice, "size": 5 })).await;
    assert_eq!(ids(&answer), ["b0", "a9", "a0", "b8", "a4"]);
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

/// Documents with few words, two in each split: `1` to `6` in `few`, and in
/// `many` ten others, of which `y9` and `y10` have the word that `few` is full
/// of.
async fn words() -> Api {
    let api = Api::new();
    let mapping = json!({ "mappings": { "properties": {
        "t": { "type": "text" }, "n": { "type": "integer" }, "@timestamp": { "type": "date" },
        "v": { "type": "dense_vector", "dims": 2, "similarity": "l2_norm" }
    } }, "settings": { "timestamp_field": "@timestamp" } });
    let few = ["tea cup", "cup of milk", "tea tea", "tea pot", "tea", "green tea leaves"];
    let few = few.iter().zip(1..).map(|(text, n)| (n.to_string(), n, text.to_string()));
    let many =
        (1..11).map(|n| (format!("y{n}"), n, if n > 8 { "tea".into() } else { format!("word{n} milk") }));
    for (index, docs) in [("few", few.collect::<Vec<_>>()), ("many", many.collect())] {
        api.ok("PUT", &format!("/{index}"), mapping.clone()).await;
        for some in docs.chunks(2) {
            let line = |(id, n, text): &(String, i32, String)| {
                let day = format!("2026-01-{n:02}");
                let doc = json!({ "t": text, "n": n, "v": [n, if index == "few" { 1 } else { 30 }], "@timestamp": day });
                format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{doc}\n")
            };
            let lines: String = some.iter().map(line).collect();
            api.ok("POST", &format!("/{index}/_bulk?refresh=true"), Value::String(lines)).await;
        }
    }
    api
}

/// Scores the best of a retriever by another query alone.
fn anew(child: &Value, query: &Value) -> Value {
    let pass = json!({ "window_size": 10, "query": { "rescore_query": query, "query_weight": 0 } });
    json!({ "rescorer": { "retriever": child, "rescore": pass } })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_is_worth_the_same_in_every_part() {
    let api = words().await;
    let (tea, all) = (json!({ "match": { "t": "tea" } }), json!({ "match_all": {} }));
    let first = |range: Value| json!({ "standard": { "query": { "range": range } } });
    let low = first(json!({ "n": { "lte": 2 } }));
    let diverse = json!({ "diversify": {
        "retriever": low, "type": "mmr", "field": "v", "lambda": 0.5, "rank_window_size": 10 } });
    let score = async |path: &str, retriever: Value, id: &str| {
        let answer =
            api.ok("POST", &format!("/{path}/_search"), json!({ "retriever": retriever, "size": 10 })).await;
        scores(&answer).into_iter().find(|(found, _)| *found == id).map(|(_, score)| score)
    };
    // Only the first split has anything to score, and all of them count.
    for child in [
        low.clone(),
        anew(&low, &all),
        json!({ "pinned": { "retriever": low, "ids": ["1"] } }),
        diverse,
        json!({ "rrf": { "retrievers": [low, low] } }),
    ] {
        assert_eq!(score("few", anew(&child, &tea), "1").await, Some(0.249), "{child}");
        let mistyped = json!({ "match": { "t": { "query": "tex", "fuzziness": 1 } } });
        assert_eq!(score("few", anew(&child, &mistyped), "1").await, Some(0.166), "{child}");
    }
    // Those of other times count in neither, unless one of them is pinned.
    let early = first(json!({ "@timestamp": { "lt": "2026-01-03" } }));
    let once = score("few", anew(&early, &tea), "1").await;
    assert_ne!(once, Some(0.249));
    assert_eq!(score("few", anew(&anew(&early, &all), &tea), "1").await, once);
    let pinned = json!({ "pinned": { "retriever": early, "ids": ["5"] } });
    assert_eq!(score("few", anew(&pinned, &tea), "1").await, Some(0.249));
    assert_eq!(score("few", anew(&pinned, &tea), "5").await, Some(0.3093));

    // What is nearest is so in all indexes, and there words are counted then.
    let knn = json!({ "field": "v", "query_vector": [1, 1], "k": 6 });
    let near = json!({ "knn": knn });
    assert_eq!(score("few", anew(&near, &tea), "3").await, Some(0.3389));
    assert_eq!(score("few,many", anew(&near, &tea), "3").await, Some(1.1151));
    assert_eq!(score("few,many", anew(&anew(&near, &all), &tea), "3").await, Some(0.3389));
    assert_eq!(score("few,many", anew(&json!({ "standard": {} }), &tea), "3").await, Some(0.3389));
    // The vectors may be of any time, whatever the query says.
    let timed = json!({ "bool": {
        "must": [tea], "filter": [{ "range": { "@timestamp": { "gte": "2026-01-03" } } }] } });
    let hybrid =
        json!({ "query": timed, "knn": { "field": "v", "query_vector": [1, 1], "k": 1, "boost": 1e-6 } });
    let answer = api.ok("POST", "/few,many/_search", hybrid).await;
    assert_eq!(scores(&answer)[..2], [("3", 1.1151), ("5", 1.0203)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn aggregations_see_the_scores_of_what_is_ranked() {
    let api = words().await;
    let tea = json!({ "standard": { "query": { "match": { "t": "tea" } } } });
    let mut again = anew(&tea, &by_number());
    again["rescorer"]["rescore"]["window_size"] = json!(2);
    let near = json!({ "knn": { "field": "v", "query_vector": [1, 1], "k": 2 } });
    let pinned = json!({ "pinned": { "retriever": tea, "ids": ["6", "2"], "rank_window_size": 2 } });
    let high = 1.701_412_2e38_f32;
    for (retriever, expected) in [
        (&again, vec![(1, 0.0), (3, 4.0), (4, 0.0), (5, 6.0), (6, 0.0)]),
        (&anew(&near, &by_number()), vec![(1, 2.0), (2, 3.0)]),
        (&pinned, vec![(1, 0.0), (2, high), (3, 0.0), (4, 0.0), (5, 0.0), (6, high.next_up())]),
    ] {
        let body = json!({ "retriever": retriever, "size": 1, "aggs": {
            "ns": { "terms": { "field": "n", "order": { "_key": "asc" } }, "aggs": {
                "score": { "max": { "script": "_score" } } } },
            "best": { "top_hits": { "size": 1, "highlight": { "fields": { "t": {} } } } }
        } });
        let answer = api.ok("POST", "/few/_search", body).await;
        let found = answer["aggregations"]["ns"]["buckets"].as_array().unwrap().iter();
        let found: Vec<_> = found
            .map(|bucket| {
                (bucket["key"].as_i64().unwrap(), bucket["score"]["value"].as_f64().unwrap() as f32)
            })
            .collect();
        assert_eq!(found, expected, "{retriever}");
        let best = &answer["aggregations"]["best"]["hits"]["hits"][0];
        assert_eq!(best["_id"], answer["hits"]["hits"][0]["_id"], "{retriever}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filter_of_vectors_is_marked_in_a_chain() {
    let api = words().await;
    let (tea, all) = (json!({ "match": { "t": "tea" } }), json!({ "match_all": {} }));
    let knn = json!({ "field": "v", "query_vector": [1, 1], "k": 1 });
    let mut filtered = knn.clone();
    filtered["filter"] = tea.clone();
    let mut outside = anew(&json!({ "knn": knn }), &all);
    outside["rescorer"]["filter"] = tea.clone();
    for (retriever, marked) in [
        (json!({ "knn": filtered }), Value::Null),
        (anew(&json!({ "knn": filtered }), &all), json!(["<em>tea</em> cup"])),
        (outside, json!(["<em>tea</em> cup"])),
        // What scores them once more has not found them.
        (anew(&json!({ "knn": knn }), &tea), Value::Null),
    ] {
        let body = json!({ "retriever": retriever, "highlight": { "fields": { "t": {} } } });
        let answer = api.ok("POST", "/few/_search", body).await;
        assert_eq!(answer["hits"]["hits"][0]["highlight"]["t"], marked, "{retriever}");
    }
}

/// Five documents of which two lists are made: by `p` it is `one` to `four`,
/// by `q` it is `five`, `four`, `three`, `one`.
async fn two_lists() -> (Api, [Value; 2]) {
    let api = Api::new();
    let mapping = json!({ "mappings": { "properties": {
        "p": { "type": "float" }, "q": { "type": "float" }, "kind": { "type": "keyword" },
        "title": { "type": "text" }, "note": { "type": "text" }
    } } });
    api.ok("PUT", "/few", mapping).await;
    // Together, so that those with the same score have an order.
    let docs = [
        ("one", json!({ "p": 8, "q": 2, "kind": "odd", "title": "green tea" })),
        ("two", json!({ "p": 4, "kind": "even", "title": "tea", "note": "green and green" })),
        ("three", json!({ "p": 2, "q": 5, "kind": "odd", "note": "green" })),
        ("four", json!({ "p": 1, "q": 6, "kind": "even" })),
        ("five", json!({ "q": 10, "kind": "odd" })),
        ("six", json!({ "kind": "even" })),
    ];
    let lines: String =
        docs.iter().map(|(id, doc)| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{doc}\n")).collect();
    api.ok("POST", "/few/_bulk?refresh=true", Value::String(lines)).await;
    let by = |field: &str| {
        json!({ "standard": { "_name": field, "query": { "function_score": {
            "query": { "exists": { "field": field } }, "field_value_factor": { "field": field },
            "boost_mode": "replace" } } } })
    };
    (api, [by("p"), by("q")])
}

/// Each document and its score, to four places.
fn scores(answer: &Value) -> Vec<(&str, f64)> {
    let hits = answer["hits"]["hits"].as_array().unwrap().iter();
    let rounded = |score: &Value| (score.as_f64().unwrap() * 1e4).round() / 1e4;
    hits.map(|hit| (hit["_id"].as_str().unwrap(), rounded(&hit["_score"]))).collect()
}

/// The scores are worked out by hand from the formulas. `one` to `four` have
/// the ranks 1 to 4 by `p`, and `five`, `four`, `three`, `one` by `q`. Of those
/// with the same score, the one that was indexed first is first.
#[tokio::test(flavor = "multi_thread")]
async fn lists_are_merged_by_ranks_or_scores() {
    let (api, [p, q]) = two_lists().await;
    let both = json!([p, q]);
    let weighed = |p_counts: f64, q_counts: f64| json!([{ "retriever": p, "weight": p_counts }, { "retriever": q, "weight": q_counts }]);
    for (retriever, expected) in [
        (
            // 1/2 + 1/5, 1/5 + 1/3, 1/4 + 1/4 and 1/2 are the same, 1/3
            json!({ "rrf": { "retrievers": both, "rank_constant": 1 } }),
            vec![("one", 0.7), ("four", 0.5333), ("three", 0.5), ("five", 0.5), ("two", 0.3333)],
        ),
        (
            // 2/2 + 1/5, 2/4 + 1/4, 2/5 + 1/3, 2/3, 1/2
            json!({ "rrf": { "retrievers": weighed(2.0, 1.0), "rank_constant": 1 } }),
            vec![("one", 1.2), ("three", 0.75), ("four", 0.7333), ("two", 0.6667), ("five", 0.5)],
        ),
        (
            // 1/61 + 1/64, 1/64 + 1/62, 1/63 + 1/63, 1/61, 1/62
            json!({ "rrf": { "retrievers": both } }),
            vec![("one", 0.032), ("four", 0.0318), ("three", 0.0317), ("five", 0.0164), ("two", 0.0161)],
        ),
        (
            // 8 + 1, 5, 2 + 2.5, 4 and 1 + 3 are the same
            json!({ "linear": { "retrievers": weighed(1.0, 0.5) } }),
            vec![("one", 9.0), ("five", 5.0), ("three", 4.5), ("two", 4.0), ("four", 4.0)],
        ),
        (
            // 1 + 0 and 1 are the same, 1/7 + 3/8, 0 + 1/2, 3/7
            json!({ "linear": { "retrievers": weighed(1.0, 1.0), "normalizer": "minmax" } }),
            vec![("one", 1.0), ("five", 1.0), ("three", 0.5179), ("four", 0.5), ("two", 0.4286)],
        ),
        (
            // Of lengths that are the roots of 85 and 165.
            json!({ "linear": { "retrievers": weighed(1.0, 1.0), "normalizer": "l2_norm" } }),
            vec![("one", 1.0234), ("five", 0.7785), ("three", 0.6062), ("four", 0.5756), ("two", 0.4339)],
        ),
        (
            // Only the first two of each list count, and only two are kept.
            json!({ "rrf": { "retrievers": both, "rank_constant": 1, "rank_window_size": 2 } }),
            vec![("one", 0.5), ("five", 0.5)],
        ),
        (
            json!({ "rrf": { "retrievers": both, "rank_constant": 1, "filter": { "term": { "kind": "even" } } } }),
            vec![("four", 0.8333), ("two", 0.5)],
        ),
        (
            // Of a merged list, `one`, `five`, `three`, `two`, `four`, and `q`:
            // 1/3 + 1/2, 1/2 + 1/5, 1/4 + 1/4 and 1/6 + 1/3 are the same, 1/5
            json!({ "rrf": { "rank_constant": 1, "retrievers": [
                { "linear": { "retrievers": weighed(1.0, 0.5) } }, q ] } }),
            vec![("five", 0.8333), ("one", 0.7), ("three", 0.5), ("four", 0.5), ("two", 0.2)],
        ),
    ] {
        let size = if retriever["rrf"]["rank_window_size"] == 2 { 2 } else { 10 };
        let answer = api.ok("POST", "/few/_search", json!({ "retriever": retriever, "size": size })).await;
        assert_eq!(scores(&answer), expected, "{retriever}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merged_list_is_searched_like_any_other() {
    let (api, [p, q]) = two_lists().await;
    let merged = json!({ "rrf": { "retrievers": [p, q], "rank_constant": 1, "_name": "both" } });
    let kinds = json!({ "kinds": { "terms": { "field": "kind" } } });
    let count = |answer: &Value| {
        let buckets = answer["aggregations"]["kinds"]["buckets"].as_array().unwrap().iter();
        buckets.map(|bucket| bucket["doc_count"].as_u64().unwrap()).collect::<Vec<_>>()
    };
    // Whatever any of the lists has is counted, also what is not looked at.
    let mut few = merged.clone();
    few["rrf"]["rank_window_size"] = json!(1);
    let answer = api.ok("POST", "/few/_search", json!({ "retriever": few, "size": 1, "aggs": kinds })).await;
    assert_eq!((ids(&answer), total(&answer), count(&answer)), (vec!["one"], &json!(5), vec![3, 2]));
    let names = &answer["hits"]["hits"][0]["matched_queries"];
    assert_eq!(names, &json!(["p", "both"]));

    for (more, found, of) in [
        (json!({ "from": 1, "size": 2 }), vec!["four", "three"], 5),
        (json!({ "collapse": { "field": "kind" } }), vec!["one", "four"], 5),
        (json!({ "post_filter": { "term": { "kind": "even" } } }), vec!["four", "two"], 2),
        (json!({ "min_score": 0.5 }), vec!["one", "four", "three", "five"], 4),
        (json!({ "size": 0 }), vec![], 5),
    ] {
        let mut body = more.clone();
        body["retriever"] = merged.clone();
        let answer = api.ok("POST", "/few/_search", body).await;
        assert_eq!((ids(&answer), total(&answer)), (found, &json!(of)), "{more}");
    }

    // A score that the merged list asks for decides what there is at all.
    let good = json!({ "linear": {
        "retrievers": [{ "retriever": p }, { "retriever": q }], "normalizer": "minmax", "min_score": 0.5 } });
    let answer = api.ok("POST", "/few/_search", json!({ "retriever": good, "aggs": kinds })).await;
    assert_eq!(ids(&answer), ["one", "five", "three", "four"]);
    assert_eq!((total(&answer), count(&answer)), (&json!(4), vec![3, 1]));

    // Other parts go on with it.
    let last = json!({ "query": { "rescore_query": { "term": { "kind": "even" } }, "query_weight": 0.01 },
        "window_size": 10 });
    let answer = json!({ "retriever": { "rescorer": { "retriever": merged, "rescore": last } } });
    let answer = api.ok("POST", "/few/_search", answer).await;
    assert_eq!((ids(&answer), total(&answer)), (vec!["four", "two", "one", "three", "five"], &json!(5)));
    let first = json!({ "retriever": { "pinned": { "retriever": merged, "ids": ["six", "five"] } } });
    let answer = api.ok("POST", "/few/_search", first).await;
    assert_eq!(ids(&answer), ["six", "five", "one", "four", "three", "two"]);
    assert_eq!(total(&answer), 6);

    // Vectors and words, in two indexes.
    let api = world().await;
    let near = json!({ "knn": { "field": "v", "query_vector": [1, 0], "k": 3 } });
    let words = json!({ "standard": { "query": { "match": { "text": "number7 number0" } } } });
    let body = json!({
        "retriever": { "rrf": { "retrievers": [near, words], "rank_constant": 1 } },
        "highlight": { "fields": { "text": {} } }, "explain": true
    });
    let answer = api.ok("POST", "/a,b/_search", body).await;
    // Those near are a0, b0 and a1, and four have the words.
    assert_eq!((ids(&answer).len(), total(&answer)), (5, &json!(5)));
    let hit = &answer["hits"]["hits"][0];
    assert_eq!((&hit["_id"], &hit["highlight"]["text"]), (&json!("a0"), &json!(["tea <em>number0</em>"])));
    assert_eq!(hit["_explanation"]["value"], hit["_score"]);
    // One that cannot be searched is told.
    let wrong =
        json!({ "standard": { "query": { "knn": { "field": "v", "query_vector": [1, 2, 3], "k": 2 } } } });
    let body = json!({ "retriever": { "rrf": { "retrievers": [words, wrong] } } });
    let (status, answer) = api.call("POST", "/a/_search", body).await;
    assert_eq!(status, 400, "{answer}");
    assert!(answer["error"]["reason"].as_str().unwrap().starts_with("[rrf] search failed"), "{answer}");
}

/// No search returns more for a list than for a page. Where all lists are cut
/// short before they are merged, any number may be asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_merged_list_is_as_long_as_a_page_may_be() {
    let (api, both) = two_lists().await;
    let first_two = |list: &Value| {
        let pass = json!({ "window_size": 2, "query": { "rescore_query": { "match_all": {} } } });
        json!({ "rescorer": { "retriever": list, "rescore": pass } })
    };
    let merged = |kind: &str, lists: &[Value], window: i64| {
        let list = |list: &Value| if kind == "rrf" { list.clone() } else { json!({ "retriever": list }) };
        let lists: Vec<Value> = lists.iter().map(list).collect();
        json!({ kind: { "retrievers": lists, "rank_window_size": window } })
    };
    let short = both.each_ref().map(first_two);
    let ask = |retriever: Value| {
        let api = &api;
        async move { api.call("POST", "/few/_search", json!({ "retriever": retriever })).await }
    };
    for kind in ["rrf", "linear"] {
        assert_eq!(ask(merged(kind, &both, 10_000)).await.0, 200);
        let within = merged("rrf", &[merged(kind, &both, 10_001), both[0].clone()], 10);
        for (too_long, window) in [
            (merged(kind, &both, 10_001), 10_001),
            (merged(kind, &both, i64::from(i32::MAX)), i32::MAX),
            (merged(kind, &[short[0].clone(), both[1].clone()], 10_001), 10_001),
            (within, 10_001),
        ] {
            let (status, answer) = ask(too_long).await;
            let reason = format!("must be less than or equal to: [10000] but was [{window}]");
            assert_eq!(status, 400, "{answer}");
            assert!(answer.to_string().contains(&reason), "{answer}");
        }
        let (status, answer) = ask(merged(kind, &short, i64::from(i32::MAX))).await;
        assert_eq!((status, ids(&answer).len(), total(&answer)), (200, 4, &json!(5)), "{answer}");
        assert_eq!(ask(merged(kind, &short, i64::from(i32::MAX) + 1)).await.0, 400);
    }
    api.ok("PUT", "/few/_settings", json!({ "index.max_result_window": 10_001 })).await;
    assert_eq!(ask(merged("rrf", &both, 10_001)).await.0, 200);
    assert_eq!(ask(merged("rrf", &both, 10_002)).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_is_sought_in_fields() {
    let (api, _) = two_lists().await;
    let explicit = json!({ "standard": { "query": { "multi_match": {
        "query": "green tea", "type": "most_fields", "fields": ["title", "note"] } } } });
    let of = |retriever: Value| {
        let api = &api;
        async move {
            let answer = api.ok("POST", "/few/_search", json!({ "retriever": retriever })).await;
            scores(&answer).into_iter().map(|(id, score)| (id.to_string(), score)).collect::<Vec<_>>()
        }
    };
    let expected = of(json!({ "rrf": { "retrievers": [explicit] } })).await;
    assert_eq!(expected.len(), 3);
    assert_eq!(of(json!({ "rrf": { "query": "green tea", "fields": ["title", "note"] } })).await, expected);
    // All fields, of which numbers have no such value.
    assert_eq!(of(json!({ "rrf": { "query": "green tea" } })).await, expected);
    assert_eq!(of(json!({ "rrf": { "query": "green tea", "fields": ["*"] } })).await, expected);
    let linear = json!({ "linear": { "query": "tea", "fields": ["title^3"], "normalizer": "minmax" } });
    assert_eq!(of(linear).await, [("two".to_string(), 1.0), ("one".to_string(), 0.0)]);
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
    let near = json!({ "knn": { "field": "v", "query_vector": [1, 0], "k": 6 } });
    let merged = json!({ "rrf": { "retrievers": [near, pinned], "rank_window_size": 7 } });
    for retriever in [&numbers, &again, &differing, &pinned, &merged] {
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
