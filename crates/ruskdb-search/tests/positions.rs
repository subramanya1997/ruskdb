//! Queries on where words stand: phrases, intervals and spans.

use ruskdb_common::IndexConfig;
use ruskdb_search::Hit;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn index(format: u32, texts: &[Value]) -> TestCluster {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p", "format": format, "mapping": { "properties": { "t": { "type": "text" }, "k": { "type": "keyword" } } }
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let doc = |(n, text): (usize, &Value)| json!({ "_id": n.to_string(), "t": text });
    let docs: Vec<Value> = texts.iter().enumerate().map(doc).collect();
    cluster.ingest_docs("p", &docs).await.unwrap();
    cluster
}

/// The documents that `query` finds with their scores, by id.
async fn scores(cluster: &TestCluster, query: &Value) -> Vec<(usize, f64)> {
    let answer = cluster.search("p", json!({ "query": query, "size": 1000 })).await.unwrap();
    let scored = |hit: &Hit| (hit.id.parse().unwrap(), f64::from(hit.score.unwrap()));
    let mut found: Vec<(usize, f64)> = answer.hits.iter().map(scored).collect();
    found.sort_by_key(|(id, _)| *id);
    found
}

fn same(found: &[(usize, f64)], wanted: &[(usize, f64)]) -> bool {
    let near = |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() < 1e-4 * b.1;
    found.len() == wanted.len() && found.iter().zip(wanted).all(near)
}

fn boats() -> Vec<Value> {
    vec![
        json!("red boat on the quiet lake"),
        json!("the lake has a red wooden boat"),
        json!("boat red boat"),
        json!("red red boat red"),
        json!("a quiet lake"),
        json!(["old red", "boat of wood"]),
        json!("lake boat lake red lake"),
    ]
}

/// The scores are those of Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn phrases_score_as_in_elasticsearch() {
    let cluster = index(3, &boats()).await;
    let phrase = |text: &str, slop: u32| json!({ "match_phrase": { "t": { "query": text, "slop": slop } } });
    let begun = |text: &str, most: u32| json!({ "match_phrase_prefix": { "t": { "query": text, "max_expansions": most } } });
    let near = vec![(0, 0.373597), (1, 0.213824), (2, 0.487852), (3, 0.508205), (6, 0.151809)];
    let mut far = near.clone();
    // The values of an array are a hundred places apart.
    far.insert(4, (5, 0.007154));
    for (query, wanted) in [
        (phrase("red boat", 0), vec![(0, 0.373597), (2, 0.487852), (3, 0.44272)]),
        (phrase("red boat", 1), vec![(0, 0.373597), (1, 0.213824), (2, 0.487852), (3, 0.44272)]),
        (phrase("boat red", 2), vec![(0, 0.171205), (2, 0.552184), (3, 0.44272), (6, 0.260356)]),
        (phrase("red boat", 99), near),
        (phrase("red boat", 100), far),
        // Two words of the phrase are never one word of the text.
        (phrase("red red boat", 3), vec![(3, 0.762307)]),
        (phrase("lake lake", 2), vec![(6, 1.122888)]),
        (begun("red bo", 50), vec![(0, 0.373597), (2, 0.487852), (3, 0.44272)]),
        (begun("red wo", 50), vec![(1, 2.967081)]),
        (begun("qui", 50), vec![(0, 1.046403), (4, 1.36642)]),
        (begun("the q", 1), vec![(0, 2.092807)]),
    ] {
        let found = scores(&cluster, &query).await;
        assert!(same(&found, &wanted), "{query}: {found:?}");
    }
}

