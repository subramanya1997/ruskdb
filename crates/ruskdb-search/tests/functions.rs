//! `function_score` and `distance_feature`.

use ruskdb_common::IndexConfig;
use ruskdb_ingest::{Action, DocInput};
use ruskdb_search::Hit;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn index(docs: &[Value]) -> TestCluster {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p",
        "format": 3,
        "mapping": { "properties": {
            "t": { "type": "text" },
            "k": { "type": "keyword" },
            "n": { "type": "integer" },
            "x": { "type": "double" },
            "d": { "type": "date" },
        } },
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    cluster.ingest_docs("p", docs).await.unwrap();
    cluster
}

async fn small() -> TestCluster {
    index(&[
        json!({ "_id": "0", "t": "red boat", "k": "a", "n": 1, "x": 0.5, "d": "2024-01-01" }),
        json!({ "_id": "1", "t": "red red", "k": "b", "n": [5, 9], "x": 2, "d": "2024-01-05" }),
        json!({ "_id": "2", "t": "boat", "k": "a", "n": 10, "x": -3, "d": ["2024-02-01", "2024-01-02"] }),
        json!({ "_id": "3", "t": "red boat on the lake", "x": 100 }),
    ])
    .await
}

/// The documents that `query` finds with their scores, by id.
async fn scores(cluster: &TestCluster, query: &Value) -> Vec<(usize, f64)> {
    let answer = cluster.search("p", json!({ "query": query, "size": 1000 })).await;
    let answer = answer.unwrap_or_else(|why| panic!("{query}: {why}"));
    let scored = |hit: &Hit| (hit.id.parse().unwrap(), f64::from(hit.score.unwrap()));
    let mut found: Vec<(usize, f64)> = answer.hits.iter().map(scored).collect();
    found.sort_by_key(|(id, _)| *id);
    found
}

