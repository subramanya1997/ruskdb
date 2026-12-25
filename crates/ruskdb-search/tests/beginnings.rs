//! Fields analyzed into the beginnings of their words, which the index holds
//! as whole words.

use ruskdb_common::IndexConfig;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

const TEXTS: [&str; 10] = [
    "boat",
    "boats of",
    "red boat",
    "boatsman red",
    "sea",
    "red boat of the sea",
    "big red",
    "a fishing boat",
    "Boatsmanships",
    "ship in the red sea",
];

/// The words of a query are cut as well in `short`, and those of `same` have
/// synonyms.
async fn index() -> TestCluster {
    let cut = |min: u32, max: u32| json!({ "type": "edge_ngram", "min_gram": min, "max_gram": max });
    let analyzer = |last: &str| json!({ "tokenizer": "standard", "filter": ["lowercase", last] });
    let long = |typed: &str| json!({ "type": "text", "analyzer": "long", "search_analyzer": typed });
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "b",
        "format": 3,
        "analysis": {
            "filter": {
                "long": cut(1, 10),
                "short": cut(2, 4),
                "same": { "type": "synonym_graph", "synonyms": ["boat, ship, sea horse"] },
            },
            "analyzer": { "long": analyzer("long"), "short": analyzer("short"), "same": analyzer("same") },
        },
        "mapping": { "properties": {
            "long": long("standard"),
            "same": long("same"),
            "short": { "type": "text", "analyzer": "short" },
        } },
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let doc = |(n, text): (usize, &&str)| json!({ "_id": n.to_string(), "long": text, "short": text, "same": text });
    let docs: Vec<Value> = TEXTS.iter().enumerate().map(doc).collect();
    // Which words there are is known split by split.
    for docs in docs.chunks(4) {
        cluster.ingest_docs("b", docs).await.unwrap();
    }
    cluster
}