/// The scores are those of Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn phrases_find_synonyms() {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p",
        "format": 3,
        "analysis": {
            "filter": { "names": { "type": "synonym_graph", "synonyms": [
                "big apple, new york", "loud, noisy", "tree => oak wood"
            ] } },
            "analyzer": { "asked": { "tokenizer": "standard", "filter": ["lowercase", "names"] } },
        },
        "mapping": { "properties": {
            "t": { "type": "text", "search_analyzer": "asked" },
            // Quotes ask for just these words.
            "q": { "type": "text", "analyzer": "standard", "search_analyzer": "asked",
                   "search_quote_analyzer": "standard" },
            "f": { "type": "text", "search_analyzer": "asked", "index_options": "freqs" },
        } },
    }))
    .unwrap();
    let texts = [
        "the big apple is loud",
        "new york is loud",
        "york is new",
        "apple of the big tree",
        "loud new big york",
        "noisy oak wood",
    ];
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let doc = |(n, text): (usize, &&str)| json!({ "_id": n.to_string(), "t": text, "q": text, "f": text });
    let docs: Vec<Value> = texts.iter().enumerate().map(doc).collect();
    cluster.ingest_docs("p", &docs).await.unwrap();

    let phrase = |field: &str, text: &str| json!({ "match_phrase": { field: text } });
    let begun = |field: &str, text: &str| json!({ "match_phrase_prefix": { field: text } });
    for (query, wanted) in [
        (phrase("t", "big apple is loud"), vec![(0, 5.475778), (1, 6.0358)]),
        (phrase("t", "new york is noisy"), vec![(0, 5.475778), (1, 6.0358)]),
        (
            json!({ "match_phrase": { "t": { "query": "new york loud", "slop": 1 } } }),
            vec![(0, 1.380522), (1, 1.345521)],
        ),
        (phrase("t", "noisy tree"), vec![(5, 5.91993)]),
        (begun("t", "big apple is l"), vec![(0, 4.078261), (1, 4.495356)]),
        (phrase("q", "big apple is loud"), vec![(0, 2.820591)]),
        (phrase("q", "noisy"), vec![(5, 1.715939)]),
        (begun("q", "big apple i"), vec![(0, 2.191757)]),
    ] {
        let found = scores(&cluster, &query).await;
        assert!(same(&found, &wanted), "{query}: {found:?}");
    }

    // One word needs no places, and in several fields the mistake counts
    // unless the search is lenient.
    let several = |lenient: Value| {
        let mut query = json!({ "query": "noisy oak", "type": "phrase", "fields": ["f", "t"] });
        query["lenient"] = lenient;
        json!({ "multi_match": query })
    };
    assert_eq!(scores(&cluster, &phrase("f", "oak")).await.len(), 1);
    assert_eq!(scores(&cluster, &several(json!(true))).await.len(), 1);
    for (query, kind) in [(phrase("f", "york is"), "PhraseQuery"), (several(Value::Null), "MultiPhraseQuery")]
    {
        let error = cluster.search("p", json!({ "query": query })).await.unwrap_err();
        let wanted = format!("field:[f] was indexed without position data; cannot run {kind}");
        assert!(format!("{error:?}").contains(&wanted), "{query}: {error:?}");
    }
}

/// All spellings of a word count as one word. The scores are those of
/// Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn words_find_synonyms() {
    let index = |format: u32| async move {
        let config: IndexConfig = serde_json::from_value(json!({
            "name": "p",
            "format": format,
            "analysis": {
                "filter": { "names": { "type": "synonym_graph", "synonyms": [
                    "big apple, new york", "loud, noisy", "tree => oak wood", "lode, big york"
                ] } },
                "analyzer": { "asked": { "tokenizer": "standard", "filter": ["lowercase", "names"] } },
            },
            "mapping": { "properties": { "t": { "type": "text", "search_analyzer": "asked" } } },
        }))
        .unwrap();
        let texts = [
            "the big apple is loud",
            "new york is loud",
            "york is new",
            "apple of the big tree",
            "loud new big york",
            "noisy oak wood",
            "loud noisy loud",
            "louder",
        ];
        let cluster = TestCluster::new();
        cluster.create_index(config).await;
        let doc = |(n, text): (usize, &&str)| json!({ "_id": n.to_string(), "t": text });
        let docs: Vec<Value> = texts.iter().enumerate().map(doc).collect();
        cluster.ingest_docs("p", &docs).await.unwrap();
        cluster
    };
    let cluster = index(3).await;
    let loud = vec![(0, 0.58975), (1, 0.654875), (4, 0.654875), (5, 0.73617), (6, 1.123628)];
    let (phrases, words) = ([(0, 1.89343), (1, 1.784627)], [(2, 2.006167), (3, 1.89343), (4, 1.784627)]);
    for (query, wanted) in [
        (json!({ "match": { "t": "loud" } }), loud.clone()),
        (json!({ "match_phrase": { "t": "noisy" } }), loud.clone()),
        // A word that stands for others is not taken for a mistyped one.
        (json!({ "match": { "t": { "query": "loud", "fuzziness": 2 } } }), loud),
        (
            json!({ "match": { "t": "noisy york" } }),
            vec![(0, 0.58975), (1, 1.547189), (2, 1.003083), (4, 1.547189), (5, 0.73617), (6, 1.123628)],
        ),
        (
            json!({ "match": { "t": "big apple noisy" } }),
            vec![(0, 2.48318), (1, 2.439502), (4, 0.654875), (5, 0.73617), (6, 1.123628)],
        ),
        (
            json!({ "match": { "t": { "query": "big apple", "auto_generate_synonyms_phrase_query": false } } }),
            [&phrases[..], &words].concat(),
        ),
        (json!({ "match_bool_prefix": { "t": "new york" } }), phrases.to_vec()),
        // What a rule replaces a word by is as good as typed.
        (json!({ "match": { "t": { "query": "tree", "minimum_should_match": 2 } } }), vec![(5, 3.805944)]),
        // The beginning of a word is taken as it is.
        (
            json!({ "match_bool_prefix": { "t": { "query": "is lout", "fuzziness": 1 } } }),
            vec![(0, 0.803575), (1, 0.892313), (2, 1.003083)],
        ),
    ] {
        let found = scores(&cluster, &query).await;
        assert!(same(&found, &wanted), "{query}: {found:?}");
    }

    // One that stands for several words may still be a mistyped one.
    let found = scores(&cluster, &json!({ "match": { "t": { "query": "lode", "fuzziness": 2 } } })).await;
    assert_eq!(found.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [0, 1, 4, 6, 7]);

    // An older index goes by the best of them.
    let found = scores(&index(1).await, &json!({ "match": { "t": "loud" } })).await;
    let score = |id: usize| found.iter().find(|(n, _)| *n == id).unwrap().1;
    assert_eq!(found.len(), 5);
    assert!(score(6) < 1.5 * score(5), "{found:?}");
}