/// The scores are those of Elasticsearch 9.6 for the same documents.
#[tokio::test(flavor = "multi_thread")]
async fn functions_change_scores() {
    let cluster = small().await;
    let (a, zz) = (json!({ "term": { "k": "a" } }), json!({ "term": { "k": "zz" } }));
    let few = json!([
        { "weight": 2 },
        { "filter": a, "weight": 5 },
        { "filter": { "range": { "n": { "gte": 5 } } }, "weight": 0.5 },
    ]);
    for (mut body, wanted) in [
        (json!({ "weight": 2 }), vec![(0, 0.7769157), (1, 1.039318), (3, 0.5062484)]),
        (json!({ "weight": 2, "boost": 3 }), vec![(0, 2.330747), (1, 3.117953), (3, 1.518745)]),
        (json!({ "weight": 20, "max_boost": 3 }), vec![(0, 1.165374), (1, 1.558976), (3, 0.7593725)]),
        (json!({ "weight": 2, "min_score": 0.7 }), vec![(0, 0.7769157), (1, 1.039318)]),
        (json!({ "functions": [], "min_score": 0.4, "boost_mode": "replace" }), vec![(1, 0.5196588)]),
        (
            json!({ "functions": few, "score_mode": "multiply" }),
            vec![(0, 3.884578), (1, 0.5196588), (3, 0.5062484)],
        ),
        (
            json!({ "functions": few, "score_mode": "sum" }),
            vec![(0, 2.719205), (1, 1.299147), (3, 0.5062484)],
        ),
        (
            json!({ "functions": few, "score_mode": "avg" }),
            vec![(0, 0.3884578), (1, 0.5196588), (3, 0.2531242)],
        ),
        (
            json!({ "functions": few, "score_mode": "first" }),
            vec![(0, 0.7769157), (1, 1.039318), (3, 0.5062484)],
        ),
        (
            json!({ "functions": few, "score_mode": "max" }),
            vec![(0, 1.942289), (1, 1.039318), (3, 0.5062484)],
        ),
        (
            json!({ "functions": few, "score_mode": "min" }),
            vec![(0, 0.7769157), (1, 0.2598294), (3, 0.5062484)],
        ),
        (
            json!({ "functions": few, "boost_mode": "replace", "boost": 2 }),
            vec![(0, 10.0), (1, 1.0), (3, 2.0)],
        ),
        (
            json!({ "functions": few, "boost_mode": "sum", "boost": 2 }),
            vec![(0, 10.77692), (1, 2.039318), (3, 2.506248)],
        ),
        (
            json!({ "functions": few, "boost_mode": "avg", "boost": 2 }),
            vec![(0, 5.388458), (1, 1.019659), (3, 1.253124)],
        ),
        (
            json!({ "functions": few, "boost_mode": "max", "boost": 2 }),
            vec![(0, 10.0), (1, 1.039318), (3, 2.0)],
        ),
        (
            json!({ "functions": few, "boost_mode": "min", "boost": 2 }),
            vec![(0, 0.7769157), (1, 1.0), (3, 0.5062484)],
        ),
        (
            json!({ "functions": [{ "filter": zz, "weight": 5 }], "boost_mode": "replace" }),
            vec![(0, 1.0), (1, 1.0), (3, 1.0)],
        ),
        (
            json!({ "functions": [{ "weight": 0 }, { "weight": 0 }], "score_mode": "sum" }),
            vec![(0, 0.3884578), (1, 0.5196588), (3, 0.2531242)],
        ),
        (
            json!({ "field_value_factor": { "field": "n", "missing": 3, "factor": 1.5, "modifier": "log1p" }, "boost_mode": "replace" }),
            vec![(0, 0.39794), (1, 0.9294189), (3, 0.7403627)],
        ),
        (
            json!({ "field_value_factor": { "field": "d", "missing": 1, "modifier": "log" }, "boost_mode": "replace" }),
            vec![(0, 12.23149), (1, 12.23157), (3, 0.0)],
        ),
        (
            json!({ "field_value_factor": { "field": "zz", "missing": 2 }, "boost_mode": "replace" }),
            vec![(0, 2.0), (1, 2.0), (3, 2.0)],
        ),
        (
            json!({ "gauss": { "n": { "origin": 5, "scale": 4, "offset": 2, "decay": 0.2 } }, "boost_mode": "replace" }),
            vec![(0, 0.6687403), (1, 1.0), (3, 1.0)],
        ),
        (
            json!({ "exp": { "n": { "origin": "5", "scale": "4" }, "multi_value_mode": "avg" }, "boost_mode": "replace" }),
            vec![(0, 0.5), (1, 0.5_f64.sqrt()), (3, 1.0)],
        ),
        (
            json!({ "linear": { "x": { "origin": 0, "scale": 60 }, "multi_value_mode": "max" }, "boost_mode": "replace" }),
            vec![(0, 0.9958333), (1, 0.9833333), (3, 0.1666667)],
        ),
        (
            json!({ "linear": { "d": { "origin": "2024-01-03", "scale": "10d", "offset": "36h", "decay": 0.3 } }, "boost_mode": "replace" }),
            vec![(0, 0.965), (1, 0.965), (3, 1.0)],
        ),
        (
            json!({ "gauss": { "d": { "origin": "2024-01-03||+1d", "scale": "48h" } }, "boost_mode": "replace" }),
            vec![(0, 0.2102241), (1, 0.8408964), (3, 1.0)],
        ),
        (
            json!({ "script_score": { "script": "_score + 1" }, "boost_mode": "replace", "min_score": 1.3 }),
            vec![(0, 1.388458), (1, 1.519659)],
        ),
        (
            json!({ "functions": [{ "filter": a, "weight": 2, "exp": { "n": { "origin": 5, "scale": 4 } } }, { "script_score": { "script": "3" } }], "score_mode": "sum" }),
            vec![(0, 1.553831), (1, 1.558976), (3, 0.7593725)],
        ),
    ] {
        body["query"] = json!({ "match": { "t": "red" } });
        check(&cluster, &json!({ "function_score": body }), &wanted).await;
    }
}

async fn check(cluster: &TestCluster, query: &Value, wanted: &[(usize, f64)]) {
    let found = scores(cluster, query).await;
    let near =
        |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() <= 1e-4 * b.1.max(1e-9);
    let same = found.len() == wanted.len() && found.iter().zip(wanted).all(near);
    assert!(same, "{query}: {found:?} instead of {wanted:?}");

    // A filter finds the same, and an explanation comes to the same.
    let filtered = scores(cluster, &json!({ "bool": { "filter": query } })).await;
    assert!(filtered.iter().map(|(id, _)| id).eq(found.iter().map(|(id, _)| id)), "{query}");
    let explained = cluster.search("p", json!({ "query": query, "explain": true })).await.unwrap();
    for hit in explained.hits {
        let explained = serde_json::to_value(&hit).unwrap()["_explanation"]["value"].as_f64().unwrap();
        let score = f64::from(hit.score.unwrap());
        assert!((explained - score).abs() <= 1e-5 * score, "{query}: {explained} for {score}");
    }
}

