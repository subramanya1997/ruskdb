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
    let least = json!({ "function_score": {
        "query": matching,
        "functions": [{ "weight": 2, "filter": { "term": { "brand": "acme" } } }],
        "min_score": 2.5
    } });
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
        json!({ "query": { "combined_fields": { "query": "brass elbow", "fields": ["title^2", "about"] } } }),
        json!({ "query": { "more_like_this": {
            "fields": ["title", "about"], "like": ["brass valves for a blue elbow", { "doc": { "about": "copper set" } }],
            "min_term_freq": 1, "min_doc_freq": 2, "max_query_terms": 3
        } } }),
        json!({ "query": { "match": { "title": { "query": "valvs glov", "fuzziness": "AUTO" } } } }),
        json!({ "query": { "fuzzy": { "title": { "value": "valvs" } } } }),
        json!({ "query": { "prefix": { "title": { "value": "gl", "rewrite": "top_terms_10" } } } }),
        json!({ "query": { "prefix": { "title": { "value": "gl", "rewrite": "scoring_boolean" } } } }),
        json!({ "query": { "match_phrase_prefix": { "title": { "query": "copper e", "slop": 3 } } } }),
        json!({ "query": { "match_bool_prefix": { "title": "copper e" } } }),
        json!({ "query": { "query_string": { "query": "title:(copper OR brass) AND brand:acme" } } }),
        json!({ "query": { "query_string": { "query": "coper~ glov* -(set steel) \"copper pipe\"~2^3" } } }),
        json!({ "query": { "query_string": {
            "query": "va* +/b.*s/", "fields": ["title^2", "about"], "rewrite": "scoring_boolean"
        } } }),
        json!({ "query": { "simple_query_string": {
            "query": "valvs~1 | (copper + pi*) -blue", "fields": ["title", "about^0.5"]
        } } }),
        json!({ "query": { "function_score": {
            "query": matching,
            "functions": [{ "weight": 3, "filter": { "match": { "about": "copper" } } },
                          { "script_score": { "script": "1 + 2 * _score" } }]
        } } }),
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
        json!({ "query": least }),
        // Nothing is scored in these, but for the least score.
        json!({ "query": least, "size": 0 }),
        json!({ "query": least, "sort": "_doc" }),
        json!({ "query": { "bool": { "filter": [least] } }, "sort": "_doc" }),
        json!({ "query": { "bool": { "must_not": [least] } }, "sort": "_doc" }),
        json!({ "query": { "match_all": {} }, "post_filter": least, "sort": "_doc" }),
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
async fn least_scores_of_nested_objects_do_not_depend_on_splits() {
    let inner = |doc: Value| json!({ "_id": doc["_id"], "n": [{ "title": doc["title"] }, { "title": doc["about"] }] });
    let docs: Vec<Value> = by_topic(240).into_iter().map(inner).collect();
    let fields = json!({ "n": { "type": "nested", "properties": { "title": { "type": "text" } } } });
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields, &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(40).collect();
    index(&cluster, "parts", &fields, &parts).await;
    let nested = json!({ "nested": { "path": "n", "query": { "function_score": {
        "query": { "match": { "n.title": "copper pipe" } }, "functions": [{ "weight": 1 }], "min_score": 2
    } } } });
    for body in [
        json!({ "query": nested, "size": 240 }),
        json!({ "query": nested, "size": 0 }),
        json!({ "query": { "constant_score": { "filter": nested } }, "size": 240, "sort": "_doc" }),
        json!({ "query": { "bool": { "must_not": [nested] } }, "size": 240, "sort": "_doc" }),
    ] {
        let expected = found(&cluster.search("whole", body.clone()).await.unwrap());
        assert!(expected.1 > 3 && expected.1 < 237, "{body}: {}", expected.1);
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

#[tokio::test(flavor = "multi_thread")]
async fn flags_of_several_indexes_are_counted_together() {
    let doc = |id: usize| json!({ "_id": id.to_string(), "z": 1, "flag": id.is_multiple_of(5) });
    let docs: Vec<Value> = (0..30).map(doc).collect();
    let flag = json!({ "flag": { "type": "boolean" } });
    let cluster = TestCluster::new();
    index(&cluster, "whole", &flag, &[&docs]).await;
    index(
        &cluster,
        "some",
        &json!({ "a": { "type": "text" }, "flag": { "type": "boolean" } }),
        &[&docs[..7]],
    )
    .await;
    index(&cluster, "others", &flag, &[&docs[7..20], &docs[20..]]).await;
    for value in [true, false] {
        let body = json!({ "query": { "term": { "flag": value } }, "size": 30 });
        let mut request = SearchRequest::from_json(&body).unwrap();
        let wanted = found(&cluster.search.search("whole", &request).await.unwrap()).0;
        let across = ("search_type".to_string(), "dfs_query_then_fetch".to_string());
        request.apply(&Params::new([across])).unwrap();
        let hits = found(&cluster.search.search("some,others", &request).await.unwrap()).0;
        assert_eq!(hits.len(), wanted.len());
        assert!(hits.iter().all(|hit| (hit.1 - wanted[0].1).abs() < 1e-6), "{value}: {hits:?} {wanted:?}");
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
        doc["once"] = json!(text(&mut roll, 40));
        doc["bits"] = json!(vec![true; 1 + roll(3)]);
        docs.push(doc);
    }
    let fields = json!({
        "all": { "type": "text" },
        "some": { "type": "text" },
        "flat": { "type": "text", "norms": false },
        "once": { "type": "text", "index_options": "docs" },
        "bits": { "type": "boolean" },
        "tags": { "type": "keyword" }
    });
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields, &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(1700).collect();
    index(&cluster, "parts", &fields, &parts).await;
    let mut queries = Vec::new();
    for field in ["all", "some", "flat", "once"] {
        for text in ["red", "cat", "pipe", "red pipe", "the dog of", "blue cat dog"] {
            queries.push(json!({ "match": { field: text } }));
            queries.push(json!({ "match": { field: { "query": text, "operator": "and" } } }));
            if field != "once" {
                queries.push(json!({ "match_phrase": { field: text } }));
            }
        }
    }
    let tag = |word: &str| json!({ "term": { "tags": word } });
    queries.push(tag("red"));
    queries.push(json!({ "term": { "bits": true } }));
    queries.push(json!({ "bool": { "should": [tag("red"), tag("pipe")] } }));
    queries.push(json!({ "bool": { "must": [tag("red"), tag("pipe")] } }));
    queries.push(json!({ "bool": { "should": [tag("green"), { "match": { "all": "pipe" } }] } }));
    queries.push(json!({ "multi_match": {
        "query": "red pipe", "fields": ["all", "some", "flat", "tags"], "type": "most_fields"
    } }));
    for query in queries {
        // With room for every match nothing can be skipped.
        let body = json!({ "query": query, "size": 6000 });
        let (all, total) = found(&cluster.search("whole", body).await.unwrap());
        assert_eq!(all.len() as u64, total);
        for index in ["whole", "parts"] {
            let body = json!({ "query": query, "size": 10, "track_total_hits": false });
            let best = found(&cluster.search(index, body).await.unwrap()).0;
            assert_eq!(best.len(), all.len().min(10));
            // Scores that are added up in another order may differ a little.
            for (own, first) in best.iter().zip(&all) {
                let (_, score) = all.iter().find(|(id, _)| *id == own.0).unwrap();
                for other in [score, &first.1] {
                    assert!((own.1 - other).abs() <= 1e-5, "{index}: {query}: {own:?} {first:?} {score}");
                }
            }
        }
    }
}

/// What the index does not hold as a word of its own is counted in all
/// splits too.
#[tokio::test(flavor = "multi_thread")]
async fn shingles_are_counted_in_all_splits() {
    let docs = by_topic(200);
    let cluster = TestCluster::new();
    for (name, parts) in [("whole", vec![&docs[..]]), ("parts", docs.chunks(30).collect())] {
        let config = json!({ "name": name, "format": 3,
            "analysis": {
                "filter": {
                    "pairs": { "type": "shingle", "max_shingle_size": 3 },
                    "only": { "type": "shingle", "output_unigrams": false },
                },
                "analyzer": {
                    "pairs": { "tokenizer": "standard", "filter": ["lowercase", "pairs"] },
                    "only": { "tokenizer": "standard", "filter": ["lowercase", "only"] },
                },
            },
            "mapping": { "properties": { "title": {
                "type": "text", "analyzer": "pairs", "fields": { "only": { "type": "text", "analyzer": "only" } }
            } } },
        });
        cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
        for docs in parts {
            cluster.ingest_docs(name, docs).await.unwrap();
        }
    }
    for query in [
        json!({ "match": { "title": "copper pipe elbow" } }),
        json!({ "match": { "title": { "query": "brass valve", "operator": "and" } } }),
        json!({ "match_phrase": { "title": "copper pipe" } }),
        json!({ "match_phrase": { "title": { "query": "nitrile glove", "slop": 2 } } }),
        json!({ "match": { "title": { "query": "coper pipes elbow", "fuzziness": "AUTO" } } }),
        json!({ "match_bool_prefix": { "title": "large blue pi" } }),
        json!({ "match": { "title.only": "copper pipe elbow" } }),
        json!({ "bool": { "should": [
            { "match_phrase": { "title.only": { "query": "copper elbow steel", "slop": 3 } } },
            { "match_phrase": { "title.only": "glove nitrile" } },
        ] } }),
        json!({ "match_bool_prefix": { "title.only": "large blue pi" } }),
        json!({ "term": { "title.only": "copper pipe" } }),
        json!({ "multi_match": { "query": "small copper pipe", "fields": ["title^2", "title.only"] } }),
        json!({ "query_string": { "query": "copper pipe \"brass valves\" -nitrile" } }),
        json!({ "simple_query_string": { "query": "\"blue copper\"~1 | elbow", "fields": ["title*"] } }),
    ] {
        let body = json!({ "query": query, "size": 200 });
        let expected = found(&cluster.search("whole", body.clone()).await.unwrap());
        assert!(expected.1 > 3, "{body}");
        assert_eq!(found(&cluster.search("parts", body.clone()).await.unwrap()), expected, "{body}");
    }
}

/// No shingle begins in one value and ends in the next, and a field without
/// lengths has shingles too. The scores are those of Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn shingles_end_with_the_value_they_are_in() {
    let values = json!([
        ["red apple", "green pear", "big"],
        "red apple green pear",
        ["red", "apple"],
        ["big red apple tree", "", "red apple"],
        ["pear"],
        null,
        "apple tree"
    ]);
    let doc = |(id, value): (usize, &Value)| json!({ "_id": id.to_string(), "title": value, "bare": value, "typed": value });
    let docs: Vec<Value> = values.as_array().unwrap().iter().enumerate().map(doc).collect();
    let field = |more: Value| {
        let mut field = json!({ "type": "text", "analyzer": "pairs", "fields": {
            "only": { "type": "text", "analyzer": "only" }
        } });
        for (option, value) in more.as_object().unwrap() {
            field["fields"]["only"][option] = value.clone();
            field[option] = value.clone();
        }
        field
    };
    let cluster = TestCluster::new();
    for (name, size) in [("whole", 7), ("parts", 2)] {
        let config = json!({ "name": name, "format": 3,
            "analysis": {
                "filter": {
                    "pairs": { "type": "shingle", "max_shingle_size": 3 },
                    "only": { "type": "shingle", "output_unigrams": false },
                },
                "analyzer": {
                    "pairs": { "tokenizer": "standard", "filter": ["pairs"] },
                    "only": { "tokenizer": "standard", "filter": ["only"] },
                },
            },
            "mapping": { "properties": {
                "title": field(json!({})),
                "bare": field(json!({ "norms": false })),
                "typed": { "type": "search_as_you_type" },
            } },
        });
        cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
        for docs in docs.chunks(size) {
            cluster.ingest_docs(name, docs).await.unwrap();
        }
        let pairs = [("0", 0.388458), ("1", 0.3297), ("3", 0.419618)];
        for (query, wanted) in [
            (json!({ "match": { "title": "pear" } }), [("0", 0.728194), ("1", 0.787955), ("4", 1.045311)]),
            (json!({ "match": { "title.only": "red apple" } }), pairs),
            (json!({ "term": { "typed._2gram": "red apple" } }), pairs),
            (json!({ "match": { "bare": "pear" } }), [("0", 1.045311), ("1", 1.045311), ("4", 1.045311)]),
            (
                json!({ "match": { "bare.only": "red apple" } }),
                [("0", 0.472702), ("1", 0.472702), ("3", 0.589989)],
            ),
        ] {
            let mut hits = found(&cluster.search(name, json!({ "query": query })).await.unwrap()).0;
            hits.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(hits.len(), wanted.len(), "{name} {query}");
            for (hit, wanted) in hits.iter().zip(wanted) {
                let same = hit.0 == wanted.0 && (hit.1 - wanted.1).abs() < 1e-5;
                assert!(same, "{name} {query}: {hits:?} and not {wanted:?}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn aggregations_choose_words_among_all_splits() {
    let cluster = TestCluster::new();
    let doc = |word: &str| json!({ "title": word });
    index(&cluster, "i", &fields(), &[&[doc("pumd")], &[doc("pumz")]]).await;
    let first = json!({ "prefix": { "title": { "value": "pum", "rewrite": "top_terms_1" } } });
    let body = json!({ "size": 0, "aggs": {
        "one": { "filter": first },
        "each": { "filters": { "filters": { "first": first, "all": { "match_all": {} } } } },
        "all": { "global": {}, "aggs": { "one": { "filter": first } } },
    } });
    let counts = async || {
        let aggs = cluster.search("i", body.clone()).await.unwrap().aggregations.unwrap();
        ["/one/doc_count", "/each/buckets/first/doc_count", "/all/one/doc_count"]
            .map(|path| aggs.pointer(path).unwrap().as_u64().unwrap())
    };
    for _ in 0..2 {
        assert_eq!(counts().await, [1; 3]);
    }
    // Another word is the first now, and what was found before of no use.
    cluster.ingest_docs("i", &[doc("puma"), doc("puma")]).await.unwrap();
    for _ in 0..2 {
        assert_eq!(counts().await, [2; 3]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_asked_beside_a_query_does_not_move_its_scores() {
    let mut docs = by_topic(90);
    for (i, doc) in docs.iter_mut().enumerate() {
        doc["at"] = json!(format!("2026-01-0{}T00:00:00Z", 1 + i / 30));
    }
    let mut fields = fields();
    fields["at"] = json!({ "type": "date" });
    let config = json!({ "name": "days", "format": 3, "timestamp_field": "at",
        "mapping": { "properties": fields } });
    let cluster = TestCluster::new();
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    for docs in docs.chunks(15) {
        cluster.ingest_docs("days", docs).await.unwrap();
    }
    let query = json!({ "bool": {
        "must": { "match": { "title": "copper pipe" } },
        "filter": { "range": { "at": { "gte": "2026-01-01", "lt": "2026-01-02" } } },
    } });
    let mut body = json!({ "query": query, "size": 30 });
    let alone = found(&cluster.search("days", body.clone()).await.unwrap());
    assert!(alone.1 > 3);
    body["aggs"] = json!({ "all": { "global": {}, "aggs": {
        "gloves": { "filter": { "match": { "title": { "query": "glov", "fuzziness": 2 } } } },
    } } });
    let response = cluster.search("days", body.clone()).await.unwrap();
    assert_eq!(found(&response), alone);
    let aggs = response.aggregations.unwrap();
    assert_eq!(aggs["all"]["doc_count"], 90);
    assert!(aggs["all"]["gloves"]["doc_count"].as_u64().unwrap() > 5);

    // The same explanation, whether the hits are scored or not.
    body["aggs"] =
        json!({ "top": { "top_hits": { "sort": [{ "brand": "asc" }], "explain": true, "size": 3 } } });
    body["size"] = json!(0);
    let aggs = cluster.search("days", body).await.unwrap().aggregations.unwrap();
    for hit in aggs["top"]["hits"]["hits"].as_array().unwrap() {
        let told = hit["_explanation"]["value"].as_f64().unwrap() as f32;
        let id = hit["_id"].as_str().unwrap();
        let (_, score) = alone.0.iter().find(|(own, _)| own == id).unwrap();
        assert!((told - score).abs() < 1e-5, "{id}: {told} {score}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn groups_are_scored_like_the_hits_they_stand_for() {
    let docs = by_topic(90);
    let cluster = TestCluster::new();
    let (some, others) = docs.split_at(30);
    index(&cluster, "some", &fields(), &[some]).await;
    index(&cluster, "others", &fields(), &[others]).await;
    let body = json!({ "query": { "match": { "title": "copper pipe" } }, "size": 3,
        "collapse": { "field": "brand", "inner_hits": { "name": "own", "size": 2 } } });
    let mut request = SearchRequest::from_json(&body).unwrap();
    let across = ("search_type".to_string(), "dfs_query_then_fetch".to_string());
    request.apply(&Params::new([across])).unwrap();
    let hits = cluster.search.search("some,others", &request).await.unwrap().hits;
    assert!(hits.len() > 1);
    for hit in hits {
        let hit = serde_json::to_value(&hit).unwrap();
        let first = &hit["inner_hits"]["own"]["hits"]["hits"][0];
        assert_eq!((&first["_id"], &first["_score"]), (&hit["_id"], &hit["_score"]), "{hit}");
    }
}

/// Documents whose text comes to no words do not make a field longer or
/// shorter on average, nor its words rarer. The scores are those of
/// Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn empty_texts_do_not_count() {
    let texts = json!(["", "red boat", "red", "blue boat lake", "", null, "...", ["", "red red lake"]]);
    let doc = |(i, text): (usize, &Value)| json!({ "_id": i.to_string(), "title": text, "about": text });
    let docs: Vec<Value> = texts.as_array().unwrap().iter().enumerate().map(doc).collect();
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields(), &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(3).collect();
    index(&cluster, "parts", &fields(), &parts).await;
    for (query, wanted) in [
        (json!({ "match": { "title": "red" } }), vec![("2", 0.461579), ("7", 0.448391), ("1", 0.373659)]),
        (
            json!({ "match": { "title": "boat lake" } }),
            vec![("3", 1.219939), ("1", 0.726154), ("7", 0.60997)],
        ),
    ] {
        for index in ["whole", "parts"] {
            let hits = found(&cluster.search(index, json!({ "query": query })).await.unwrap()).0;
            assert_eq!(hits.len(), wanted.len());
            for (hit, wanted) in hits.iter().zip(&wanted) {
                assert!(hit.0 == wanted.0 && (hit.1 - wanted.1).abs() < 1e-5, "{index}: {hits:?}");
            }
        }
    }
    let there = json!({ "query": { "exists": { "field": "title" } }, "size": 0 });
    assert_eq!(found(&cluster.search("parts", there).await.unwrap()).1, 7);
}

/// How long a text is, however it is indexed: without lengths, as one word for
/// each value, or without how often a word is there. The scores are those of
/// Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn lengths_are_those_of_what_is_indexed() {
    let fields = json!({
        "bare": { "type": "text", "norms": false },
        "stop": { "type": "text", "norms": false, "analyzer": "stop" },
        "each": { "type": "text", "analyzer": "keyword" },
        "once": { "type": "text", "index_options": "docs" },
    });
    let docs = [
        json!({ "_id": "0", "bare": "x y", "stop": "the fox", "each": ["a", "a", "b c"], "once": "a a a a b" }),
        json!({ "_id": "1", "bare": "", "stop": "the", "each": "a", "once": "a b c d e" }),
        json!({ "_id": "2", "bare": "!!", "stop": "a the", "once": ["a b", "b a", "a"] }),
        json!({ "_id": "3", "bare": ["", ""], "stop": "fox fox" }),
        json!({ "_id": "4", "bare": ["", "x x"], "once": ["c", "c d"] }),
        json!({ "_id": "5", "each": [] }),
    ];
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields, &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(2).collect();
    index(&cluster, "parts", &fields, &parts).await;
    for (field, text, wanted) in [
        ("bare", "x", vec![("0", 0.2292), ("4", 0.2917)]),
        ("stop", "fox", vec![("0", 0.2111), ("3", 0.2766)]),
        ("each", "a", vec![("0", 0.2198), ("1", 0.2292)]),
        ("each", "b c", vec![("0", 0.5754)]),
        ("once", "a", vec![("0", 0.4015), ("1", 0.2672), ("2", 0.4015)]),
        ("once", "c", vec![("1", 0.5193), ("4", 0.7802)]),
    ] {
        for index in ["whole", "parts"] {
            let request = json!({ "query": { "match": { field: text } } });
            let mut hits = found(&cluster.search(index, request).await.unwrap()).0;
            hits.sort_by(|a, b| a.0.cmp(&b.0));
            let ids = |hit: &(String, f32)| hit.0.clone();
            assert_eq!(
                hits.iter().map(ids).collect::<Vec<_>>(),
                wanted.iter().map(|w| w.0).collect::<Vec<_>>()
            );
            for (hit, wanted) in hits.iter().zip(&wanted) {
                assert!((hit.1 - wanted.1).abs() < 1e-4, "{index} {field}: {text}: {hits:?}");
            }
        }
        // A text without words is a value all the same.
        let there = json!({ "query": { "exists": { "field": "bare" } }, "size": 0 });
        assert_eq!(found(&cluster.search("parts", there).await.unwrap()).1, 5);
    }
}

/// A keyword with several values makes the field longer on average, a value
/// given twice does not. The scores are those of Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn keywords_count_each_value_once() {
    let field = |kind: &str, more: Value| {
        let mut field = json!({ "type": kind });
        field.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        field
    };
    let fields = json!({
        "word": field("keyword", json!({})),
        "keys": field("flattened", json!({})),
        "bare": field("flattened", json!({ "doc_values": false })),
        "text": field("text", json!({ "norms": false })),
        "flag": field("boolean", json!({})),
    });
    let doc = |(id, words): (usize, &[&str])| {
        let keys = json!({ "x": words, "y": "a" });
        let flag = if words.contains(&"b") { json!([true, false, true]) } else { json!(true) };
        json!({ "_id": id.to_string(), "word": words, "keys": keys, "bare": keys, "text": words.join(" "),
                "flag": flag })
    };
    let words: [&[&str]; 5] = [&["a", "b", "c"], &["a"], &["a", "a", "a", "b"], &["d"], &["d", "e"]];
    let mut docs: Vec<Value> = words.into_iter().enumerate().map(doc).collect();
    docs.push(json!({ "_id": "5" }));
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields, &[&docs]).await;
    let parts: Vec<&[Value]> = docs.chunks(2).collect();
    index(&cluster, "parts", &fields, &parts).await;
    let all = |score: f32| vec![("0", score), ("1", score), ("2", score), ("3", score), ("4", score)];
    for (query, mut wanted) in [
        (json!({ "term": { "word": "a" } }), vec![("0", 0.658774), ("1", 0.658774), ("2", 0.658774)]),
        (json!({ "term": { "word": "d" } }), vec![("3", 1.070017), ("4", 1.070017)]),
        (json!({ "term": { "keys.x": "a" } }), vec![("0", 0.731326), ("1", 0.731326), ("2", 0.731326)]),
        (json!({ "term": { "keys": "a" } }), all(0.112004)),
        (json!({ "term": { "bare.x": "a" } }), vec![("0", 0.731326), ("1", 0.731326), ("2", 0.731326)]),
        (json!({ "term": { "bare": "d" } }), vec![("3", 1.126933), ("4", 1.126933)]),
        (json!({ "match": { "text": "a" } }), vec![("0", 0.693815), ("1", 0.693815), ("2", 0.959097)]),
        (json!({ "match": { "text": "d" } }), vec![("3", 1.126933), ("4", 1.126933)]),
        (json!({ "term": { "flag": false } }), vec![("0", 0.99134), ("2", 0.99134)]),
        (json!({ "term": { "flag": true } }), all(0.098528)),
    ] {
        wanted.sort_by(|a, b| a.0.cmp(b.0));
        for index in ["whole", "parts"] {
            let request = json!({ "query": query });
            let mut hits = found(&cluster.search(index, request).await.unwrap()).0;
            hits.sort_by(|a, b| a.0.cmp(&b.0));
            let same = hits.len() == wanted.len()
                && hits
                    .iter()
                    .zip(&wanted)
                    .all(|(hit, wanted)| hit.0 == wanted.0 && (hit.1 - wanted.1).abs() < 1e-5);
            assert!(same, "{index} {query}: {hits:?} and not {wanted:?}");
        }
    }
}

/// Orders with some of the documents as their items, which are in groups
/// of two where they are `packed`.
fn orders(docs: &[Value]) -> Vec<Value> {
    let item = |doc: &Value| {
        let mut item = doc.clone();
        item.as_object_mut().unwrap().remove("_id");
        item
    };
    let packed = |docs: &[Value]| json!({ "in": docs.iter().map(item).collect::<Vec<_>>() });
    let order = |(i, docs): (usize, &[Value])| {
        let (items, packs) = docs.split_at(docs.len() / 2);
        json!({
            "_id": i.to_string(), "title": docs[0]["title"],
            "items": items.iter().map(item).collect::<Vec<_>>(),
            "packs": packs.chunks(2).map(packed).collect::<Vec<_>>(),
        })
    };
    docs.chunks(6).enumerate().map(order).collect()
}

fn fields_of_orders() -> Value {
    json!({
        "title": { "type": "text" },
        "items": { "type": "nested", "properties": fields() },
        "packs": { "type": "nested", "properties": { "in": { "type": "nested", "properties": fields() } } },
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_are_scored_and_chosen_among_those_of_all_splits() {
    let docs = orders(&by_topic(360));
    let cluster = TestCluster::new();
    index(&cluster, "whole", &fields_of_orders(), &[&docs]).await;
    let mut parts: Vec<&[Value]> = docs.chunks(9).collect();
    // One that knows of no objects.
    let without = [json!({ "_id": "none" })];
    parts.insert(2, &without);
    index(&cluster, "parts", &fields_of_orders(), &parts).await;

    let nested = |path: &str, query: Value| {
        json!({ "nested": {
        "path": path, "query": query, "score_mode": "max", "inner_hits": { "size": 2 },
    } })
    };
    let near = json!({ "value": "glov", "fuzziness": 2, "max_expansions": 1 });
    let near = |field: &str| json!({ "fuzzy": { field: near } });
    let mut queries = vec![
        nested("items", json!({ "match": { "items.title": "copper pipe" } })),
        nested("items", json!({ "match_phrase": { "items.title": "copper pipe" } })),
        nested("items", json!({ "term": { "items.brand": "ajax" } })),
        nested(
            "items",
            json!({ "match": { "items.title": { "query": "valvs glov", "fuzziness": "AUTO" } } }),
        ),
        nested("items", near("items.title")),
        nested("packs.in", json!({ "match": { "packs.in.about": "nitrile glove" } })),
        nested("packs", nested("packs.in", json!({ "match": { "packs.in.title": "copper pipe" } }))),
        json!({ "bool": {
            "must": [{ "match": { "title": "copper pipe" } }],
            "should": [nested("items", json!({ "match": { "items.title": "copper pipe" } }))],
        } }),
    ];
    for mode in ["avg", "sum", "min", "none"] {
        let mut query = queries[0].clone();
        query["nested"]["score_mode"] = json!(mode);
        queries.push(query);
    }
    // The scores of the objects that are shown, in all of the sections.
    fn inner(value: &Value, scores: &mut Vec<Value>) {
        let Some(sections) = value["inner_hits"].as_object() else { return };
        for hit in sections.values().flat_map(|section| section["hits"]["hits"].as_array().unwrap()) {
            scores.push(json!([hit["_nested"], hit["_score"]]));
            inner(hit, scores);
        }
    }
    let shown = |response: &SearchResponse| {
        let mut scores = Vec::new();
        for hit in &response.hits {
            inner(&serde_json::to_value(hit).unwrap(), &mut scores);
        }
        scores
    };
    for _ in 0..2 {
        for query in &queries {
            let body = json!({ "query": query, "size": 30 });
            let expected = cluster.search("whole", body.clone()).await.unwrap();
            let got = cluster.search("parts", body.clone()).await.unwrap();
            assert!(expected.total > 3, "{body}");
            assert_eq!(found(&got), found(&expected), "{body}");
            assert_eq!(shown(&got), shown(&expected), "{body}");
            assert!(shown(&got).len() > 3, "{body}");
        }
        let first = near("items.title");
        let sort = json!({ "nested": { "path": "items", "filter": first }, "missing": "_last" });
        let body = json!({ "size": 0, "aggs": { "items": { "nested": { "path": "items" }, "aggs": {
            "near": { "filter": first }, "orders": { "reverse_nested": {}, "aggs": {
                "near": { "filter": { "nested": { "path": "items", "query": first } } },
            } },
        } } } });
        let expected = cluster.search("whole", body.clone()).await.unwrap().aggregations.unwrap();
        assert!(expected["items"]["near"]["doc_count"].as_u64().unwrap() > 3, "{expected}");
        assert_eq!(cluster.search("parts", body).await.unwrap().aggregations.unwrap(), expected);
        let body = json!({ "size": 80, "sort": [{ "items.brand": sort }, { "_doc": "asc" }] });
        let order = async |index| {
            let response = cluster.search(index, body.clone()).await.unwrap();
            let brand = |hit: &ruskdb_search::Hit| (hit.id.clone(), hit.sort[0].clone());
            response.hits.iter().map(brand).filter(|(id, _)| id != "none").collect::<Vec<_>>()
        };
        assert_eq!(order("parts").await, order("whole").await);
        // Merged into one split it is still the same.
        cluster.ingest.force_merge("parts").await.unwrap();
    }
}