/// A document that has several ways to say the same thing counts by the best
/// of them.
#[tokio::test(flavor = "multi_thread")]
async fn ways_of_several_words_are_not_added_up() {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p",
        "format": 3,
        "analysis": {
            "filter": { "names": { "type": "synonym_graph", "synonyms": ["big apple, new york"] } },
            "analyzer": { "asked": { "tokenizer": "standard", "filter": ["lowercase", "names"] } },
        },
        "mapping": { "properties": { "t": { "type": "text", "search_analyzer": "asked" } } },
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let docs = [
        json!({ "_id": "0", "t": "big apple new york in the rain" }),
        json!({ "_id": "1", "t": "big apple bus tour in the rain" }),
        json!({ "_id": "2", "t": "new york bus tour in the rain" }),
    ];
    cluster.ingest_docs("p", &docs).await.unwrap();
    let found = scores(&cluster, &json!({ "match": { "t": "new york tour" } })).await;
    assert_eq!(found.len(), 3);
    assert!(found[0].1 < found[1].1 && found[0].1 < found[2].1, "{found:?}");
}

/// The index holds only words, and scores as if it held the shingles. The
/// scores are those of Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn words_count_with_their_shingles() {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p",
        "format": 3,
        "analysis": {
            "filter": {
                "pairs": { "type": "shingle", "min_shingle_size": 2, "max_shingle_size": 3 },
                "only": { "type": "shingle", "output_unigrams": false },
                "names": { "type": "synonym_graph", "synonyms": ["boat, ship"] },
            },
            "analyzer": {
                "phrases": { "tokenizer": "standard", "filter": ["lowercase", "pairs"] },
                "only": { "tokenizer": "standard", "filter": ["lowercase", "only"] },
                "asked": { "tokenizer": "standard", "filter": ["lowercase", "names"] },
            },
        },
        "mapping": { "properties": { "t": { "type": "text", "analyzer": "phrases", "fields": {
            "words": { "type": "text", "analyzer": "phrases", "search_analyzer": "asked" },
            "only": { "type": "text", "analyzer": "phrases", "search_analyzer": "only" },
        } } } },
    }))
    .unwrap();
    let mut texts = boats();
    texts[5] = json!("ship");
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let doc = |(n, text): (usize, &Value)| json!({ "_id": n.to_string(), "t": text });
    let docs: Vec<Value> = texts.iter().enumerate().map(doc).collect();
    cluster.ingest_docs("p", &docs).await.unwrap();

    let words = |field: &str, text: &str| json!({ "match": { field: text } });
    let phrase = |field: &str, text: &str, slop: u32| json!({ "match_phrase": { field: { "query": text, "slop": slop } } });
    for (query, wanted) in [
        (
            words("t.words", "red boat"),
            vec![(0, 0.884385), (1, 0.841918), (2, 1.159531), (3, 1.164520), (5, 0.591326), (6, 0.931363)],
        ),
        (words("t.only", "red boat red"), vec![(0, 0.975600), (2, 2.766989), (3, 2.611762)]),
        // An exact phrase counts once more for each shingle it begins with.
        (phrase("t", "red boat", 0), vec![(0, 2.421178), (2, 2.685688), (3, 2.591322)]),
        (phrase("t", "red boat", 2), vec![(0, 1.859984), (1, 1.188905), (2, 2.191623), (3, 2.300689)]),
        (phrase("t", "red boat red", 0), vec![(3, 8.596035)]),
        (phrase("t", "on the quiet lake", 0), vec![(0, 21.238409)]),
        (phrase("t.words", "red ship", 0), vec![(0, 2.859918), (2, 3.369846), (3, 3.180799)]),
    ] {
        let found = scores(&cluster, &query).await;
        assert!(same(&found, &wanted), "{query}: {found:?}");
    }

    // Words found side by side as they were typed count a little more than
    // they do there.
    let found = scores(&cluster, &words("t", "red boat")).await;
    let there = [(0, 1.017803), (1, 0.841918), (2, 1.276990), (3, 1.196943), (6, 0.931363)];
    assert_eq!(found.len(), there.len());
    for (ours, theirs) in found.into_iter().zip(there) {
        let more = if [1, 6].contains(&ours.0) { 0.9999..1.0001 } else { 1.05..1.4 };
        assert!(ours.0 == theirs.0 && more.contains(&(ours.1 / theirs.1)), "{ours:?} {theirs:?}");
    }
}