/// These scores are also those of Elasticsearch.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_nearer_counts_for_more() {
    let cluster = small().await;
    let near = |options: Value| {
        let mut clause = json!({ "field": "d", "origin": "2024-01-02T12:00:00Z", "pivot": "2d" });
        clause.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "distance_feature": clause })
    };
    let half = near(json!({ "boost": 0.5 }));
    for (query, wanted) in [
        (near(json!({})), vec![(0, 0.5714267), (1, 0.4444456), (2, 0.7999963)]),
        (near(json!({ "boost": 3 })), vec![(0, 1.71428), (1, 1.333337), (2, 2.399989)]),
        // A day goes on until its end.
        (near(json!({ "origin": "2024-01-04" })), vec![(0, 0.3333333), (1, 1.0), (2, 0.4)]),
        (
            near(json!({ "origin": "2024-01-01||+1M/M", "pivot": "36h" })),
            vec![(0, 0.02439024), (1, 0.02608696), (2, 0.04918033)],
        ),
        (
            json!({ "bool": { "must": { "match": { "t": "red" } }, "should": half } }),
            vec![(0, 0.6741712), (1, 0.7418816), (3, 0.2531242)],
        ),
        (near(json!({ "field": "zz" })), vec![]),
    ] {
        check(&cluster, &query, &wanted).await;
    }
    for (options, wanted) in [
        (
            json!({ "field": "n" }),
            "Illegal data type of [integer]![distance_feature] query can only be run on",
        ),
        (json!({ "pivot": "0d" }), "pivotDistance must be > 0, got 0"),
        (json!({ "pivot": "-1d" }), "-1d"),
        (json!({ "pivot": "2" }), "unit is missing or unrecognized"),
        (json!({ "pivot": 2 }), "pivot doesn't support values of type: VALUE_NUMBER"),
        (json!({ "pivot": null, "origin": null }), "Required [origin, pivot]"),
        (json!({ "origin": "soon" }), "failed to parse date field [soon]"),
        (json!({ "scale": 1 }), "unknown field [scale]"),
    ] {
        let query = near(options);
        let error = cluster.search("p", json!({ "query": query })).await.unwrap_err();
        assert!(format!("{error:?}").contains(wanted), "{query}: {error:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn functions_that_go_wrong() {
    let cluster = small().await;
    let all = json!({ "match_all": {} });
    for (body, wanted) in [
        (json!({ "field_value_factor": { "field": "n" } }), "Missing value for field [n]"),
        (json!({ "field_value_factor": { "field": "zz" } }), "Unable to find a field mapper for field [zz]"),
        (
            json!({ "field_value_factor": { "field": "x", "modifier": "ln", "missing": 1 } }),
            "must not produce negative scores, but got: [",
        ),
        (json!({ "weight": 2, "max_boost": -1 }), "function score query returned an invalid score: -1.0"),
        (json!({ "field_value_factor": { "field": "x", "modifier": "sqrt" } }), "invalid score: NaN for doc"),
        (json!({ "script_score": { "script": "-1" } }), "must not produce negative scores, but got: [-1.0]"),
        (json!({ "script_score": {} }), "script_score requires 'script' field"),
        (json!({ "field_value_factor": { "field": "k" } }), "[k] is not a field of numbers"),
        (json!({ "field_value_factor": { "field": "t" } }), "Fielddata is disabled on [t]"),
        (json!({ "gauss": { "k": { "origin": 1, "scale": 1 } } }), "only numeric types are supported"),
        (json!({ "gauss": { "zz": { "origin": 1, "scale": 1 } } }), "unknown field [zz]"),
        (json!({ "gauss": { "n": { "scale": 1 } } }), "both [scale] and [origin] must be set"),
        (json!({ "gauss": { "n": { "origin": 1, "scale": 0 } } }), "scale must be > 0.0"),
        (json!({ "gauss": { "n": { "origin": 1, "scale": 1, "decay": 1 } } }), "decay must be in the range"),
        (json!({ "gauss": { "n": { "origin": 1, "scale": 1, "offset": -1 } } }), "offset must be > 0.0"),
        (json!({ "gauss": { "d": { "origin": "2024", "scale": "1" } } }), "unit is missing or unrecognized"),
        (json!({ "exp": { "n": { "origin": 1, "scale": 1, "foo": 1 } } }), "parameter [foo] not supported!"),
        (json!({ "linear": {} }), "malformed score function score parameters."),
        (json!({ "random_score": { "seed": 1, "field": "zz" } }), "Field [zz] is not mapped"),
        (json!({ "random_score": { "seed": 1.5 } }), "random_score seed must be an int, long or string"),
        (json!({ "weight": -1 }), "[weight] cannot be negative"),
        (json!({ "weight": 1, "random_score": {} }), "use [functions] array if you want to define several"),
        (json!({ "weight": 1, "functions": [] }), "you can either define [functions] array or a single"),
        (json!({ "functions": [{ "filter": all }] }), "an entry in functions list is missing a function."),
        (json!({ "functions": [{ "foo": {} }] }), "field [foo] is not supported"),
        (json!({ "functions": [{ "gauss": {}, "exp": {} }] }), "malformed score function"),
        (json!({ "score_mode": "zz" }), "ScoreMode.ZZ"),
        (json!({ "boost_mode": "zz" }), "CombineFunction.ZZ"),
        (json!({ "foo": 1 }), "field [foo] is not supported"),
    ] {
        let query = json!({ "function_score": body });
        let error = cluster.search("p", json!({ "query": query })).await.unwrap_err();
        assert!(format!("{error:?}").contains(wanted), "{query}: {error:?}");
    }
    // It is only wrong where there is something to score.
    let nothing = json!({ "function_score": {
        "query": { "match_none": {} }, "field_value_factor": { "field": "zz" }
    } });
    assert_eq!(scores(&cluster, &nothing).await, []);
    // Nobody misses the value of a document that has gone.
    let factor = json!({ "function_score": { "field_value_factor": { "field": "n" } } });
    let gone = DocInput { id: Some("3".into()), action: Action::Delete, ..DocInput::default() };
    cluster.ingest.write("p", vec![gone]).await.unwrap();
    assert_eq!(scores(&cluster, &factor).await, [(0, 1.0), (1, 5.0), (2, 10.0)]);
}

/// The same seed gives a document the same number whatever becomes of its
/// split.
#[tokio::test(flavor = "multi_thread")]
async fn chance_can_be_repeated() {
    let docs: Vec<Value> =
        (0..60).map(|n| json!({ "_id": n.to_string(), "n": n, "k": format!("k{n}") })).collect();
    let cluster = index(&docs[..20]).await;
    // Each commit counts its documents from zero.
    for doc in &docs[20..] {
        cluster.ingest_docs("p", std::slice::from_ref(doc)).await.unwrap();
    }
    let random = |options: Value| json!({ "function_score": { "random_score": options } });
    let by = [
        json!({ "seed": 1 }),
        json!({ "seed": 1, "field": "_seq_no" }),
        json!({ "seed": 2, "field": "_seq_no" }),
        json!({ "seed": "one", "field": "k" }),
        json!({ "seed": 1, "field": "n" }),
    ];
    let mut before = Vec::new();
    for options in &by {
        let found = scores(&cluster, &random(options.clone())).await;
        let mut different: Vec<u64> = found.iter().map(|(_, score)| score.to_bits()).collect();
        different.sort_unstable();
        different.dedup();
        assert_eq!((found.len(), different.len()), (60, 60), "{options}");
        assert!(found.iter().all(|(_, score)| (0.0..1.0).contains(score)), "{options}");
        before.push(found);
    }
    assert_eq!(before[0], before[1]);
    assert_ne!(before[1], before[2]);

    cluster.ingest.force_merge("p").await.unwrap();
    for (options, before) in by.iter().zip(&before) {
        assert_eq!(&scores(&cluster, &random(options.clone())).await, before, "{options}");
    }
    // Without a seed it is another number each time.
    let anything = random(json!({}));
    assert_ne!(scores(&cluster, &anything).await, scores(&cluster, &anything).await);
}
