//! What a word is worth, and which words stand in for others, depends on the
//! index and not on how its documents are spread over splits.

use ruskdb_common::IndexConfig;
use ruskdb_search::{Params, SearchRequest, SearchResponse};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn index(cluster: &TestCluster, name: &str, fields: &Value, splits: &[&[Value]]) {
    let config = json!({ "name": name, "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    for docs in splits {
        cluster.ingest_docs(name, docs).await.unwrap();
    }
}

/// The hits in order with their scores, and how many matched.
fn found(response: &SearchResponse) -> (Vec<(String, f32)>, u64) {
    assert!(response.failures.is_empty(), "{:?}", response.failures);
    let hit = |hit: &ruskdb_search::Hit| (hit.id.clone(), hit.score.unwrap_or(-1.0));
    (response.hits.iter().map(hit).collect(), response.total)
}

/// Numbers that look like chance and are the same every time.
fn dice(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed;
    move |bound| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % bound as u64) as usize
    }
}

/// Documents by topic: what is common in one part of them is rare in others.
fn by_topic(count: usize) -> Vec<Value> {
    let mut roll = dice(0x2545_F491_4F6C_DD1D);
    let common = ["steel", "small", "large", "blue", "set"];
    let topics = [["pipe", "elbow", "copper"], ["glove", "nitrile", "gloves"], ["valve", "valves", "brass"]];
    (0..count)
        .map(|i| {
            let topic = &topics[i * topics.len() / count];
            let words = |roll: &mut dyn FnMut(usize) -> usize, most: usize| {
                let word = |_| match roll(8) {
                    0..4 => topic[roll(3)],
                    4 => topics[roll(3)][roll(3)],
                    _ => common[roll(5)],
                };
                (0..1 + most).map(word).collect::<Vec<_>>().join(" ")
            };
            let length = roll(6);
            let mut doc = json!({ "_id": i.to_string(), "title": words(&mut roll, length) });
            doc["brand"] = json!(["acme", "ajax", "bolt"][roll(3).min(roll(3))]);
            if roll(3) == 0 {
                let length = roll(20);
                doc["about"] = json!(words(&mut roll, length));
            }
            doc
        })
        .collect()
}