/// Fields that lose small words, with a gap between values (`far`) or without
/// one, and one that has each value as a word.
async fn values(docs: &[Value]) -> TestCluster {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p",
        "format": 3,
        "analysis": {
            "filter": { "small": { "type": "stop", "stopwords": ["the", "a"] } },
            "analyzer": {
                "small": { "tokenizer": "standard", "filter": ["lowercase", "small"] },
                "whole": { "tokenizer": "keyword", "filter": ["lowercase"] },
            },
        },
        "mapping": { "properties": {
            "near": { "type": "text", "analyzer": "small", "position_increment_gap": 0 },
            "far": { "type": "text", "analyzer": "small", "norms": false },
            "whole": { "type": "text", "analyzer": "whole" },
        } },
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let doc = |(n, text): (usize, &Value)| json!({ "_id": n.to_string(), "near": text, "far": text, "whole": text });
    cluster.ingest_docs("p", &docs.iter().enumerate().map(doc).collect::<Vec<_>>()).await.unwrap();
    cluster
}

/// The documents are those of Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn a_gap_begins_where_a_value_ends() {
    let cluster = values(&[
        json!(["boat", "red"]),
        json!(["boat the the", "red"]),
        json!(["boat", "", "red"]),
        json!(["boat", "-", "red", "boat"]),
        json!(["", "boat", "red the", " ", "", "boat"]),
    ])
    .await;
    for (field, text, slop, wanted) in [
        ("near", "boat red", 0, &[0, 2, 3, 4][..]),
        ("near", "boat red", 2, &[0, 1, 2, 3, 4]),
        ("near", "red boat", 0, &[3]),
        ("near", "red boat", 1, &[3, 4]),
        ("far", "boat red", 99, &[]),
        ("far", "boat red", 101, &[0, 4]),
        ("far", "boat red", 199, &[0, 1, 3, 4]),
        ("far", "boat red", 200, &[0, 1, 2, 3, 4]),
        ("far", "red boat", 100, &[3]),
    ] {
        let query = json!({ "match_phrase": { field: { "query": text, "slop": slop } } });
        let found: Vec<usize> = scores(&cluster, &query).await.into_iter().map(|(id, _)| id).collect();
        assert_eq!(found, wanted, "{query}");
    }
}

