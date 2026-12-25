//! Fields analyzed into shingles, which the index holds as the words they are
//! made of.

use ruskdb_common::IndexConfig;
use ruskdb_search::Hit;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

const TEXTS: [&str; 11] = [
    "red boat",
    "boat red",
    "red boat house",
    "boat house red",
    "red",
    "house",
    "red boat red boat",
    "new red boat house in york",
    "boat house",
    "red house boat",
    "red boat boat house",
];

/// `pairs` and `more` hold shingles only, `beside` words too, and `dropped`
/// has lost some words before the shingles were made.
fn config() -> IndexConfig {
    let shingles = |from: u32, to: u32, words: bool| json!({ "type": "shingle", "min_shingle_size": from, "max_shingle_size": to, "output_unigrams": words });
    let analyzer = |filters: &[&str]| {
        let filters = [&["lowercase"], filters].concat();
        json!({ "tokenizer": "standard", "filter": filters })
    };
    let field = |name: &str| json!({ "type": "text", "analyzer": name });
    serde_json::from_value(json!({
        "name": "p",
        "format": 3,
        "analysis": {
            "filter": {
                "pairs": shingles(2, 2, false),
                "more": shingles(2, 3, false),
                "beside": shingles(2, 2, true),
                "same": { "type": "synonym_graph", "synonyms": ["house, red"] },
                "small": { "type": "stop", "stopwords": ["the", "of", "and"] },
            },
            "analyzer": {
                "pairs": analyzer(&["pairs"]),
                "more": analyzer(&["more"]),
                "beside": analyzer(&["beside"]),
                "dropped": analyzer(&["small", "pairs"]),
                "either": analyzer(&["same"]),
            },
        },
        "mapping": { "properties": {
            "typed": { "type": "search_as_you_type", "search_analyzer": "either" },
            "t": { "type": "text", "fields": {
                "pairs": field("pairs"),
                "more": field("more"),
                "beside": field("beside"),
                "dropped": field("dropped"),
            } },
        } },
    }))
    .unwrap()
}

async fn index(texts: &[&str]) -> TestCluster {
    let cluster = TestCluster::new();
    cluster.create_index(config()).await;
    let docs: Vec<Value> = texts
        .iter()
        .enumerate()
        .map(|(n, text)| json!({ "_id": n.to_string(), "t": text, "typed": text }))
        .collect();
    cluster.ingest_docs("p", &docs).await.unwrap();
    cluster
}

/// The documents that `query` finds with their scores, by id.
async fn scores(cluster: &TestCluster, query: &Value) -> Vec<(usize, f64)> {
    let answer = cluster.search("p", json!({ "query": query, "size": 100 })).await.unwrap();
    let scored = |hit: &Hit| (hit.id.parse().unwrap(), f64::from(hit.score.unwrap()));
    let mut found: Vec<(usize, f64)> = answer.hits.iter().map(scored).collect();
    found.sort_by_key(|(id, _)| *id);
    let count = cluster.search("p", json!({ "query": query, "size": 0 })).await.unwrap();
    assert_eq!(count.total, found.len() as u64, "{query}");
    found
}

fn query(kind: &str, field: &str, text: &str, more: Value) -> Value {
    let mut options = json!({ "query": text });
    options.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    json!({ kind: { field: options } })
}

