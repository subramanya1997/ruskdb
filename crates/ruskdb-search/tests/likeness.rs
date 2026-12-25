//! `more_like_this`: what is like some texts and documents. The rows are what
//! Elasticsearch 9.6 answers, on one shard.

use ruskdb_common::CURRENT_FORMAT;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

/// Two indexes of the same mapping. The documents are written in several
/// steps, as the words are chosen by how common they are in all splits.
async fn indexes() -> TestCluster {
    let english = json!({ "en": { "type": "text", "analyzer": "english" } });
    let properties = json!({
        "b": { "type": "text", "fields": english },
        "a": { "type": "text" },
        "k": { "type": "keyword" },
        "n": { "type": "long" },
    });
    let ours = vec![
        json!({ "_id": "0", "b": "red boat sails", "k": "boat" }),
        json!({ "_id": "1", "b": "blue boat", "n": 3 }),
        json!({ "_id": "2", "b": "blue sea sky", "a": "boat" }),
        json!({ "_id": "3", "b": "red tree ship" }),
        json!({ "_id": "4", "b": "sky sky blue", "k": "boat" }),
        json!({ "_id": "5", "b": "ships", "a": "red boat boat" }),
        json!({ "_id": "6", "b": "sea" }),
    ];
    let others = vec![json!({ "_id": "0", "b": "blue sky boat" }), json!({ "_id": "1", "b": "red" })];
    let cluster = TestCluster::new();
    for (name, docs) in [("like", ours), ("other", others)] {
        let config = json!({
            "name": name,
            "format": CURRENT_FORMAT,
            "mapping": { "properties": properties },
        });
        cluster.create_index(serde_json::from_value(config).unwrap()).await;
        for docs in docs.chunks(3) {
            cluster.ingest_docs(name, docs).await.unwrap();
        }
    }
    cluster
}