/// The index does not tell one value of an array from the next where each is
/// a word.
#[tokio::test(flavor = "multi_thread")]
async fn whole_values_have_no_order() {
    let docs = [json!(["big red", "apple"]), json!(["apple", "big red"]), json!("big red"), json!("apple")];
    let cluster = values(&docs).await;
    let begun = |text: &str| json!({ "prefix": { "prefix": text } });
    let both = |more: Value| {
        let mut rule = json!({ "intervals": [begun("big"), begun("a")] });
        rule.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "all_of": rule })
    };
    let filtered =
        |kind: &str| json!({ "any_of": { "intervals": [begun("big")], "filter": { kind: begun("a") } } });
    for (rule, wanted) in [
        (begun("big"), &[0, 1, 2][..]),
        (json!({ "match": { "query": "big red" } }), &[0, 1, 2]),
        (json!({ "any_of": { "intervals": [begun("big"), begun("app")] } }), &[0, 1, 2, 3]),
        (both(json!({})), &[0, 1]),
    ] {
        let found = scores(&cluster, &json!({ "intervals": { "whole": rule } })).await;
        assert_eq!(found.into_iter().map(|(id, _)| id).collect::<Vec<_>>(), wanted, "{rule}");
    }
    for rule in [
        both(json!({ "ordered": true })),
        both(json!({ "max_gaps": 0 })),
        json!({ "all_of": { "intervals": [begun("big"), begun("big")] } }),
        filtered("before"),
        filtered("not_overlapping"),
    ] {
        let request = json!({ "query": { "intervals": { "whole": rule } } });
        let error = cluster.search("p", request).await.map(|_| ()).unwrap_err();
        assert!(format!("{error:?}").contains("[whole], which are indexed whole"), "{rule}: {error:?}");
    }
}

/// The documents are those of Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_word_before_the_first_leaves_its_place() {
    let docs = [json!("red the boat"), json!("the boat red"), json!("boat the red"), json!("boat red")];
    let cluster = values(&docs).await;
    for (text, ordered, wanted) in [
        ("the boat red", false, &[0, 1, 3][..]),
        ("the boat red", true, &[1, 3]),
        ("boat the red", false, &[1, 2, 3]),
        ("boat the red", true, &[2]),
    ] {
        let rule = json!({ "match": { "query": text, "ordered": ordered, "max_gaps": 0 } });
        let found = scores(&cluster, &json!({ "intervals": { "far": rule } })).await;
        assert_eq!(found, wanted.iter().map(|id| (*id, 0.5)).collect::<Vec<_>>(), "{rule}");
    }
    // To a phrase it makes no difference.
    let phrase = json!({ "match_phrase": { "far": "the boat red" } });
    assert_eq!(scores(&cluster, &phrase).await.len(), 2);
}

/// Values of an array follow one another without a gap in indexes written
/// before there was one.
#[tokio::test(flavor = "multi_thread")]
async fn older_indexes_have_no_gap_between_values() {
    let cluster = index(2, &boats()).await;
    let query = json!({ "match_phrase": { "t": { "query": "red boat", "slop": 1 } } });
    assert!(scores(&cluster, &query).await.iter().any(|(id, _)| *id == 5));
}

/// The scores are those of Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn intervals_score_as_in_elasticsearch() {
    let cluster = index(3, &boats()).await;
    let half = |ids: &[usize]| ids.iter().map(|id| (*id, 0.5)).collect::<Vec<_>>();
    let far = (5, 0.009804);
    for (rule, wanted) in [
        (
            json!({ "match": { "query": "red boat" } }),
            vec![(0, 0.5), (1, 0.333333), (2, 0.666667), (3, 0.666667), far, (6, 0.333333)],
        ),
        (
            json!({ "match": { "query": "red boat", "ordered": true } }),
            vec![(0, 0.5), (1, 0.333333), (2, 0.5), (3, 0.5), far],
        ),
        (
            json!({ "match": { "query": "red boat", "max_gaps": 0 } }),
            vec![(0, 0.5), (2, 0.666667), (3, 0.666667)],
        ),
        (json!({ "match": { "query": "red red" } }), vec![(3, 0.454545)]),
        (json!({ "match": { "query": "lake red lake", "ordered": true } }), half(&[6])),
        (
            json!({ "any_of": { "intervals": [
                { "prefix": { "prefix": "WOO" } }, { "match": { "query": "quiet" } }
            ] } }),
            half(&[0, 1, 4, 5]),
        ),
        (
            json!({ "match": { "query": "boat", "filter": { "after": { "match": { "query": "red" } } } } }),
            half(&[0, 1, 2, 3, 5]),
        ),
        (
            json!({ "match": { "query": "red boat", "filter": {
                "not_containing": { "match": { "query": "wooden" } }
            } } }),
            vec![(0, 0.5), (2, 0.666667), (3, 0.666667), far, (6, 0.333333)],
        ),
    ] {
        let found = scores(&cluster, &json!({ "intervals": { "t": rule } })).await;
        assert!(same(&found, &wanted), "{rule}: {found:?}");
    }
}