fn fields() -> Value {
    json!({
        "title": { "type": "text" },
        "about": { "type": "text" },
        "brand": { "type": "keyword" }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn scores_do_not_depend_on_splits() {
    let docs = by_topic(240);
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields(), &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(40).collect();
    index(&cluster, "parts", &fields(), &parts).await;

    let matching = json!({ "match": { "title": "copper pipe" } });
    let bodies = [
        json!({ "query": matching }),
        json!({ "query": { "match": { "title": { "query": "brass valve", "operator": "and" } } } }),
        json!({ "query": { "match": { "about": "nitrile glove" } } }),
        json!({ "query": { "term": { "brand": "ajax" } } }),
        json!({ "query": { "match_phrase": { "title": "copper pipe" } } }),
        json!({ "query": { "match_phrase": { "title": { "query": "copper pipe", "slop": 2 } } } }),
        json!({ "query": { "multi_match": { "query": "brass elbow", "fields": ["title^2", "about"] } } }),
        json!({ "query": { "multi_match": {
            "query": "brass elbow", "fields": ["title", "about"], "type": "cross_fields"
        } } }),
        json!({ "query": { "match": { "title": { "query": "valvs glov", "fuzziness": "AUTO" } } } }),
        json!({ "query": { "fuzzy": { "title": { "value": "valvs" } } } }),
        json!({ "query": { "prefix": { "title": { "value": "gl", "rewrite": "top_terms_10" } } } }),
        json!({ "query": { "prefix": { "title": { "value": "gl", "rewrite": "scoring_boolean" } } } }),
        json!({ "query": { "match_phrase_prefix": { "title": { "query": "copper e", "slop": 3 } } } }),
        json!({ "query": { "match_bool_prefix": { "title": "copper e" } } }),
        json!({ "query": { "query_string": { "query": "title:(copper OR brass) AND brand:acme" } } }),
        json!({ "query": { "bool": {
            "must": [matching], "should": [{ "term": { "brand": "bolt" } }, { "match": { "about": "set" } }]
        } } }),
        json!({ "query": matching, "min_score": 1.5 }),
        json!({ "query": matching, "min_score": 1.5, "size": 0 }),
        json!({ "query": matching, "rescore": { "window_size": 20, "query": {
            "rescore_query": { "match": { "about": "copper" } }
        } } }),
        json!({ "query": matching, "sort": ["_score", "_doc"] }),
        json!({ "query": matching, "sort": [{ "brand": "asc" }, "_doc"], "track_scores": true }),
        json!({ "query": { "script_score": {
            "query": matching,
            "script": { "source": "_score * 2 + _termStats.docFreq().getMax()" },
            "min_score": 3
        } } }),
    ];
    let mut whole = Vec::new();
    for body in &bodies {
        let mut body = body.clone();
        if body.get("size").is_none() {
            body["size"] = json!(30);
        }
        let expected = found(&cluster.search("whole", body.clone()).await.unwrap());
        assert!(expected.1 > 3, "{body}");
        let got = found(&cluster.search("parts", body.clone()).await.unwrap());
        assert_eq!(got, expected, "{body}");
        whole.push((body, expected));
    }

    // Slices are parts of the same hits.
    let mut sliced = Vec::new();
    for id in 0..4 {
        let body = json!({ "query": matching, "size": 240, "slice": { "id": id, "max": 4 } });
        let mut request = SearchRequest::from_json(&body).unwrap();
        request.scroll = Some(None);
        let page = cluster.search.open_scroll("parts", &request, &body, &Params::default()).await.unwrap();
        sliced.extend(found(&page).0);
    }
    let all = json!({ "query": matching, "size": 240, "sort": "_doc", "track_scores": true });
    let mut all = found(&cluster.search("whole", all).await.unwrap()).0;
    all.sort_by(|a, b| a.0.cmp(&b.0));
    sliced.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(sliced, all);

    // What explains a score comes to it, and so does a clause with a name.
    let named = json!({ "match": { "title": { "query": "copper pipe", "_name": "copper" } } });
    let body = json!({ "query": named, "explain": true, "size": 5 });
    let mut request = SearchRequest::from_json(&body).unwrap();
    request.named_scores = true;
    for hit in cluster.search.search("parts", &request).await.unwrap().hits {
        let hit = serde_json::to_value(&hit).unwrap();
        let score = |value: &Value| value.as_f64().unwrap() as f32;
        assert_eq!(score(&hit["_explanation"]["value"]), score(&hit["_score"]), "{hit}");
        assert_eq!(score(&hit["matched_queries"]["copper"]), score(&hit["_score"]), "{hit}");
    }

    // Nor does merging change any of it.
    cluster.ingest.force_merge("parts").await.unwrap();
    for (body, expected) in whole {
        assert_eq!(found(&cluster.search("parts", body.clone()).await.unwrap()), expected, "{body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn words_are_chosen_from_all_splits() {
    // Every split has other words near "pump", of which only the most common
    // ones count.
    let mut docs = Vec::new();
    for (word, times) in [("pumb", 1), ("pumc", 2), ("pumd", 6), ("pume", 5), ("pumf", 1), ("pumg", 4)] {
        for i in 0..times {
            docs.push(json!({ "_id": format!("{word}-{i}"), "title": format!("a {word} b") }));
        }
    }
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields(), &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(3).collect();
    index(&cluster, "parts", &fields(), &parts).await;
    let fuzzy = json!({ "value": "pump", "max_expansions": 2 });
    let near = json!({ "query": "pump", "fuzziness": 1, "max_expansions": 3 });
    let begun = json!({ "query": "a pum", "max_expansions": 2 });
    for (query, hits) in [
        (json!({ "fuzzy": { "title": fuzzy } }), 11),
        (json!({ "constant_score": { "filter": { "fuzzy": { "title": fuzzy } } } }), 11),
        (json!({ "match": { "title": near } }), 15),
        (json!({ "match_phrase_prefix": { "title": begun } }), 3),
        (json!({ "prefix": { "title": { "value": "pum", "rewrite": "top_terms_2" } } }), 3),
        (json!({ "prefix": { "title": { "value": "pum", "rewrite": "top_terms_boost_3" } } }), 9),
    ] {
        for body in [
            json!({ "query": query, "size": 50 }),
            json!({ "query": query, "size": 0 }),
            json!({ "query": query, "size": 50, "sort": "_doc" }),
        ] {
            let expected = found(&cluster.search("whole", body.clone()).await.unwrap());
            assert_eq!(expected.1, hits, "{body}");
            assert_eq!(found(&cluster.search("parts", body.clone()).await.unwrap()), expected, "{body}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn indexes_can_be_scored_as_one() {
    // The indexes number their fields differently, and only one has them all.
    let docs = by_topic(90);
    let (some, others) = docs.split_at(30);
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields(), &[&docs]).await;
    index(&cluster, "some", &json!({ "title": { "type": "text" } }), &[some]).await;
    let mut more = fields();
    more["a_first"] = json!({ "type": "text" });
    let parts: Vec<&[Value]> = others.chunks(25).collect();
    index(&cluster, "others", &more, &parts).await;
    for query in [
        json!({ "match": { "title": "copper pipe" } }),
        json!({ "match": { "title": "brass" } }),
        json!({ "match_phrase": { "title": "steel pipe" } }),
        json!({ "multi_match": { "query": "nitrile", "fields": ["title"] } }),
    ] {
        let body = json!({ "query": query, "size": 90 });
        let mut request = SearchRequest::from_json(&body).unwrap();
        let sorted = |response: SearchResponse| {
            let (mut hits, total) = found(&response);
            hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            (hits, total)
        };
        let expected = sorted(cluster.search.search("whole", &request).await.unwrap());
        // Each by itself has other numbers.
        let apart = sorted(cluster.search.search("some,others", &request).await.unwrap());
        assert_ne!(apart, expected, "{body}");
        let across = ("search_type".to_string(), "dfs_query_then_fetch".to_string());
        request.apply(&Params::new([across])).unwrap();
        let together = sorted(cluster.search.search("some,others", &request).await.unwrap());
        assert_eq!(together, expected, "{body}");
    }
}

/// Blocks of postings are skipped by the best score in them, which must not
/// lose hits.
#[tokio::test(flavor = "multi_thread")]
async fn no_best_hit_is_skipped() {
    let mut roll = dice(0x9E37_79B9_7F4A_7C15);
    let words = ["red", "green", "blue", "cat", "dog", "the", "of", "pipe"];
    let text = |roll: &mut dyn FnMut(usize) -> usize, most: usize| {
        let length = 1 + roll(most).min(roll(most));
        let word = |_| words[roll(words.len()).min(roll(words.len()))];
        (0..length).map(word).collect::<Vec<_>>().join(" ")
    };
    let mut docs = Vec::new();
    for i in 0..6000 {
        let mut doc = json!({ "_id": i.to_string(), "all": text(&mut roll, 30) });
        doc["flat"] = json!(text(&mut roll, 60));
        // Few documents have it, and the longer the later they come.
        if roll(9) == 0 {
            doc["some"] = json!(text(&mut roll, 3 + i / 40));
        }
        doc["tags"] = json!([words[roll(3)], words[roll(8)]]);
        docs.push(doc);
    }
    let fields = json!({
        "all": { "type": "text" },
        "some": { "type": "text" },
        "flat": { "type": "text", "norms": false },
        "tags": { "type": "keyword" }
    });
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields, &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(1700).collect();
    index(&cluster, "parts", &fields, &parts).await;
    let mut queries = Vec::new();
    for field in ["all", "some", "flat"] {
        for text in ["red", "cat", "pipe", "red pipe", "the dog of", "blue cat dog"] {
            queries.push(json!({ "match": { field: text } }));
            queries.push(json!({ "match": { field: { "query": text, "operator": "and" } } }));
            queries.push(json!({ "match_phrase": { field: text } }));
        }
    }
    let tag = |word: &str| json!({ "term": { "tags": word } });
    queries.push(tag("red"));
    queries.push(json!({ "bool": { "should": [tag("red"), tag("pipe")] } }));
    queries.push(json!({ "bool": { "must": [tag("red"), tag("pipe")] } }));
    queries.push(json!({ "bool": { "should": [tag("green"), { "match": { "all": "pipe" } }] } }));
    queries.push(json!({ "multi_match": {
        "query": "red pipe", "fields": ["all", "some", "flat", "tags"], "type": "most_fields"
    } }));
    for query in queries {
        // With room for every match nothing can be skipped.
        let body = json!({ "query": query, "size": 6000 });
        let (mut all, total) = found(&cluster.search("whole", body).await.unwrap());
        assert_eq!(all.len() as u64, total);
        all.truncate(10);
        for index in ["whole", "parts"] {
            let body = json!({ "query": query, "size": 10, "track_total_hits": false });
            assert_eq!(found(&cluster.search(index, body).await.unwrap()).0, all, "{index}: {query}");
        }
    }
}