/// The scores are those of Elasticsearch 9.6 for the same texts.
#[tokio::test(flavor = "multi_thread")]
async fn fields_of_shingles_score_as_in_elasticsearch() {
    let cluster = index(&TEXTS).await;
    let none = || json!({});
    let pair = vec![(0, 0.7714), (2, 0.62334), (6, 0.74836), (7, 0.39556), (10, 0.52296)];
    let all: Vec<(usize, f64)> = (0..TEXTS.len()).map(|n| (n, 1.0)).collect();
    let beside = vec![(0, 1.01665), (2, 0.91181), (6, 1.11579), (7, 0.69637), (10, 0.82657)];
    let either =
        vec![(0, 0.7714), (2, 1.24667), (3, 0.62334), (6, 0.74836), (7, 0.79112), (8, 0.7714), (10, 1.04592)];
    for (query, wanted) in [
        (query("match", "t.pairs", "red boat", none()), pair.clone()),
        (query("match", "t.pairs", "red boat house", none()), either),
        (
            query("match", "t.pairs", "red boat house", json!({ "operator": "and" })),
            vec![(2, 1.24667), (7, 0.79112), (10, 1.04592)],
        ),
        (
            query("match", "t.pairs", "red boat house in", json!({ "minimum_should_match": 2 })),
            vec![(2, 1.24667), (7, 2.04636), (10, 1.04592)],
        ),
        (
            query("match", "t.more", "red boat house", none()),
            vec![
                (0, 0.84241),
                (2, 1.65358),
                (3, 0.72164),
                (6, 0.85298),
                (7, 1.23399),
                (8, 0.84241),
                (10, 1.26231),
            ],
        ),
        // One word makes no shingle.
        (query("match", "t.more", "red", none()), vec![]),
        (query("match", "t.more", "red", json!({ "zero_terms_query": "all" })), all.clone()),
        (query("match_phrase", "t.pairs", "red", none()), vec![]),
        (query("match_phrase", "t.pairs", "red", json!({ "zero_terms_query": "all" })), all),
        (query("match_bool_prefix", "t.more", "red", none()), vec![]),
        // The slop of a phrase is between shingles, and not in them.
        (query("match_phrase", "t.pairs", "red boat", json!({ "slop": 2 })), pair.clone()),
        (query("match_phrase", "t.pairs", "red boat house", none()), vec![(2, 1.24667), (7, 0.79112)]),
        (
            query("match_phrase", "t.pairs", "red boat house", json!({ "slop": 1 })),
            vec![(2, 1.24667), (7, 0.79112), (10, 0.65273)],
        ),
        (query("match_phrase", "t.more", "red boat house", none()), vec![(2, 4.02492), (7, 3.15009)]),
        (
            query("match_phrase", "t.more", "red boat house", json!({ "slop": 1 })),
            vec![(2, 3.11664), (7, 2.17933), (10, 1.79318)],
        ),
        (query("match_phrase_prefix", "t.pairs", "red boat ho", none()), vec![(2, 1.24667), (7, 0.79112)]),
        (
            query("match_bool_prefix", "t.pairs", "red bo", none()),
            vec![(0, 1.0), (2, 1.0), (6, 1.0), (7, 1.0), (10, 1.0)],
        ),
        (
            query("match_bool_prefix", "t.pairs", "red boat ho", none()),
            vec![(0, 0.7714), (2, 1.62334), (3, 1.0), (6, 0.74836), (7, 1.39556), (8, 1.0), (10, 1.52296)],
        ),
        // Asked for by the shingle as such.
        (json!({ "term": { "t.pairs": "red boat" } }), pair),
        (json!({ "term": { "t.pairs": "red" } }), vec![]),
        (json!({ "term": { "t.beside": "red boat" } }), beside.clone()),
        (json!({ "term": { "t.beside": "red boat house" } }), vec![]),
        (
            json!({ "term": { "t.beside": "red" } }),
            vec![
                (0, 0.30443),
                (1, 0.30443),
                (2, 0.27304),
                (3, 0.27304),
                (4, 0.34398),
                (6, 0.33412),
                (7, 0.20852),
                (9, 0.27304),
                (10, 0.24751),
            ],
        ),
        (
            json!({ "terms": { "t.beside": ["red boat", "york"] } }),
            vec![(0, 1.0), (2, 1.0), (6, 1.0), (7, 1.0), (10, 1.0)],
        ),
        (
            json!({ "prefix": { "t.beside": "red b" } }),
            vec![(0, 1.0), (2, 1.0), (6, 1.0), (7, 1.0), (10, 1.0)],
        ),
        (query("match", "t.beside", "red boat", json!({ "analyzer": "keyword" })), beside),
        // Two ways to write one shingle weigh as much as the common one.
        (
            query("match", "typed._2gram", "boat house", none()),
            vec![
                (1, 0.7714),
                (2, 0.62334),
                (3, 0.62334),
                (6, 0.52296),
                (7, 0.39556),
                (8, 0.7714),
                (10, 0.52296),
            ],
        ),
        // A phrase is weighed as the shingles of as many words.
        (query("match_phrase", "typed", "in york", none()), vec![(7, 1.25524)]),
        (query("match_phrase", "typed", "new red boat", none()), vec![(7, 1.03841)]),
    ] {
        let found = scores(&cluster, &query).await;
        let near = |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() < 1e-4 * b.1;
        let same = found.len() == wanted.len() && found.iter().zip(&wanted).all(near);
        assert!(same, "{query}: {found:?} instead of {wanted:?}");
    }
}