/// The documents are those that Elasticsearch 9.6 finds.
#[tokio::test(flavor = "multi_thread")]
async fn every_clause_finds_words_by_their_beginnings() {
    let cluster = index().await;
    let with_boat: &[u64] = &[0, 1, 2, 3, 5, 7, 8];
    let none: &[u64] = &[];
    let clause = |kind: &str, field: &str, body: Value| json!({ kind: { field: body } });
    let term = |field: &str, text: &str| clause("term", field, json!(text));
    let matching = |field: &str, text: &str, edits: u32| {
        clause("match", field, json!({ "query": text, "fuzziness": edits, "operator": "and" }))
    };
    let phrase = |field: &str, text: &str| clause("match_phrase", field, json!(text));
    let intervals = |rule: Value| clause("intervals", "long", rule);
    let spans =
        |clauses: &[Value]| json!({ "span_near": { "clauses": clauses, "slop": 0, "in_order": true } });
    let span = |text: &str| clause("span_term", "long", json!(text));
    let like = |clause: Value| json!({ "span_multi": { "match": clause } });
    for (query, wanted) in [
        (term("long", "bo"), with_boat),
        (term("long", "Bo"), none),
        (term("long", "boatsmansh"), &[8]),
        // No beginning has more letters.
        (term("long", "boatsmanshi"), none),
        (term("short", "b"), none),
        (term("short", "boat"), with_boat),
        (term("short", "boats"), none),
        (clause("term", "long", json!({ "value": "BO", "case_insensitive": true })), with_boat),
        (clause("terms", "long", json!(["bi", "se", "zz"])), &[4, 5, 6, 9]),
        (matching("long", "boatsmanshi", 0), none),
        // Of the typed words those are left out that are too short.
        (matching("short", "boats a", 0), with_boat),
        (matching("long", "baot", 1), with_boat),
        (matching("short", "fisching", 1), &[7]),
        // Only one that is cut into a single beginning has others near it.
        (matching("short", "bi", 1), &[0, 1, 2, 3, 5, 6, 7, 8]),
        (matching("short", "biat", 1), &[6]),
        (phrase("long", "red bo"), &[2, 5]),
        (phrase("long", "bo red"), &[3]),
        (phrase("long", "of the s"), &[5]),
        (phrase("short", "a fish boats"), &[7]),
        (phrase("same", "red ship"), &[2, 5]),
        (phrase("same", "big sh"), none),
        (clause("match_phrase", "long", json!({ "query": "red sea", "slop": 3 })), &[5, 9]),
        (clause("match_phrase_prefix", "long", json!("re b")), &[2, 5]),
        (clause("match_phrase_prefix", "short", json!("boats o")), with_boat),
        (clause("match_bool_prefix", "short", json!("sea b")), &[4, 5, 9]),
        (clause("match_bool_prefix", "long", json!("boatsmanshi")), none),
        (json!({ "query_string": { "query": "\"red bo\"", "fields": ["long"] } }), &[2, 5]),
        (json!({ "simple_query_string": { "query": "\"red bo\" | bi*", "fields": ["long"] } }), &[2, 5, 6]),
        (intervals(json!({ "match": { "query": "re bo", "ordered": true } })), &[2, 5]),
        (intervals(json!({ "match": { "query": "s r", "max_gaps": 1 } })), &[9]),
        (intervals(json!({ "wildcard": { "pattern": "b?a*n" } })), &[3, 8]),
        (intervals(json!({ "fuzzy": { "term": "boatz" } })), with_boat),
        (clause("intervals", "short", json!({ "range": { "gte": "fi", "lt": "of" } })), &[7, 9]),
        (spans(&[span("re"), span("bo")]), &[2, 5]),
        (spans(&[span("boatsmanshi")]), none),
        (spans(&[like(clause("wildcard", "long", json!("b?a*n"))), span("r")]), &[3]),
        (spans(&[like(clause("range", "long", json!({ "gte": "bi", "lt": "boa" }))), span("red")]), &[3, 6]),
        (clause("prefix", "short", json!("b")), &[0, 1, 2, 3, 5, 6, 7, 8]),
        (clause("prefix", "short", json!("boats")), none),
        (clause("wildcard", "long", json!("b*t")), with_boat),
        (clause("wildcard", "short", json!("b???s*")), none),
        (clause("regexp", "long", json!("b.at(s|sm)")), &[1, 3, 8]),
        (clause("fuzzy", "long", json!("boaz")), with_boat),
        (clause("fuzzy", "long", json!({ "value": "sip", "transpositions": false })), &[9]),
        (clause("range", "long", json!({ "gte": "boatsma", "lt": "boatsman" })), &[3, 8]),
        (clause("range", "short", json!({ "gt": "red" })), &[4, 5, 9]),
    ] {
        let answer = cluster.search("b", json!({ "query": query, "size": 20 })).await.unwrap();
        let mut found: Vec<u64> = answer.hits.iter().map(|hit| hit.id.parse().unwrap()).collect();
        found.sort_unstable();
        assert_eq!(found, wanted, "{query}");
        let counted = cluster.search("b", json!({ "query": query, "size": 0 })).await.unwrap();
        assert_eq!(counted.total, wanted.len() as u64, "{query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn words_are_marked_as_a_whole() {
    let cluster = index().await;
    for (query, marked) in [
        (json!({ "match_phrase": { "long": "red bo" } }), "<em>red boat</em> of the sea"),
        (json!({ "term": { "long": "se" } }), "red boat of the <em>sea</em>"),
        (json!({ "wildcard": { "long": "b?a" } }), "red <em>boat</em> of the sea"),
        (json!({ "fuzzy": { "long": "boaz" } }), "red <em>boat</em> of the sea"),
    ] {
        let query = json!({ "bool": { "must": query, "filter": { "ids": { "values": ["5"] } } } });
        let request = json!({ "query": query, "highlight": { "fields": { "long": {} } } });
        let answer = cluster.search("b", request).await.unwrap();
        let highlight = json!(answer.hits[0].highlight);
        assert_eq!(highlight, json!({ "long": [marked] }), "{query}");
    }
}
