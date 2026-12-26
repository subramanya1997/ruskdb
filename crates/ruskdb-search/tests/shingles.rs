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
            "free": { "type": "search_as_you_type", "norms": false },
            "t": { "type": "text", "fields": {
                "pairs": field("pairs"),
                "more": field("more"),
                "bare": { "type": "text", "analyzer": "pairs", "norms": false },
                "beside": field("beside"),
                "plain": { "type": "text", "analyzer": "pairs", "search_analyzer": "standard" },
                "cut": { "type": "text", "analyzer": "standard", "search_analyzer": "pairs" },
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
        .map(|(n, text)| json!({ "_id": n.to_string(), "t": text, "typed": text, "free": text }))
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

fn near(found: &[(usize, f64)], wanted: &[(usize, f64)], by: f64) -> bool {
    let near = |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() < by * b.1;
    found.len() == wanted.len() && found.iter().zip(wanted).all(near)
}

fn same(found: &[(usize, f64)], wanted: &[(usize, f64)]) -> bool {
    near(found, wanted, 1e-4)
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
    let typing = |field: &str, text: &str| {
        let fields = [field.to_string(), format!("{field}._2gram"), format!("{field}._3gram")];
        json!({ "multi_match": { "query": text, "type": "bool_prefix", "fields": fields } })
    };
    let typed_without_lengths = vec![
        (0, 1.40616),
        (1, 0.63476),
        (2, 4.08091),
        (3, 2.0447),
        (4, 0.31738),
        (5, 0.63853),
        (6, 1.75731),
        (7, 7.08091),
        (8, 1.72731),
        (9, 1.27329),
        (10, 2.89114),
    ];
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
        // Without lengths.
        (
            query("match", "free._2gram", "red boat", none()),
            vec![(0, 0.7714), (2, 0.7714), (6, 0.97245), (7, 0.7714), (10, 0.7714)],
        ),
        (query("match_phrase", "free", "red boat house", none()), vec![(2, 1.26481), (7, 1.26481)]),
        (typing("free", "red boat house in"), typed_without_lengths),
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
        assert!(same(&found, &wanted), "{query}: {found:?} instead of {wanted:?}");
    }
}

/// What has been typed so far of up to three words is one word to
/// Elasticsearch 9.6, whose scores these are.
#[tokio::test(flavor = "multi_thread")]
async fn begun_phrases_score_as_beginnings_of_shingles() {
    let cluster = index(&TEXTS).await;
    let pair = vec![(0, 1.287899), (2, 1.287899), (6, 1.471572), (7, 1.287899), (10, 1.287899)];
    let house: Vec<_> = [2, 3, 7, 8, 10].map(|id| (id, 1.287899)).to_vec();
    let three = vec![(2, 2.589498), (7, 2.589498)];
    for (field, text, wanted) in [
        ("free", "red bo", pair.clone()),
        ("free._2gram", "red bo", pair),
        ("free", "boat h", house.clone()),
        ("free", "boat house", house),
        ("free", "house b", vec![(9, 3.432778)]),
        ("free", "red boat h", three.clone()),
        ("free._3gram", "red boat ho", three),
    ] {
        let found = scores(&cluster, &query("match_phrase_prefix", field, text, json!({}))).await;
        // How long the beginnings are together is only known nearly.
        assert!(near(&found, &wanted, 0.015), "{field} {text}: {found:?}");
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

/// The documents and scores are those of Elasticsearch 9.6, to which a shingle
/// is one word in the place of its first.
#[tokio::test(flavor = "multi_thread")]
async fn intervals_go_by_shingles() {
    let cluster = index(&TEXTS).await;
    let typed = |text: &str| json!({ "match": { "query": text } });
    let ordered =
        |text: &str, gaps: i32| json!({ "match": { "query": text, "ordered": true, "max_gaps": gaps } });
    let begun = |text: &str| json!({ "prefix": { "prefix": text } });
    let within = json!({ "not_contained_by": typed("red boat house") });
    let half = |ids: &[usize]| ids.iter().map(|id| (*id, 0.5)).collect::<Vec<_>>();
    let nothing = || half(&[]);
    let twice = |ids: &[usize]| {
        let score = |id: &usize| (*id, if *id == 6 { 0.6667 } else { 0.5 });
        ids.iter().map(score).collect::<Vec<_>>()
    };
    let loose = vec![(2, 0.5), (7, 0.5), (10, 0.3333)];
    for (rule, pairs, more, beside) in [
        (typed("boat"), nothing(), nothing(), None),
        (
            typed("red boat"),
            twice(&[0, 2, 6, 7, 10]),
            twice(&[0, 2, 6, 7, 10]),
            Some(twice(&[0, 2, 6, 7, 10])),
        ),
        (typed("boat red"), half(&[1, 6]), half(&[1, 6]), Some(half(&[1, 6]))),
        (typed("red boat house"), loose.clone(), half(&[2, 7]), Some(half(&[2, 7]))),
        (ordered("red boat house", 0), half(&[2, 7]), half(&[2, 7]), Some(half(&[2, 7]))),
        (typed("house red boat"), nothing(), nothing(), Some(nothing())),
        (begun("red b"), twice(&[0, 2, 6, 7, 10]), twice(&[0, 2, 6, 7, 10]), Some(twice(&[0, 2, 6, 7, 10]))),
        (begun("red boat h"), nothing(), half(&[2, 7]), Some(nothing())),
        (
            json!({ "all_of": {
                "ordered": true,
                "max_gaps": 0,
                "intervals": [typed("red boat"), typed("boat house")],
            } }),
            half(&[2, 7]),
            half(&[2, 7]),
            Some(loose.clone()),
        ),
        (
            json!({ "match": { "query": "boat house", "filter": within } }),
            half(&[3, 8]),
            half(&[2, 3, 7, 8, 10]),
            None,
        ),
    ] {
        let fields = [("pairs", Some(pairs)), ("more", Some(more)), ("beside", beside)];
        for (field, wanted) in fields.into_iter().filter_map(|(field, wanted)| Some((field, wanted?))) {
            let query = json!({ "intervals": { format!("t.{field}"): rule } });
            let found = scores(&cluster, &query).await;
            let same = |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() < 1e-4;
            assert!(
                found.len() == wanted.len() && found.iter().zip(&wanted).all(same),
                "{query}: {found:?}, not {wanted:?}"
            );
        }
        if rule.get("match").is_some() {
            for field in ["plain", "cut"] {
                let query = json!({ "intervals": { format!("t.{field}"): rule } });
                assert_eq!(scores(&cluster, &query).await, [], "{query}");
            }
        }
    }
    let request = json!({
        "query": { "intervals": { "t.pairs": typed("red boat house") } },
        "highlight": { "fields": { "t.pairs": { "number_of_fragments": 0 } } },
    });
    let hits = cluster.search("p", request).await.unwrap().hits;
    let marked = |id: &str| {
        let hit = hits.iter().find(|hit| hit.id == id).unwrap();
        hit.highlight.as_ref().unwrap()["t.pairs"][0].clone()
    };
    assert_eq!(marked("7"), "new <em>red</em> <em>boat</em> <em>house</em> in york");
}

/// Elasticsearch asks for another word after a single one, and the index does
/// not say where there is one. Documents that have none are left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_prefix_needs_a_shingle() {
    let cluster = index(&TEXTS).await;
    let found = async |kind: &str, field: &str, text: &str| {
        let found = scores(&cluster, &json!({ kind: { field: text } })).await;
        assert!(found.iter().all(|(_, score)| *score == 1.0 || kind != "prefix"), "{found:?}");
        found.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
    };
    let begun = async |field: &str, rule: Value| {
        let found = scores(&cluster, &json!({ "intervals": { field: rule } })).await;
        found.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
    };
    let house = json!({ "prefix": { "prefix": "house" } });
    let either = json!({ "any_of": { "intervals": [house, { "match": { "query": "red boat" } }] } });
    for field in ["t.pairs", "t.more", "t.bare"] {
        assert_eq!(begun(field, house.clone()).await, [2, 3, 7, 8, 9, 10], "{field}");
        assert_eq!(begun(field, either.clone()).await, [0, 2, 3, 6, 7, 8, 9, 10], "{field}");
        assert_eq!(found("prefix", field, "").await, [0, 1, 2, 3, 6, 7, 8, 9, 10], "{field}");
        assert_eq!(found("prefix", field, "house").await, [2, 3, 7, 8, 9, 10], "{field}");
    }
    assert_eq!(found("match_bool_prefix", "t.plain", "house").await, [2, 3, 7, 8, 9, 10]);
    let all: Vec<usize> = (0..TEXTS.len()).collect();
    for field in ["t.beside", "typed._2gram", "typed._3gram"] {
        assert_eq!(found("prefix", field, "").await, all, "{field}");
        assert_eq!(found("prefix", field, "house").await, [2, 3, 5, 7, 8, 9, 10], "{field}");
    }
    for field in ["typed._2gram", "typed._3gram"] {
        assert_eq!(found("prefix", field, "red boat h").await, [2, 7], "{field}");
    }
    // The end of a value may follow on a space.
    for field in ["typed", "typed._2gram"] {
        assert_eq!(found("prefix", field, "red ").await, [0, 1, 2, 3, 4, 6, 7, 9, 10], "{field}");
        assert_eq!(found("prefix", field, "boat house ").await, [2, 3, 7, 8, 10], "{field}");
        assert!(found("prefix", field, " ").await.is_empty(), "{field}");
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