/// A clause that also chooses words that are there once.
fn clause(fields: &[&str], like: Value, options: Value) -> Value {
    let mut clause = json!({ "like": like, "min_term_freq": 1, "min_doc_freq": 1 });
    let clause_options = clause.as_object_mut().unwrap();
    if !fields.is_empty() {
        clause_options.insert("fields".into(), json!(fields));
    }
    clause_options.extend(options.as_object().unwrap().clone());
    json!({ "more_like_this": clause })
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_found_by_the_words_that_tell_most() {
    let cluster = indexes().await;
    let any = |mut options: Value| {
        options["minimum_should_match"] = json!(1);
        options
    };
    let none = || json!({});
    let red_boat = json!({ "doc": { "a": "red boat", "b": "red boat" } });
    for (query, wanted) in [
        (
            clause(&["b"], "a blue boat on the sea".into(), none()),
            vec![(0, 1.0313), (1, 2.0971), (2, 1.7643), (4, 0.733), (6, 1.5108)],
        ),
        (
            clause(&["b", "a"], json!(["red boat", "sky"]), any(none())),
            vec![(0, 2.0626), (1, 1.2258), (2, 1.0313), (3, 1.0313), (4, 1.4701)],
        ),
        (
            clause(&["b.en"], "ship boats".into(), none()),
            vec![(0, 1.0313), (1, 1.2258), (3, 1.0313), (5, 1.5108)],
        ),
        (
            clause(&["b.en"], "ship boats".into(), json!({ "analyzer": "standard" })),
            vec![(3, 1.0313), (5, 1.5108)],
        ),
        (clause(&["b"], json!({ "_id": "0" }), none()), vec![(1, 1.2258), (3, 1.0313)]),
        (
            clause(&["b"], json!({ "_id": "0" }), json!({ "include": true })),
            vec![(0, 3.5468), (1, 1.2258), (3, 1.0313)],
        ),
        (clause(&[], json!([{ "_id": "1" }, { "_id": "4" }]), none()), vec![(0, 2.2449), (2, 3.5286)]),
        (
            clause(&[], json!({ "_id": "1", "fields": ["b.en"] }), none()),
            vec![(0, 1.0313), (2, 0.733), (4, 0.733)],
        ),
        (
            clause(
                &["b"],
                json!({ "_index": "other", "_id": "0" }),
                json!({ "include": true, "minimum_should_match": "60%" }),
            ),
            vec![(0, 1.0313), (1, 2.0971), (2, 1.7643), (4, 2.2031)],
        ),
        (clause(&["b"], json!([{ "_id": "99" }, "tree"]), none()), vec![(3, 1.4842)]),
        (
            clause(&["b"], json!({ "doc": { "b": "sky ship", "a": "red" }}), any(none())),
            vec![(2, 2.0626), (3, 2.5155), (4, 2.9402), (5, 2.0863)],
        ),
        (
            clause(&["b"], "blue sky".into(), any(json!({ "boost_terms": 2 }))),
            vec![(1, 1.7425), (2, 3.879), (4, 4.9058)],
        ),
        (
            clause(&["b"], "sky sky blue boat".into(), json!({ "min_term_freq": 2 })),
            vec![(2, 1.0313), (4, 1.4701)],
        ),
        (
            clause(&["b"], "sky sky blue boat".into(), json!({ "max_query_terms": 1 })),
            vec![(2, 1.0313), (4, 1.4701)],
        ),
        (
            clause(&["b"], "red sea blue".into(), json!({ "min_doc_freq": 3 })),
            vec![(1, 0.8712), (2, 0.733), (4, 0.733)],
        ),
        (
            clause(&["b"], "red sea blue".into(), json!({ "max_doc_freq": 2 })),
            vec![(0, 1.0313), (2, 1.0313), (3, 1.0313), (6, 1.5108)],
        ),
        (
            clause(&["b"], "red sea blue".into(), json!({ "min_word_length": 4 })),
            vec![(1, 0.8712), (2, 0.733), (4, 0.733)],
        ),
        (
            clause(&["b"], "red sea blue".into(), json!({ "max_word_length": 3 })),
            vec![(0, 1.0313), (2, 1.0313), (3, 1.0313), (6, 1.5108)],
        ),
        (
            clause(&["b"], "red sea blue".into(), json!({ "stop_words": ["sea", "blue"] })),
            vec![(0, 1.0313), (3, 1.0313)],
        ),
        (
            clause(&["b"], "blue sky".into(), json!({ "unlike": "sky" })),
            vec![(1, 0.8712), (2, 0.733), (4, 0.733)],
        ),
        (
            clause(&["b"], "blue sky".into(), any(json!({ "unlike": { "_id": "2" }}))),
            vec![(1, 0.8712), (2, 1.7643), (4, 2.2031)],
        ),
        (
            clause(&["b"], json!({ "_id": "2" }), any(json!({ "unlike": { "_id": "1" }}))),
            vec![(4, 1.4701), (6, 1.5108)],
        ),
        (
            clause(&["a", "b"], red_boat, any(json!({ "unlike": "red" }))),
            vec![(0, 4.1252), (1, 2.4517), (2, 0.2292), (3, 2.0626), (5, 0.2198)],
        ),
        (clause(&["k"], json!({ "_id": "0" }), none()), vec![(4, 0.1823)]),
        (
            clause(&["b", "n"], "blue".into(), json!({ "fail_on_unsupported_field": false })),
            vec![(1, 0.8712), (2, 0.733), (4, 0.733)],
        ),
        (clause(&["b"], "blue".into(), json!({ "boost": 3 })), vec![(1, 2.6137), (2, 2.1989), (4, 2.1989)]),
        (clause(&["nope", "b"], json!({ "_id": "1" }), none()), vec![(0, 1.0313), (2, 0.733), (4, 0.733)]),
    ] {
        let request = json!({ "query": query, "size": 20 });
        let answer = cluster.search("like", request).await.unwrap();
        let mut found: Vec<(usize, f32)> =
            answer.hits.iter().map(|hit| (hit.id.parse().unwrap(), hit.score.unwrap())).collect();
        found.sort_by_key(|(id, _)| *id);
        let near = |(a, b): (&(usize, f32), &(usize, f32))| a.0 == b.0 && (a.1 - b.1).abs() < 2e-4;
        assert!(found.len() == wanted.len() && found.iter().zip(&wanted).all(near), "{query}: {found:?}");
    }
}

/// Without the name of an index, each is about a document of its own.
#[tokio::test(flavor = "multi_thread")]
async fn several_indexes_are_compared_with_their_own_documents() {
    let cluster = indexes().await;
    let found = async |like: Value, options: Value| {
        let request = json!({ "query": clause(&["b"], like, options), "size": 20 });
        let answer = cluster.search("like,other", request).await.unwrap();
        let mut found: Vec<String> =
            answer.hits.iter().map(|hit| format!("{}/{}", hit.index, hit.id)).collect();
        found.sort();
        found.join(" ")
    };
    let any = json!({ "minimum_should_match": 1 });
    assert_eq!(found(json!({ "_id": "0" }), any.clone()).await, "like/1 like/3");
    assert_eq!(found(json!({ "_id": "3" }), any.clone()).await, "like/0");
    assert_eq!(found(json!({ "_id": "0", "_index": "other" }), any).await, "like/1 like/2 like/4");
}

#[tokio::test(flavor = "multi_thread")]
async fn likeness_is_refused_for_the_reasons_elasticsearch_has() {
    let cluster = indexes().await;
    for (clause, why) in [
        (json!({ "like": "a" }), "cannot infer the field to analyze the free text"),
        (json!({ "fields": [], "like": "a" }), "more_like_this requires 'fields' to be non-empty"),
        (json!({ "fields": ["b"] }), "more_like_this requires 'like' to be specified"),
        (json!({ "fields": ["b"], "like": [] }), "more_like_this requires 'like' to be specified"),
        (json!({ "fields": ["b"], "like": "a", "foo": 1 }), "[mlt] query does not support [foo]"),
        (
            json!({ "fields": ["b"], "like": "a", "max_query_terms": 0 }),
            "'maxQueryTerms' to be greater than 0",
        ),
        (json!({ "fields": ["n"], "like": "a" }), "more_like_this only supports text/keyword fields: [n]"),
        (json!({ "fields": ["nope"], "like": "a" }), "No analyzer configured for field nope"),
        (json!({ "fields": ["b"], "like": { "_id": "1", "x": 1 } }), "unknown field [x]"),
        (
            json!({ "fields": ["b"], "like": { "_id": "1", "doc": {} } }),
            "either [id] or [doc] can be specified",
        ),
        (json!({ "fields": ["b"], "like": {} }), "neither [id] nor [doc] is specified!"),
        (json!({ "fields": ["b"], "like": [["a"]] }), "should either be a string or an object"),
    ] {
        let request = json!({ "query": { "more_like_this": clause } });
        let refused = format!("{:?}", cluster.search("like", request).await.unwrap_err());
        assert!(refused.contains(why), "{clause}: {refused}");
    }
    let many: Vec<Value> = (0..101).map(|n| json!({ "_id": n.to_string() })).collect();
    let request = json!({ "query": clause(&["b"], json!(many), json!({})) });
    let refused = format!("{:?}", cluster.search("like", request).await.unwrap_err());
    assert!(refused.contains("more than 100 documents"), "{refused}");
}

/// The words it may have been, not only those that were chosen.
#[tokio::test(flavor = "multi_thread")]
async fn words_that_are_alike_are_marked() {
    let cluster = indexes().await;
    let like = clause(&["b"], json!(["a red ship", { "_id": "0" }]), json!({ "unlike": "ship" }));
    let request = json!({ "query": like, "highlight": { "fields": { "b": {} } } });
    let answer = cluster.search("like", request).await.unwrap();
    let mut marked: Vec<Value> = answer.hits.iter().map(|hit| json!(hit.highlight)["b"][0].clone()).collect();
    marked.sort_by_key(Value::to_string);
    assert_eq!(marked, ["<em>red</em> tree ship", "blue <em>boat</em>"]);
}
