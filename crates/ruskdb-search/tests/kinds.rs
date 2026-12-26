//! Clauses on fields that are neither plain words nor single values. What
//! is found and how it scores is what Elasticsearch 9.6 says.

use ruskdb_common::{CURRENT_FORMAT, Error, IndexConfig, Mapping};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn index(properties: Value, docs: &[Value]) -> TestCluster {
    let mapping = Mapping::from_request(&json!({ "properties": properties })).unwrap();
    let mut config = IndexConfig { name: "k".into(), mapping, format: CURRENT_FORMAT, ..Default::default() };
    config.settle();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let named = |(n, doc): (usize, &Value)| {
        let mut doc = doc.clone();
        doc["_id"] = n.to_string().into();
        doc
    };
    let docs: Vec<Value> = docs.iter().enumerate().map(named).collect();
    cluster.ingest_docs("k", &docs).await.unwrap();
    cluster
}

/// The documents that `query` finds, in order, and their scores.
async fn found(cluster: &TestCluster, query: Value) -> Vec<(usize, f32)> {
    let answer = cluster.search("k", json!({ "query": query.clone(), "size": 100 })).await;
    let answer = answer.unwrap_or_else(|error| panic!("{query}: {error}"));
    let mut found: Vec<_> =
        answer.hits.iter().map(|hit| (hit.id.parse().unwrap(), hit.score.unwrap())).collect();
    found.sort_by_key(|(id, _)| *id);
    // The count may come from elsewhere than the hits.
    let counted = cluster.search("k", json!({ "query": query.clone(), "size": 0 })).await.unwrap();
    assert_eq!(counted.total as usize, found.len(), "{query}");
    found
}

async fn ids(cluster: &TestCluster, query: Value) -> Vec<usize> {
    found(cluster, query).await.into_iter().map(|(id, _)| id).collect()
}