enum Rule {
    Word(&'static str),
    Ordered(Vec<Rule>),
    Unordered(Vec<Rule>),
    Any(Vec<Rule>),
}

impl Rule {
    fn dsl(&self) -> Value {
        let each = |rules: &[Rule]| rules.iter().map(Rule::dsl).collect::<Vec<_>>();
        match self {
            Self::Word(word) => json!({ "match": { "query": word } }),
            Self::Ordered(rules) => json!({ "all_of": { "intervals": each(rules), "ordered": true } }),
            Self::Unordered(rules) => json!({ "all_of": { "intervals": each(rules) } }),
            Self::Any(rules) => json!({ "any_of": { "intervals": each(rules) } }),
        }
    }

    fn least(&self) -> usize {
        match self {
            Self::Word(_) => 1,
            Self::Ordered(rules) | Self::Unordered(rules) => rules.iter().map(Self::least).sum(),
            Self::Any(rules) => rules.iter().map(Self::least).min().unwrap(),
        }
    }

    /// Every stretch that fulfils the rule and contains no other that does,
    /// found by trying all there are.
    fn stretches(&self, words: &[&str]) -> Vec<(usize, usize)> {
        let combined = |rules: &[Rule], ordered: bool| {
            let mut all: Vec<(usize, usize)> = rules[0].stretches(words);
            for rule in &rules[1..] {
                let next = rule.stretches(words);
                let pairs = all.iter().flat_map(|a| next.iter().map(move |b| (*a, *b)));
                let pairs = pairs.filter(|(a, b)| !ordered || a.1 <= b.0);
                all = pairs.map(|(a, b)| (a.0.min(b.0), a.1.max(b.1))).collect();
            }
            all
        };
        let all = match self {
            Self::Word(word) => {
                words.iter().enumerate().filter(|(_, w)| *w == word).map(|(at, _)| (at, at + 1)).collect()
            }
            Self::Ordered(rules) => combined(rules, true),
            Self::Unordered(rules) => combined(rules, false),
            Self::Any(rules) => rules.iter().flat_map(|rule| rule.stretches(words)).collect(),
        };
        let inside = |a: &(usize, usize), b: &(usize, usize)| a != b && a.0 >= b.0 && a.1 <= b.1;
        let mut out: Vec<_> = all.iter().filter(|one| !all.iter().any(|a| inside(a, one))).copied().collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn intervals_are_the_smallest_there_are() {
    const WORDS: [&str; 5] = ["ash", "bay", "elm", "fir", "oak"];
    let mut state = 7u64;
    let mut next = |below: usize| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % below
    };
    let texts: Vec<Vec<&str>> =
        (0..60).map(|_| (0..1 + next(14)).map(|_| WORDS[next(5)]).collect()).collect();
    let docs: Vec<Value> = texts.iter().map(|words| json!(words.join(" "))).collect();
    let cluster = index(3, &docs).await;
    for _ in 0..120 {
        // No word twice, as the same rule twice wants two different places.
        let mut words = WORDS.to_vec();
        let mut word = || Rule::Word(words.swap_remove(next(words.len())));
        let (a, b, c, d) = (word(), word(), word(), word());
        let mut group = |rules| match next(3) {
            0 => Rule::Ordered(rules),
            1 => Rule::Unordered(rules),
            _ => Rule::Any(rules),
        };
        let inner = group(vec![a, b]);
        let rule = group(vec![inner, c]);
        let rule = group(vec![d, rule]);
        let frequency = |words: &Vec<&str>| -> f64 {
            let weigh = |(start, end): &(usize, usize)| {
                1.0 / (end - start + 1).saturating_sub(rule.least()).max(1) as f64
            };
            rule.stretches(words).iter().map(weigh).sum()
        };
        let each = texts.iter().map(frequency).enumerate().filter(|(_, f)| *f > 0.0);
        let wanted: Vec<(usize, f64)> = each.map(|(id, f)| (id, f / (f + 1.0))).collect();
        let found = scores(&cluster, &json!({ "intervals": { "t": rule.dsl() } })).await;
        assert!(same(&found, &wanted), "{}\n{found:?}\n{wanted:?}", rule.dsl());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn intervals_are_read_strictly_and_bounded() {
    let builder = {
        let config: IndexConfig = serde_json::from_value(json!({
            "name": "p", "format": 3, "mapping": { "properties": { "t": { "type": "text" }, "k": { "type": "keyword" } } }
        }))
        .unwrap();
        ruskdb_search::QueryBuilder::new(ruskdb_split::DocMapper::new(&config).unwrap())
    };
    let word = |text: &str| json!({ "match": { "query": text } });
    let pair = |n: usize| json!({ "any_of": { "intervals": [word(&format!("a{n} b{n}")), word(&format!("c{n} d{n} e{n}"))] } });
    let many: Vec<Value> = (0..40).map(pair).collect();
    for (field, rule, needle) in [
        ("t", json!({}), "Missing intervals"),
        ("t", json!({ "near": {} }), "Unknown interval type [near]"),
        ("t", json!({ "match": { "query": "a" }, "prefix": { "prefix": "a" } }), "Only one interval rule"),
        ("t", json!({ "match": { "query": "a", "slop": 1 } }), "[match] unknown field [slop]"),
        ("t", json!({ "match": {} }), "Required [query]"),
        ("t", json!({ "range": { "gte": "a" } }), "Either [lte] or [lt]"),
        ("t", json!({ "match": { "query": "a", "filter": { "near": word("b") } } }), "Unknown filter type"),
        (
            "t",
            json!({ "match": { "query": "a", "filter": { "script": { "source": "1" } } } }),
            "Cannot cast from [int] to [boolean]",
        ),
        ("k", word("a"), "Can only use interval queries on text fields"),
        // Two to the fortieth ways to fulfil it.
        ("t", json!({ "all_of": { "intervals": many, "max_gaps": 3 } }), "too many ways"),
    ] {
        let query = json!({ "intervals": { field: rule } });
        let error = match builder.build(&query) {
            Err(ruskdb_common::Error::Problem(problem)) => format!("{problem:?}"),
            other => panic!("{query}: {:?}", other.map(|_| ())),
        };
        assert!(error.contains(needle), "{query}: {error}");
    }
}

fn span(word: &str) -> Value {
    json!({ "span_term": { "t": word } })
}

fn near(slop: i32, in_order: bool, clauses: &[Value]) -> Value {
    json!({ "span_near": { "clauses": clauses, "slop": slop, "in_order": in_order } })
}

/// The scores are those of Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn spans_score_as_in_elasticsearch() {
    let cluster = index(3, &boats()).await;
    let (red, boat, lake) = (span("red"), span("boat"), span("lake"));
    let gap = json!({ "span_gap": { "t": 1 } });
    let multi = |kind: &str, what: Value| json!({ "span_multi": { "match": { kind: { "t": what } } } });
    let not = |places: Value| {
        let mut clause = json!({ "span_not": { "include": red, "exclude": boat } });
        clause["span_not"].as_object_mut().unwrap().extend(places.as_object().unwrap().clone());
        clause
    };
    let around = near(3, true, &[lake.clone(), lake.clone()]);
    for (query, wanted) in [
        (near(0, true, &[red.clone(), boat.clone()]), vec![(0, 0.373597), (2, 0.487852), (3, 0.44272)]),
        (
            near(1, false, &[boat.clone(), red.clone()]),
            vec![(0, 0.171205), (1, 0.121081), (2, 0.395659), (3, 0.422904), (6, 0.151809)],
        ),
        (near(0, true, &[red.clone(), gap, boat.clone()]), vec![(1, 0.346543), (3, 0.44272)]),
        // One word fills two places, if they need not follow each other.
        (
            near(0, false, &[red.clone(), red.clone()]),
            vec![(0, 0.117404), (1, 0.106912), (2, 0.166387), (3, 0.289088), (5, 0.130178), (6, 0.130178)],
        ),
        (
            json!({ "span_or": { "clauses": [red, lake] } }),
            vec![
                (0, 0.999931),
                (1, 0.947434),
                (2, 0.919839),
                (3, 1.271724),
                (4, 0.919839),
                (5, 0.76406),
                (6, 1.311328),
            ],
        ),
        (json!({ "span_first": { "match": red, "end": 1 } }), vec![(0, 0.186798), (3, 0.22136)]),
        (not(json!({ "post": 1 })), vec![(1, 0.173271), (3, 0.298212), (5, 0.202616), (6, 0.202616)]),
        (not(json!({ "dist": 1 })), vec![(1, 0.173271), (3, 0.22136), (5, 0.202616), (6, 0.202616)]),
        (json!({ "span_containing": { "big": around, "little": boat } }), vec![(6, 0.490899)]),
        (json!({ "span_within": { "big": around, "little": boat } }), vec![(6, 0.76406)]),
        (
            near(1, true, &[red.clone(), multi("prefix", json!("bo"))]),
            vec![(0, 0.373597), (1, 0.213824), (2, 0.487852), (3, 0.534561)],
        ),
        (
            multi("fuzzy", json!("boot")),
            vec![(0, 0.186798), (1, 0.173271), (2, 0.31803), (3, 0.22136), (5, 0.202616), (6, 0.202616)],
        ),
        (multi("range", json!({ "gte": "o", "lt": "r" })), vec![(0, 7.898625), (4, 7.265968), (5, 8.361952)]),
        (
            json!({ "field_masking_span": { "query": red, "field": "k" } }),
            vec![(0, 0.186798), (1, 0.173271), (2, 0.243926), (3, 0.33724), (5, 0.202616), (6, 0.202616)],
        ),
        (
            near(
                0,
                true,
                &[json!({ "span_term": { "nope": "x" } }), json!({ "span_term": { "nope": "y" } })],
            ),
            vec![],
        ),
    ] {
        let found = scores(&cluster, &query).await;
        assert!(same(&found, &wanted), "{query}: {found:?}");
    }

    // Only the words of a span that is there are marked.
    let query =
        near(0, true, &[span("red"), json!({ "span_or": { "clauses": [span("boat"), span("wooden")] } })]);
    let body = json!({ "query": query, "highlight": { "fields": { "t": {} } } });
    let answer = cluster.search("p", body).await.unwrap();
    let marked = |hit: &Hit| hit.highlight.as_ref().unwrap()["t"][0].as_str().unwrap().to_string();
    let mut marked: Vec<String> = answer.hits.iter().map(marked).collect();
    marked.sort();
    assert_eq!(
        marked,
        [
            "<em>red</em> <em>boat</em> on the quiet lake",
            "boat <em>red</em> <em>boat</em>",
            "red <em>red</em> <em>boat</em> red",
            "the lake has a <em>red</em> <em>wooden</em> boat",
        ]
    );
}

#[test]
fn spans_are_read_strictly() {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p", "format": 3, "mapping": { "properties": {
            "t": { "type": "text" }, "u": { "type": "text" }, "k": { "type": "keyword" }
        } }
    }))
    .unwrap();
    let builder = ruskdb_search::QueryBuilder::new(ruskdb_split::DocMapper::new(&config).unwrap());
    let (red, term) = (span("red"), json!({ "term": { "t": "red" } }));
    let other = json!({ "span_term": { "u": "x" } });
    for (query, needle) in [
        (json!({ "span_term": { "k": "x" } }), "Span term query requires position data, but field k"),
        (near(0, true, &[red.clone(), other.clone()]), "Cannot add clause u:x to SpanNearQuery for field t"),
        (json!({ "span_or": { "clauses": [red, other] } }), "Clauses must have same field."),
        (
            near(0, false, &[red.clone(), json!({ "span_gap": { "t": 1 } })]),
            "Gaps can only be added to ordered near queries",
        ),
        (near(101, true, &[json!({ "span_gap": { "t": 1 } }), red.clone()]), "is not supported yet"),
        (json!({ "span_or": { "clauses": [] } }), "span_or must include [clauses]"),
        (json!({ "span_or": { "clauses": [term] } }), "span_or [clauses] must be of type span query"),
        (
            json!({ "span_or": { "clauses": [{ "span_term": { "t": { "value": "red", "boost": 2 } } }] } }),
            "can't have non-default boost value [2.0]",
        ),
        (json!({ "span_first": { "match": red, "end": -1 } }), "parameter [end] needs to be positive."),
        (json!({ "span_multi": { "match": term } }), "must be of type multi term query"),
        (
            json!({ "span_near": { "clauses": [red], "most": 1 } }),
            "[span_near] query does not support [most]",
        ),
    ] {
        let error = match builder.build(&query) {
            Err(ruskdb_common::Error::Problem(problem)) => format!("{problem:?}"),
            other => panic!("{query}: {:?}", other.map(|_| ())),
        };
        assert!(error.contains(needle), "{query}: {error}");
    }
    // As deep as other clauses may be, and no deeper.
    let deep = |levels: usize| (0..levels).fold(red.clone(), |inner, _| near(0, true, &[inner]));
    assert!(builder.build(&deep(20)).is_ok());
    assert!(builder.build(&deep(100)).is_err());
}