/// What would need the shingles themselves says so, and does not find less.
#[tokio::test(flavor = "multi_thread")]
async fn patterns_for_shingles_are_refused() {
    let cluster = index(&TEXTS).await;
    for query in [
        json!({ "wildcard": { "t.beside": "red b*t" } }),
        json!({ "wildcard": { "t.pairs": "r*" } }),
        json!({ "regexp": { "t.pairs": "red b.*" } }),
        json!({ "fuzzy": { "t.pairs": "rad boat" } }),
        json!({ "range": { "t.pairs": { "gte": "red a", "lt": "red z" } } }),
        json!({ "query_string": { "query": "t.pairs:[a TO z]" } }),
        json!({ "term": { "t.dropped": "lord _" } }),
    ] {
        let refused =
            cluster.search("p", json!({ "query": query })).await.err().map(|error| error.to_string());
        assert!(
            refused.as_ref().is_some_and(|text| text.contains("is not supported yet")),
            "{query}: {refused:?}"
        );
    }
}

/// A word that was dropped before the shingles were made leaves a place that
/// any word fits, or none, as the index does not know what was there.
#[tokio::test(flavor = "multi_thread")]
async fn dropped_words_leave_their_place() {
    let texts = ["lord of the rings", "lord rings", "the lord", "lord", "a red lord of men", "red boat"];
    let cluster = index(&texts).await;
    for (kind, text, best, others) in [
        ("match", "lord of the rings", vec![0], vec![1, 2, 3, 4]),
        ("match_phrase", "lord of the rings", vec![0], vec![]),
        ("match", "lord rings", vec![1], vec![]),
        ("match", "lord of", vec![0, 1, 2, 3, 4], vec![]),
        ("match", "the lord", vec![2, 4], vec![]),
        ("match", "the of", vec![], vec![]),
    ] {
        let mut found = scores(&cluster, &query(kind, "t.dropped", text, json!({}))).await;
        found.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut ids: Vec<usize> = found.iter().map(|(id, _)| *id).collect();
        ids[..best.len()].sort_unstable();
        ids[best.len()..].sort_unstable();
        assert_eq!(ids, [best, others].concat(), "{kind} {text}");
    }
}

/// How many documents hold a shingle is found by looking at some of those that
/// hold its words. One that comes late among them still counts.
#[tokio::test(flavor = "multi_thread")]
async fn a_shingle_that_comes_late_still_scores() {
    let mut texts = vec!["boat of red wood"; 6000];
    texts.extend(["red boat", "the old red boat"]);
    let cluster = index(&texts).await;
    for field in ["t.pairs", "t.beside"] {
        let query = json!({ "query": { "match_phrase": { field: "red boat" } }, "size": 3 });
        let hits = cluster.search("p", query).await.unwrap().hits;
        let found: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
        assert_eq!(found, ["6000", "6001"], "{field}");
        assert!(hits[1].score.unwrap() > 1.0, "{field}: {:?}", hits[1].score);
    }
}