async fn refusal(cluster: &TestCluster, request: Value) -> String {
    match cluster.search("k", request.clone()).await {
        Err(Error::Problem(problem)) => match problem.cause {
            Some(cause) => cause.reason,
            None => problem.reason,
        },
        Err(Error::InvalidRequest(reason)) => reason,
        other => panic!("{request}: {:?}", other.map(|answer| answer.total)),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bytes_are_kept_and_not_searched() {
    let docs = [
        json!({ "b": "U29tZQ==", "s": "U29tZQ==", "d": ["U29tZQ==", "AAAA", "U29t\nZQ=="] }),
        json!({ "b": 5, "d": "" }),
        json!({ "b": null, "d": null, "s": null }),
    ];
    let properties = json!({
        "b": { "type": "binary" }, "s": { "type": "binary", "store": true },
        "d": { "type": "binary", "doc_values": true }, "t": { "type": "text" },
    });
    let cluster = index(properties, &docs).await;
    for (field, wanted) in [("b", vec![]), ("s", vec![0]), ("d", vec![0, 1])] {
        assert_eq!(ids(&cluster, json!({ "exists": { "field": field } })).await, wanted, "{field}");
    }
    let request = json!({ "docvalue_fields": ["d"], "sort": ["_doc"] });
    let answer = cluster.search("k", request).await.unwrap();
    let shown: Vec<Value> = answer.hits.iter().map(|hit| json!(hit.fields)["d"].clone()).collect();
    assert_eq!(shown, [json!(["AAAA", "U29tZQ=="]), json!([""]), Value::Null]);
    // Without a field, they are passed over.
    assert_eq!(ids(&cluster, json!({ "multi_match": { "query": "AAAA" } })).await, [0; 0]);
    for (query, why) in [
        (json!({ "term": { "d": "AAAA" } }), "Binary fields do not support searching"),
        (json!({ "terms": { "b": ["AAAA"] } }), "Binary fields do not support searching"),
        (json!({ "range": { "d": { "gte": "A" } } }), "of type [binary] does not support range queries"),
        (json!({ "match": { "b": "AAAA" } }), "of type [binary] does not support match queries"),
        (json!({ "match_phrase": { "b": "A" } }), "of type [binary] does not support match_phrase queries"),
        (json!({ "prefix": { "d": "A" } }), "not on [d] which is of type [binary]"),
    ] {
        let reason = refusal(&cluster, json!({ "query": query })).await;
        assert!(reason.contains(why), "{query}: {reason}");
    }
    for (request, why) in [
        (json!({ "docvalue_fields": ["b"] }), "Can't load fielddata on [b]"),
        (json!({ "sort": ["b"] }), "Can't load fielddata on [b]"),
        (json!({ "sort": ["d"] }), "is not supported yet"),
        (json!({ "collapse": { "field": "d" } }), "collapse is not supported for the field [d]"),
        (json!({ "aggs": { "a": { "value_count": { "field": "d" } } } }), "is not supported yet"),
        (
            json!({ "aggs": { "t": { "missing": { "field": "none" }, "aggs": { "a": { "cardinality": { "field": "d" } } } } } }),
            "of the field [d] of type [binary] is not supported yet",
        ),
        (
            json!({ "aggs": { "a": { "max": { "field": "d" } } } }),
            "Field [d] of type [binary] is not supported for aggregation [max]",
        ),
    ] {
        let reason = refusal(&cluster, request.clone()).await;
        assert!(reason.contains(why), "{request}: {reason}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn words_that_only_match_all_count_the_same() {
    let docs = [
        json!({ "m": "the quick brown fox" }),
        json!({ "m": ["fox trot", "the the the"] }),
        json!({ "m": "" }),
        json!({}),
    ];
    let cluster = index(json!({ "m": { "type": "match_only_text" } }), &docs).await;
    for (query, wanted) in [
        (json!({ "match": { "m": "the fox" } }), vec![(0, 2.0), (1, 2.0)]),
        (json!({ "match": { "m": "quick trot fox" } }), vec![(0, 2.0), (1, 2.0)]),
        (json!({ "match": { "m": { "query": "fax", "fuzziness": 1 } } }), vec![(0, 1.0), (1, 1.0)]),
        (json!({ "match_phrase": { "m": "quick brown" } }), vec![(0, 1.0)]),
        (json!({ "match_phrase": { "m": { "query": "quick fox", "slop": 1 } } }), vec![(0, 1.0)]),
        (json!({ "match_phrase_prefix": { "m": "quick bro" } }), vec![(0, 1.0)]),
        (json!({ "match_bool_prefix": { "m": "quick bro" } }), vec![(0, 2.0)]),
        (json!({ "term": { "m": "fox" } }), vec![(0, 1.0), (1, 1.0)]),
        (json!({ "fuzzy": { "m": "fax" } }), vec![(0, 1.0), (1, 1.0)]),
        (json!({ "exists": { "field": "m" } }), vec![(0, 1.0), (1, 1.0), (2, 1.0)]),
    ] {
        assert_eq!(found(&cluster, query.clone()).await, wanted, "{query}");
    }
    let reason = refusal(&cluster, json!({ "sort": ["m"] })).await;
    assert_eq!(reason, "match_only_text fields do not support sorting and aggregations");
}

/// Without an index values are found by the column. That scores the same
/// where all documents of a split match and where only some do.
#[tokio::test(flavor = "multi_thread")]
async fn values_outside_of_the_index_score_alike_in_every_split() {
    let properties = json!({
        "f": { "type": "flattened", "index": false }, "k": { "type": "keyword", "index": false },
        "b": { "type": "boolean", "index": false }, "none": { "type": "flattened", "index": false, "doc_values": false },
    });
    let doc = |n: u32, value: &str| json!({ "_id": n.to_string(), "f": { "q": value }, "k": value, "b": value == "1", "none": { "a": value } });
    let cluster = index(properties, &[doc(0, "1"), doc(1, "2")]).await;
    cluster.ingest_docs("k", &[doc(2, "1")]).await.unwrap();
    cluster.ingest_docs("k", &[doc(3, "2")]).await.unwrap();
    for clause in [
        json!({ "term": { "f.q": "1" } }),
        json!({ "match": { "f.q": "1" } }),
        json!({ "term": { "k": "1" } }),
        json!({ "match": { "k": "1" } }),
        json!({ "term": { "b": true } }),
        json!({ "terms": { "b": ["true"] } }),
        json!({ "range": { "b": { "gt": false } } }),
        json!({ "query_string": { "query": "b:true" } }),
    ] {
        assert_eq!(found(&cluster, clause.clone()).await, [(0, 1.0), (2, 1.0)], "{clause}");
        let optional = json!({ "bool": { "must": { "match_all": {} }, "should": clause } });
        let expected = [(0, 2.0), (1, 1.0), (2, 2.0), (3, 1.0)];
        assert_eq!(found(&cluster, optional).await, expected, "{clause}");
    }
    assert!(ids(&cluster, json!({ "exists": { "field": "none.a" } })).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn values_of_keys_are_not_begun() {
    let properties = json!({ "f": { "type": "flattened" }, "k": { "type": "keyword" } });
    let docs =
        [json!({ "f": { "a": "red fox" }, "k": "red fox" }), json!({ "f": { "a": "red" }, "k": "red" })];
    let cluster = index(properties, &docs).await;
    for (field, text, wanted) in
        [("k", "re", vec![0, 1]), ("f", "re", vec![]), ("f.a", "re", vec![]), ("f.a", "red", vec![1])]
    {
        let query = json!({ "match_bool_prefix": { field: text } });
        assert_eq!(ids(&cluster, query).await, wanted, "{field} {text}");
        let query = json!({ "multi_match": { "query": text, "type": "bool_prefix", "fields": [field] } });
        assert_eq!(ids(&cluster, query).await, wanted, "{field} {text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn texts_are_words_in_the_index_and_whole_in_the_column() {
    let docs =
        [json!({ "t": "The Quick fox" }), json!({ "t": ["b a", "a", "b a"] }), json!({ "t": "" }), json!({})];
    let docs: Vec<Value> = docs
        .into_iter()
        .map(|mut doc| {
            // The same without words.
            if let Some(text) = doc.get("t").cloned() {
                doc["c"] = text;
            }
            doc
        })
        .collect();
    let properties = json!({
        "t": { "type": "text", "doc_values": true, "fields": { "w": { "type": "text", "search_analyzer": "simple" } } },
        "c": { "type": "text", "doc_values": true, "index": false },
        "n": { "type": "text", "index": false },
    });
    let cluster = index(properties, &docs).await;
    let request = json!({ "docvalue_fields": ["t"], "sort": [{ "t": "desc" }] });
    let answer = cluster.search("k", request).await.unwrap();
    let shown =
        answer.hits.iter().map(|hit| (hit.id.as_str(), json!(hit.fields)["t"].clone())).collect::<Vec<_>>();
    assert_eq!(
        shown,
        [("1", json!(["a", "b a"])), ("0", json!(["The Quick fox"])), ("2", json!([""])), ("3", Value::Null)]
    );
    // Whole texts, though the dictionary of the field has words.
    let request =
        json!({ "size": 0, "aggs": { "a": { "terms": { "field": "t", "order": { "_key": "asc" } } } } });
    let answer = cluster.search("k", request).await.unwrap().aggregations.unwrap();
    let buckets = answer["a"]["buckets"].as_array().unwrap();
    let keys: Vec<&Value> = buckets.iter().map(|bucket| &bucket["key"]).collect();
    assert_eq!(keys, ["", "The Quick fox", "a", "b a"]);
    for (query, wanted) in [
        (json!({ "match": { "t": "QUICK" } }), vec![0]),
        (json!({ "term": { "t": "The Quick fox" } }), vec![]),
        (json!({ "prefix": { "t": "b a" } }), vec![]),
        // Words from "b" to "g", not texts.
        (json!({ "range": { "t": { "gte": "b", "lt": "g" } } }), vec![0, 1]),
        (json!({ "exists": { "field": "t" } }), vec![0, 1, 2]),
        (json!({ "exists": { "field": "t.w" } }), vec![0, 1, 2]),
        // Here only the whole text is known.
        (json!({ "term": { "c": "The Quick fox" } }), vec![0]),
        (json!({ "terms": { "c": ["a", ""] } }), vec![1, 2]),
        (json!({ "match": { "c": "quick A" } }), vec![1]),
        (json!({ "prefix": { "c": "The Q" } }), vec![0]),
        (json!({ "prefix": { "c": { "value": "the q", "case_insensitive": true } } }), vec![0]),
        (json!({ "wildcard": { "c": "*Quick*" } }), vec![0]),
        (json!({ "regexp": { "c": "[ab ]+" } }), vec![1]),
        (json!({ "exists": { "field": "c" } }), vec![0, 1, 2]),
    ] {
        assert_eq!(ids(&cluster, query.clone()).await, wanted, "{query}");
    }
    for clause in ["match", "term", "prefix"] {
        let reason = refusal(&cluster, json!({ "query": { clause: { "n": "a" } } })).await;
        assert!(reason.contains("Cannot search on field [n] since it is not indexed"), "{clause}: {reason}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_field_finds_what_is_still_being_typed() {
    let docs = [
        json!({ "a": "quick brown fox jumps over" }),
        json!({ "a": "the brown fox was quick" }),
        json!({ "a": ["red", "quick"] }),
    ];
    let cluster = index(json!({ "a": { "type": "search_as_you_type" } }), &docs).await;
    let parts = json!(["a", "a._2gram", "a._3gram"]);
    for (query, wanted) in [
        (json!({ "match": { "a": "quick" } }), vec![0, 1, 2]),
        // One word is no pair.
        (json!({ "match": { "a._2gram": "quick" } }), vec![]),
        (json!({ "match": { "a._2gram": "quick brown fox" } }), vec![0, 1]),
        (json!({ "match": { "a._2gram": { "query": "quick brown fox", "operator": "and" } } }), vec![0]),
        (json!({ "match": { "a._3gram": "quick brown fox" } }), vec![0]),
        (json!({ "match_bool_prefix": { "a._2gram": "fo" } }), vec![]),
        (json!({ "match_bool_prefix": { "a._2gram": "brown fo" } }), vec![0, 1]),
        (json!({ "match_bool_prefix": { "a._3gram": "brown fox w" } }), vec![1]),
        (json!({ "term": { "a._2gram": "fox jumps" } }), vec![0]),
        (json!({ "term": { "a._2gram": "fox" } }), vec![]),
        (json!({ "terms": { "a._2gram": ["fox jumps", "fox was"] } }), vec![0, 1]),
        (json!({ "term": { "a._index_prefix": "fox ju" } }), vec![0]),
        (json!({ "term": { "a._index_prefix": "quick brown fox jumps" } }), vec![]),
        (json!({ "prefix": { "a": "fox ju" } }), vec![0]),
        (json!({ "prefix": { "a._2gram": "quic" } }), vec![0, 1, 2]),
        (json!({ "match_phrase": { "a._2gram": "quick brown fox" } }), vec![0]),
        (json!({ "match_phrase": { "a._2gram": "quick" } }), vec![]),
        (json!({ "match_phrase_prefix": { "a._2gram": "brown fox j" } }), vec![0]),
        (json!({ "exists": { "field": "a._3gram" } }), vec![0, 1, 2]),
        (
            json!({ "multi_match": { "query": "brown fox ju", "type": "bool_prefix", "fields": parts } }),
            vec![0, 1],
        ),
    ] {
        assert_eq!(ids(&cluster, query.clone()).await, wanted, "{query}");
    }
    // What was only begun says nothing about how good a match is.
    let begun = json!({ "match_bool_prefix": { "a._2gram": "brown fo" } });
    assert_eq!(found(&cluster, begun).await, [(0, 1.0), (1, 1.0)]);
    for (query, why) in [
        (json!({ "wildcard": { "a._2gram": "f*" } }), "is not supported yet"),
        (json!({ "match": { "a._2gram": { "query": "brwn fox", "fuzziness": 1 } } }), "is not supported yet"),
        (json!({ "match_phrase": { "a._index_prefix": "a b" } }), "without position data"),
    ] {
        let reason = refusal(&cluster, json!({ "query": query })).await;
        assert!(reason.contains(why), "{query}: {reason}");
    }
    let reason = refusal(&cluster, json!({ "sort": ["a"] })).await;
    assert_eq!(reason, "Fielddata is not supported on field [a] of type [search_as_you_type]");

    let marked = json!({
        "query": { "multi_match": { "query": "brown fox jumps o", "type": "bool_prefix", "fields": parts } },
        "highlight": { "fields": { "a": {}, "a._2gram": {}, "a._3gram": {} } }, "size": 1,
    });
    let hit = cluster.search("k", marked).await.unwrap().hits.remove(0);
    assert_eq!(
        json!(hit.highlight),
        json!({
            "a": ["quick <em>brown</em> <em>fox</em> <em>jumps</em> over"],
            "a._2gram": ["quick <em>brown fox jumps</em> over"],
            "a._3gram": ["quick <em>brown fox jumps</em> over"],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_keyword_may_take_every_word_of_a_query_for_a_value() {
    let docs = [
        json!({ "k": ["quick", "brown fox"], "w": ["quick", "brown fox"] }),
        json!({ "k": "fox", "w": "fox" }),
    ];
    let properties = json!({
        "k": { "type": "keyword", "split_queries_on_whitespace": true }, "w": { "type": "keyword" },
    });
    let cluster = index(properties, &docs).await;
    for (query, wanted) in [
        (json!({ "match": { "k": "quick  fox" } }), vec![0, 1]),
        (json!({ "match": { "k": { "query": "quick fox", "operator": "and" } } }), vec![]),
        (json!({ "match": { "k": "brown fox" } }), vec![1]),
        (json!({ "match": { "w": "brown fox" } }), vec![0]),
        (json!({ "term": { "k": "brown fox" } }), vec![0]),
        (json!({ "match": { "k": " " } }), vec![]),
    ] {
        assert_eq!(ids(&cluster, query.clone()).await, wanted, "{query}");
    }
}

/// The documents are those that Elasticsearch 9.6 finds.
#[tokio::test(flavor = "multi_thread")]
async fn words_that_a_text_ends_after_are_whole() {
    let mapping = json!({
        "t": { "type": "text" },
        "en": { "type": "text", "analyzer": "english" },
        "typed": { "type": "search_as_you_type" },
    });
    let docs = ["boat", "boats", "red boat", "boatsman red"];
    let docs = docs.map(|text| json!({ "t": text, "en": text, "typed": text }));
    let cluster = index(mapping, &docs).await;
    for (field, text, wanted) in [
        ("t", "boat", &[0, 1, 2, 3][..]),
        ("t", "boat ", &[0, 2]),
        ("t", "boat!", &[0, 2]),
        ("en", "boat", &[0, 1, 2, 3]),
        ("en", "boat the", &[0, 1, 2]),
        ("typed", "boat ", &[0, 2]),
        ("typed._2gram", "red boat ", &[2]),
        ("typed._2gram", "red bo ", &[]),
    ] {
        let query = json!({ "match_bool_prefix": { field: text } });
        assert_eq!(ids(&cluster, query.clone()).await, wanted, "{query}");
        let query = json!({ "multi_match": { "query": text, "fields": [field], "type": "bool_prefix" } });
        assert_eq!(ids(&cluster, query.clone()).await, wanted, "{query}");
    }
    let whole = json!({ "match_phrase_prefix": { "t": "boat " } });
    assert_eq!(ids(&cluster, whole).await, [0, 1, 2, 3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phrase_without_words_adds_nothing() {
    let mapping = json!({ "log": { "type": "match_only_text" }, "t": { "type": "text" } });
    let docs = ["red boat", "red", "boat"].map(|text| json!({ "log": text, "t": text }));
    let cluster = index(mapping, &docs).await;
    for kind in ["query_string", "simple_query_string"] {
        for fields in [json!(["log"]), json!(["t"]), json!(["log", "t"])] {
            let asked = |text: &str| json!({ kind: { "query": text, "fields": fields } });
            assert_eq!(ids(&cluster, asked("red \"\"")).await, [0, 1], "{kind} {fields}");
            assert_eq!(ids(&cluster, asked("\"!!\" red")).await, [0, 1], "{kind} {fields}");
            assert_eq!(ids(&cluster, asked("\"!!\"")).await, [0; 0], "{kind} {fields}");
        }
    }
    let all = json!({ "match_phrase": { "log": { "query": "!!", "zero_terms_query": "all" } } });
    assert_eq!(ids(&cluster, all).await, [0, 1, 2]);
}

/// All that is indexed of a value is in one place, so no word of it follows
/// another. That is nothing to refuse a phrase for.
#[tokio::test(flavor = "multi_thread")]
async fn phrases_in_fields_analyzed_whole_find_nothing() {
    let analysis = json!({
        "filter": {
            "begin": { "type": "edge_ngram", "min_gram": 1, "max_gram": 10 },
            "same": { "type": "synonym_graph", "synonyms": ["boat, sea horse"] },
        },
        "analyzer": {
            "whole": { "tokenizer": "keyword", "filter": ["lowercase"] },
            "begun": { "tokenizer": "keyword", "filter": ["lowercase", "begin"] },
            "same": { "tokenizer": "standard", "filter": ["lowercase", "same"] },
        },
    });
    let field =
        |name: &str, typed: &str| json!({ "type": "text", "analyzer": name, "search_analyzer": typed });
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "k",
        "format": CURRENT_FORMAT,
        "analysis": analysis,
        "mapping": { "properties": {
            "t": { "type": "text" },
            "whole": field("whole", "standard"),
            "begun": field("begun", "standard"),
            "same": field("whole", "same"),
            "often": { "type": "text", "index_options": "freqs" },
        } },
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let doc = |(n, text): (usize, &str)| json!({ "_id": n.to_string(), "t": text, "whole": text, "begun": text, "same": text, "often": text });
    let docs: Vec<Value> = ["boat", "red boat", "big red boat"].into_iter().enumerate().map(doc).collect();
    cluster.ingest_docs("k", &docs).await.unwrap();
    for field in ["whole", "begun", "same"] {
        for (query, wanted) in [
            (json!({ "match_phrase": { field: "red boat" } }), &[][..]),
            (json!({ "match_phrase": { field: { "query": "red boat", "slop": 2 } } }), &[]),
            (json!({ "match_phrase": { field: "boat" } }), &[0]),
            (json!({ "intervals": { field: { "match": { "query": "boat" } } } }), &[0]),
            (json!({ "query_string": { "query": "\"red boat\" big", "fields": ["t", field] } }), &[1, 2]),
            (
                json!({ "multi_match": { "query": "red boat", "fields": ["t", field], "type": "phrase" } }),
                &[1, 2],
            ),
        ] {
            assert_eq!(ids(&cluster, query.clone()).await, wanted, "{query}");
        }
        let ordered =
            json!({ "intervals": { field: { "match": { "query": "red boat", "ordered": true } } } });
        let refused = refusal(&cluster, json!({ "query": ordered })).await;
        assert!(refused.contains("which are indexed whole, is not supported yet"), "{field}: {refused}");
    }
    let refused = refusal(&cluster, json!({ "query": { "match_phrase": { "often": "red boat" } } })).await;
    assert_eq!(
        refused,
        "failed to create query: field:[often] was indexed without position data; cannot run PhraseQuery"
    );
}

/// Where a text is kept whole it may be empty, and a filter may leave
/// nothing of a word. Both are words like others.
/// As in Elasticsearch 9.6, which counts what Java has for characters.
#[tokio::test(flavor = "multi_thread")]
async fn patterns_may_be_so_long() {
    let properties = json!({ "t": { "type": "text" }, "k": { "type": "keyword" } });
    let cluster = index(properties, &[json!({ "t": "a", "k": "a" })]).await;
    let long = "a".repeat(1001);
    let intervals = |kind: &str| json!({ "intervals": { "t": { kind: { "pattern": long } } } });
    let text = |clause: &str| format!("The length of {clause} has exceeded the allowed maximum of [1000].");
    for (query, wanted) in [
        (json!({ "prefix": { "k": long } }), text("prefix [1001] used in the Prefix Query request")),
        (
            json!({ "prefix": { "k": "😀".repeat(501) } }),
            text("prefix [1002] used in the Prefix Query request"),
        ),
        (json!({ "regexp": { "k": long } }), text("regex [1001] used in the Regexp Query request")),
        (
            json!({ "query_string": { "query": format!("k:/{long}/") } }),
            text("regex [1001] used in the [query_string]"),
        ),
        (intervals("wildcard"), text("[1001] used in the [wildcard] rule of the Intervals Query request")),
        (intervals("regexp"), text("[1001] used in the [regexp] rule of the Intervals Query request")),
    ] {
        let reason = refusal(&cluster, json!({ "query": query })).await;
        assert!(reason.contains(&wanted), "{query}: {reason}");
        // An aggregation tells only what is wrong.
        let reason = refusal(&cluster, json!({ "size": 0, "aggs": { "a": { "filter": query } } })).await;
        assert!(reason.starts_with(&wanted), "{reason}");
    }
    for query in [
        json!({ "prefix": { "k": "a".repeat(1000) } }),
        json!({ "wildcard": { "k": long } }),
        json!({ "query_string": { "query": format!("k:{long}*") } }),
        json!({ "intervals": { "t": { "prefix": { "prefix": long } } } }),
    ] {
        assert!(ids(&cluster, query).await.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_field_that_is_not_indexed_has_what_it_keeps() {
    let kept = |kind: &str, more: Value| {
        let mut field = json!({ "type": kind, "index": false, "store": true });
        field.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        field
    };
    let properties = json!({
        "column": { "type": "keyword", "index": false },
        "text": kept("text", json!({})),
        "bare": kept("text", json!({ "norms": false })),
        "word": kept("keyword", json!({ "doc_values": false })),
        "measured": kept("keyword", json!({ "doc_values": false, "norms": true })),
        "n": kept("long", json!({ "doc_values": false })),
    });
    let names: Vec<String> = properties.as_object().unwrap().keys().cloned().collect();
    let doc = |text: &str| -> Value {
        let value = |name: &String| if name == "n" { json!(1) } else { json!(text) };
        names.iter().map(|name| (name.clone(), value(name))).collect()
    };
    let cluster = index(properties, &[doc("boat"), doc("goat")]).await;

    // By the length it would have, if it was indexed.
    for name in &names {
        let there = if ["text", "measured"].contains(&&**name) { vec![] } else { vec![0, 1] };
        assert_eq!(ids(&cluster, json!({ "exists": { "field": name } })).await, there, "{name}");
    }
    let near = |text: &str| json!({ "fuzzy": { "column": { "value": text, "fuzziness": 1 } } });
    assert_eq!(found(&cluster, near("bat")).await, [(0, 1.0)]);
    assert_eq!(found(&cluster, near("oat")).await, [(0, 1.0), (1, 1.0)]);
    assert!(ids(&cluster, near("bait")).await.is_empty());
}

/// As in Elasticsearch 9.6, but for a `*` alone, which it refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_pattern_finds_fields_by_every_name() {
    let alias = |path: &str| json!({ "type": "alias", "path": path });
    let word = json!({ "type": "keyword" });
    let mut properties = json!({
        "k": word, "other": alias("k"), "o": { "properties": { "a": alias("k"), "n": { "type": "long" } } },
        "p": { "type": "passthrough", "priority": 1, "properties": { "short": word } },
        "f": { "type": "flattened" }, "fa": alias("f"), "sv": { "type": "sparse_vector" }, "sva": alias("sv"),
        "dv": { "type": "dense_vector", "dims": 2, "index": false }, "dva": alias("dv"),
        "unset": { "type": "constant_keyword" },
        "n": { "type": "nested", "properties": { "k": word, "again": alias("n.k") } },
    });
    let docs = [
        json!({ "k": "a" }),
        json!({ "p": { "short": "b" } }),
        json!({ "o": { "n": 1 } }),
        json!({ "f": { "x": "y" } }),
        json!({ "sv": { "a": 1 } }),
        json!({ "dv": [1, 2] }),
        json!({ "n": [{ "k": "c" }] }),
        json!({}),
    ];
    let cluster = index(properties.clone(), &docs).await;
    let all: Vec<usize> = (0..docs.len()).collect();
    let exists = |name: &str| json!({ "exists": { "field": name } });
    for (name, wanted) in [
        ("oth*", vec![0]),
        ("*her", vec![0]),
        ("o*", vec![0, 2]),
        ("o.*", vec![0, 2]),
        ("sh*", vec![1]),
        ("fa*", vec![3]),
        ("sva*", vec![4]),
        ("dva*", vec![5]),
        ("uns*", vec![]),
        ("again*", vec![]),
        ("*", (0..6).collect()),
        ("zz*", vec![]),
        ("_id*", all.clone()),
        ("_ver*", all.clone()),
        ("_version", all.clone()),
        ("_seq_no", all.clone()),
        ("_routing*", vec![]),
    ] {
        assert_eq!(
            found(&cluster, exists(name)).await,
            wanted.into_iter().map(|n| (n, 1.0)).collect::<Vec<_>>(),
            "{name}"
        );
    }
    assert_eq!(ids(&cluster, json!({ "bool": { "must_not": exists("oth*") } })).await, all[1..]);
    let typed = json!({ "query_string": { "query": "_exists_:oth\\*" } });
    assert_eq!(found(&cluster, typed).await, [(0, 1.0)]);
    for name in ["n.a*", "n.k*"] {
        let inside = json!({ "nested": { "path": "n", "query": exists(name) } });
        assert_eq!(ids(&cluster, inside).await, [6], "{name}");
    }
    let reason = refusal(&cluster, json!({ "query": exists("_source") })).await;
    assert_eq!(reason, "The _source field is not searchable");
    let reason = refusal(&cluster, json!({ "query": exists("_field_n*") })).await;
    assert!(reason.contains("Cannot run exists query on"), "{reason}");

    // The same value in every document is in every document.
    properties["unset"]["value"] = "c".into();
    let cluster = index(properties, &docs).await;
    assert_eq!(ids(&cluster, exists("uns*")).await, all);
    assert!(ids(&cluster, json!({ "bool": { "must_not": exists("un*") } })).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_may_be_empty() {
    let (whole, numbers) = (
        ["red", "", "sea red", "sea", "", "red", "big"],
        ["a1 b c3", "x y", "12 34", "12 z 34", "", "z", "1"],
    );
    let config = json!({
        "name": "k",
        "format": CURRENT_FORMAT,
        "mapping": { "properties": {
            "w": { "type": "text", "analyzer": "whole" },
            "n": { "type": "text", "analyzer": "numbers" },
        } },
        "analysis": {
            "filter": { "digits": { "type": "pattern_replace", "pattern": "[^0-9]", "replacement": "" } },
            "analyzer": {
                "whole": { "tokenizer": "keyword", "filter": ["lowercase"] },
                "numbers": { "tokenizer": "whitespace", "filter": ["digits"] },
            },
        },
    });
    let cluster = TestCluster::new();
    cluster.create_index(serde_json::from_value(config).unwrap()).await;
    let docs: Vec<Value> = whole
        .iter()
        .zip(numbers)
        .enumerate()
        .map(|(n, (w, d))| json!({ "_id": n.to_string(), "w": w, "n": d }))
        .collect();
    cluster.ingest_docs("k", &docs).await.unwrap();
    for (query, wanted) in [
        (json!({ "term": { "w": "" } }), vec![(1, 1.1632), (4, 1.1632)]),
        (json!({ "match": { "w": "" } }), vec![(1, 1.1632), (4, 1.1632)]),
        (json!({ "terms": { "w": ["", "sea"] } }), vec![(1, 1.0), (3, 1.0), (4, 1.0)]),
        (json!({ "term": { "w": "red" } }), vec![(0, 1.1632), (5, 1.1632)]),
        (json!({ "match": { "n": "x" } }), vec![(0, 0.3668), (1, 0.6075), (3, 0.3668), (5, 0.5554)]),
        (json!({ "match": { "n": { "query": "12 z", "operator": "and" } } }), vec![(3, 1.2216)]),
        (json!({ "match_phrase": { "n": "12 34" } }), vec![(2, 2.0592)]),
        (json!({ "match_phrase": { "n": "12 z 34" } }), vec![(3, 2.0764)]),
        (
            json!({ "query_string": { "query": "n:q" } }),
            vec![(0, 0.3668), (1, 0.6075), (3, 0.3668), (5, 0.5554)],
        ),
    ] {
        let found = found(&cluster, query.clone()).await;
        let near = |(a, b): (&(usize, f32), &(usize, f32))| a.0 == b.0 && (a.1 - b.1).abs() < 1e-4;
        assert!(found.len() == wanted.len() && found.iter().zip(&wanted).all(near), "{query}: {found:?}");
    }
}

/// The words of a text may have as many bytes as an index takes. Those of
/// older formats leave out longer ones than 255.
#[tokio::test(flavor = "multi_thread")]
async fn long_words_are_found_whole() {
    for format in [2, CURRENT_FORMAT] {
        let text = |analyzer: &str| json!({ "type": "text", "analyzer": analyzer });
        let config = json!({
            "name": "k",
            "format": format,
            "mapping": { "properties": { "whole": text("keyword"), "words": text("whitespace") } },
            // Prefixes may not be that long by themselves.
            "settings": { "max_regex_length": 32_766 },
        });
        let cluster = TestCluster::new();
        cluster.create_index(serde_json::from_value(config).unwrap()).await;
        let texts = ["a".repeat(255), "a".repeat(256), "a".repeat(32_766), "\u{436}".repeat(200)];
        let doc =
            |(n, t): (usize, &String)| json!({ "_id": n.to_string(), "whole": t, "words": format!("{t} b") });
        cluster.ingest_docs("k", &texts.iter().enumerate().map(doc).collect::<Vec<_>>()).await.unwrap();
        let known = |all: &[usize]| -> Vec<usize> {
            all.iter().copied().filter(|n| format == CURRENT_FORMAT || *n == 0).collect()
        };
        for (n, text) in texts.iter().enumerate() {
            // Elasticsearch takes no longer beginnings than this.
            let begins = format == 2 || text.len() <= 1000;
            for kind in ["term", "match", "prefix"].into_iter().filter(|kind| begins || *kind != "prefix") {
                let query = json!({ kind: { "whole": text } });
                let longer: &[usize] = if n < 3 { &[0, 1, 2][n..] } else { &[3] };
                let wanted = if kind == "prefix" { longer } else { &[n] };
                assert_eq!(ids(&cluster, query).await, known(wanted), "{format} {kind} {n}");
            }
        }
        let beginning = "a".repeat(200);
        let like = json!({ "wildcard": { "whole": format!("{beginning}*") } });
        assert_eq!(ids(&cluster, like).await, known(&[0, 1, 2]), "{format}");
        let phrase = json!({ "match_phrase": { "words": format!("{} b", texts[3]) } });
        // Without the word, only the other one is asked for.
        assert_eq!(ids(&cluster, phrase).await, if format == 2 { vec![0, 1, 2, 3] } else { vec![3] });
    }
}

/// Words that lose all their letters are looked for where an index has them.
/// Those of older formats do not.
#[tokio::test(flavor = "multi_thread")]
async fn words_without_letters_are_nowhere_in_older_indexes() {
    for format in [2, CURRENT_FORMAT] {
        let config = json!({
            "name": "k",
            "format": format,
            "mapping": { "properties": {
                "t": { "type": "text", "analyzer": "plain" }, "f": { "type": "text", "analyzer": "sorted" },
            } },
            "analysis": {
                "filter": { "letters": { "type": "pattern_replace", "pattern": "[^a-z]", "replacement": "" } },
                "analyzer": {
                    "plain": { "tokenizer": "whitespace", "filter": ["letters"] },
                    "sorted": { "tokenizer": "whitespace", "filter": ["letters", "fingerprint"] },
                },
            },
        });
        let cluster = TestCluster::new();
        cluster.create_index(serde_json::from_value(config).unwrap()).await;
        let texts = ["rock & roll", "roll rock", "b a", "&"].into_iter().enumerate();
        let docs: Vec<Value> = texts.map(|(n, t)| json!({ "_id": n.to_string(), "t": t, "f": t })).collect();
        cluster.ingest_docs("k", &docs).await.unwrap();
        let is_old = format != CURRENT_FORMAT;
        let all = |query: &str| json!({ "match": { "t": { "query": query, "operator": "and" } } });
        assert_eq!(ids(&cluster, all("rock & roll")).await, if is_old { vec![0, 1] } else { vec![0] });
        let nothing = json!({ "match": { "t": { "query": "&", "zero_terms_query": "all" } } });
        assert_eq!(ids(&cluster, nothing).await, if is_old { vec![0, 1, 2, 3] } else { vec![0, 3] });
        // No word is near one without letters, but such a one is near others.
        let near = |query: &str| json!({ "match": { "t": { "query": query, "fuzziness": 1 } } });
        assert_eq!(ids(&cluster, near("&")).await, if is_old { vec![] } else { vec![0, 3] });
        assert_eq!(ids(&cluster, near("a")).await, if is_old { vec![2] } else { vec![0, 2, 3] });
        // They are not among the words that stand for a whole text.
        for query in ["rock & roll", "& roll & rock"] {
            assert_eq!(ids(&cluster, json!({ "match": { "f": query } })).await, [0, 1], "{format} {query}");
        }
    }
}

/// The empty values of an array are marked like others. The last one is not
/// by the unified highlighter.
#[tokio::test(flavor = "multi_thread")]
async fn empty_values_are_marked() {
    let whole = json!({ "type": "text", "analyzer": "keyword" });
    let kept = json!({ "type": "text", "analyzer": "keyword", "term_vector": "with_positions_offsets" });
    let values = [
        json!(["", "quick fox"]),
        json!(["a", "", "b"]),
        json!(["a", ""]),
        json!([""]),
        json!(["", "", "c"]),
    ];
    let docs = values.map(|values| json!({ "k": values, "w": values, "v": values }));
    let cluster = index(json!({ "k": { "type": "keyword" }, "w": whole, "v": kept }), &docs).await;
    let (none, end) = ("<em></em>", |word: &str| format!("<em>{word}</em>"));
    for field in ["k", "w", "v"] {
        for highlighter in ["unified", "plain", "fvh"] {
            if highlighter == "fvh" && field != "v" {
                continue;
            }
            for fragments in [0, 5] {
                let highlight =
                    json!({ "type": highlighter, "number_of_fragments": fragments, "fields": { field: {} } });
                let request =
                    |query: Value| json!({ "query": query, "highlight": highlight, "sort": ["_doc"] });
                let marked = |answer: ruskdb_search::SearchResponse| -> Vec<Value> {
                    answer
                        .hits
                        .into_iter()
                        .map(|hit| hit.highlight.map_or(json!([]), |all| all[field].clone()))
                        .collect()
                };
                let all = request(json!({ "wildcard": { field: "*" } }));
                let empty = request(json!({ "term": { field: "" } }));
                let all = marked(cluster.search("k", all).await.unwrap());
                let empty = marked(cluster.search("k", empty).await.unwrap());
                // Elasticsearch fails with this one, which is no aim.
                if highlighter == "fvh" {
                    continue;
                }
                let last: &[&str] = if highlighter == "plain" { &[none] } else { &[] };
                assert_eq!(all[0], json!([none, end("quick fox")]), "{highlighter}");
                assert_eq!(all[1], json!([end("a"), none, end("b")]), "{highlighter}");
                assert_eq!(all[2], json!([&[&*end("a")], last].concat()), "{highlighter}");
                assert_eq!(all[3], json!(last), "{highlighter}");
                assert_eq!(all[4], json!([none, none, end("c")]), "{highlighter}");
                assert_eq!(
                    empty,
                    [json!([none]), json!([none]), json!(last), json!(last), json!([none, none])]
                );
            }
        }
    }
}

/// The sets are bitmaps as `roaring_bitmap` makes them, and find what `terms`
/// finds: few numbers, which are looked up, and many, for which each document
/// is looked at, or each number of the index if there is no column.
#[tokio::test(flavor = "multi_thread")]
async fn bitmaps_find_what_lists_of_numbers_find() {
    let number = |kind: &str| json!({ "type": kind });
    let bare = |kind: &str| json!({ "type": kind, "doc_values": false });
    let properties = json!({
        "i": number("integer"), "l": number("long"), "bi": bare("integer"), "bl": bare("long"),
        "set": { "type": "keyword" }, "wi": number("integer"), "wl": number("long"),
    });
    let far = |n: i64| if n % 5 == 0 { n << 33 } else { n };
    let doc = |n: i64| {
        let ints = if n % 4 == 0 { json!([n * 7 % 3000, n]) } else { json!(n * 7 % 3000 - 20) };
        let longs = if n % 6 == 0 { json!([far(n), n]) } else { json!(far(n) - 9) };
        json!({ "i": ints, "bi": ints, "l": longs, "bl": longs })
    };
    let cluster = index(properties, &(0..60).map(doc).collect::<Vec<_>>()).await;
    for docs in (60..2060).map(doc).collect::<Vec<_>>().chunks(1000) {
        cluster.ingest_docs("k", docs).await.unwrap();
    }
    let every = |step: usize, most: i64| (0..most).step_by(step).collect::<Vec<_>>();
    let sets = [
        ("few", vec![0, 7, 21, 1_000_000]),
        ("many", every(3, 3000)),
        ("run", every(1, 3000)),
        ("later", (2500..2900).collect()),
        ("none of them", (50_000..50_500).collect()),
    ];
    for (name, numbers) in &sets {
        let longs: Vec<i64> = numbers.iter().map(|n| far(*n)).collect();
        cluster.ingest_docs("k", &[json!({ "set": name, "wi": numbers, "wl": longs })]).await.unwrap();
    }
    let count = async |query: Value| {
        // Beside another clause, the documents are gone through in jumps.
        let within = json!({ "bool": { "must": [query, { "range": { "i": { "lt": 700 } } }] } });
        let mut answers = Vec::new();
        for query in [query, within] {
            let body = json!({ "query": query, "size": 5000, "_source": false });
            let answer = cluster.search("k", body).await.unwrap();
            assert!(answer.hits.iter().all(|hit| hit.score.unwrap().fract() == 0.0));
            let mut ids: Vec<String> = answer.hits.iter().map(|hit| hit.id.clone()).collect();
            ids.sort();
            answers.push(ids);
        }
        answers
    };
    let mut most = 0;
    for (name, numbers) in &sets {
        let aggs = json!({ "i": { "roaring_bitmap": { "field": "wi" } }, "l": { "roaring_bitmap": { "field": "wl" } } });
        let body = json!({ "size": 0, "query": { "term": { "set": name } }, "aggs": aggs });
        let bitmaps = cluster.search("k", body).await.unwrap().aggregations.unwrap();
        for (field, bitmap) in [("i", "i"), ("bi", "i"), ("l", "l"), ("bl", "l")] {
            let numbers = numbers.iter().map(|n| if bitmap == "l" { far(*n) } else { *n });
            let wanted = count(json!({ "terms": { field: numbers.collect::<Vec<_>>() } })).await;
            let value = &bitmaps[bitmap]["value"];
            let clause = json!({ "bitmap_terms": { "field": field, "value": value } });
            assert!(count(clause).await == wanted, "{name} in {field}");
            most = most.max(wanted[0].len());
        }
    }
    assert!(most > 1500, "{most}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bitmap_has_to_fit_its_field() {
    let properties = json!({
        "i": { "type": "integer" }, "l": { "type": "long" }, "s": { "type": "short" },
        "bare": { "type": "integer", "index": false },
        "n": { "type": "nested", "properties": { "i": { "type": "integer" }, "s": { "type": "short" } } },
    });
    let doc = json!({ "i": 1, "l": 5, "s": 1, "bare": 1, "n": { "i": 1, "s": 1 } });
    let cluster = index(properties, &[doc]).await;
    // One and three, in the format of each width, and the empty ones.
    let (half, whole) = ("OjAAAAEAAAAAAAEAEAAAAAEAAwA=", "AQAAAAAAAAAAAAAAOjAAAAEAAAAAAAEAEAAAAAEAAwA=");
    let clause = |field: &str, value: Value| json!({ "bitmap_terms": { "field": field, "value": value } });
    assert_eq!(found(&cluster, clause("i", json!(half))).await, [(0, 1.0)]);
    assert_eq!(found(&cluster, clause("i", json!(half.trim_end_matches('=')))).await, [(0, 1.0)]);
    assert!(found(&cluster, clause("l", json!(whole))).await.is_empty());
    assert!(found(&cluster, clause("i", json!("OjAAAAAAAAA="))).await.is_empty());
    assert!(found(&cluster, clause("l", json!("AAAAAAAAAAA="))).await.is_empty());
    let boosted = json!({ "bitmap_terms": { "field": "i", "value": half, "boost": 2.5 } });
    assert_eq!(found(&cluster, boosted).await, [(0, 2.5)]);
    // Objects are only looked into from within.
    assert!(found(&cluster, clause("n.i", json!(half))).await.is_empty());
    let within = json!({ "nested": { "path": "n", "query": clause("n.i", json!(half)) } });
    assert_eq!(found(&cluster, within).await, [(0, 1.0)]);
    let unfit = "only supported on [integer] and [long] fields indexed";
    let negative = "OjAAAAEAAAD//wAAEAAAAP//";
    for (clause, why) in [
        (clause("s", json!(half)), unfit),
        (clause("bare", json!(half)), unfit),
        (clause("nowhere", json!(half)), unfit),
        (clause("n.s", json!(half)), unfit),
        (clause("i", json!(whole)), "is not a valid serialized RoaringBitmap"),
        (clause("l", json!(half)), "64-bit RoaringBitmap in the portable format"),
        (clause("i", json!("")), "is not a valid serialized RoaringBitmap"),
        (clause("i", json!("no bitmap!")), "expects a base64-encoded"),
        (clause("i", json!(negative)), "only supports non-negative values (0 to 2147483647)"),
        (clause("i", json!([half])), "unknown token [START_ARRAY] after [value]"),
        (clause("i", json!(null)), "unknown token [VALUE_NULL] after [value]"),
        (json!({ "bitmap_terms": { "field": "i" } }), "requires a [value]"),
        (json!({ "bitmap_terms": { "field": "i", "value": half, "x": 1 } }), "does not support [x]"),
    ] {
        let refusal = refusal(&cluster, json!({ "query": clause })).await;
        assert!(refusal.contains(why), "{clause}: {refusal}");
    }
}

/// With `index_terms` a number is worth as much as it is rare. The documents
/// and all else that is found stay the same.
#[tokio::test(flavor = "multi_thread")]
async fn numbers_can_be_scored_like_words() {
    let properties = json!({ "n": { "type": "integer" }, "t": { "type": "integer", "index_terms": true } });
    let lists =
        [json!(1), json!(2), json!(3), json!(5), json!(8), json!(8), json!(0), json!(9), json!([1, 100])];
    let docs: Vec<Value> = lists.iter().map(|list| json!({ "n": list, "t": list })).collect();
    let cluster = index(properties, &docs).await;
    cluster.ingest_docs("k", &[json!({ "n": -1, "t": -1 }), json!({})]).await.unwrap();
    // Ten documents with eleven numbers, one of them a three.
    let score = 2.069_391;
    for clause in [json!({ "term": { "t": 3 } }), json!({ "match": { "t": 3 } })] {
        let [(2, found)] = found(&cluster, clause.clone()).await[..] else { panic!("{clause}") };
        assert!((found - score).abs() < 1e-5, "{clause}: {found}");
    }
    assert_eq!(found(&cluster, json!({ "term": { "n": 3 } })).await, [(2, 1.0)]);
    for clause in [json!({ "terms": { "t": [3] } }), json!({ "range": { "t": { "gt": 2, "lt": 5 } } })] {
        assert_eq!(found(&cluster, clause).await, [(2, 1.0)]);
    }
}
