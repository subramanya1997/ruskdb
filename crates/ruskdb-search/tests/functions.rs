//! Queries that go by numbers in documents: `function_score` and `terms_set`.

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use ruskdb_common::IndexConfig;
use ruskdb_ingest::{Action, DocInput};
use ruskdb_search::{Hit, SearchRequest};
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

/// Deletes a document.
async fn delete(cluster: &TestCluster, id: &str) {
    let gone = DocInput { id: Some(id.into()), action: Action::Delete, ..DocInput::default() };
    cluster.ingest.write("p", vec![gone]).await.unwrap();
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
    // What a function adds is worth nothing either.
    let sum = json!({ "function_score": {
        "query": { "match": { "t": "red" } }, "functions": few, "boost_mode": "sum", "min_score": 3,
    } });
    let nothing = json!({ "bool": { "must": sum, "boost": 0 } });
    check(&cluster, &nothing, &[(0, 0.0)]).await;
}

async fn check(cluster: &TestCluster, query: &Value, wanted: &[(usize, f64)]) {
    check_scores(cluster, query, wanted).await;
    // A filter finds the same.
    let filtered = scores(cluster, &json!({ "bool": { "filter": query } })).await;
    assert!(filtered.iter().map(|(id, _)| id).eq(wanted.iter().map(|(id, _)| id)), "{query}");
}

async fn check_scores(cluster: &TestCluster, query: &Value, wanted: &[(usize, f64)]) {
    let found = scores(cluster, query).await;
    let near =
        |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() <= 1e-4 * b.1.max(1e-9);
    let same = found.len() == wanted.len() && found.iter().zip(wanted).all(near);
    assert!(same, "{query}: {found:?} instead of {wanted:?}");
    // An explanation comes to the same.
    let explained = cluster.search("p", json!({ "query": query, "explain": true })).await.unwrap();
    for hit in explained.hits {
        let explained = serde_json::to_value(&hit).unwrap()["_explanation"]["value"].as_f64().unwrap();
        let score = f64::from(hit.score.unwrap());
        assert!((explained - score).abs() <= 1e-5 * score, "{query}: {explained} for {score}");
    }
}

/// It goes to the query in a function, wherever that is, and not to what the
/// function adds. The scores are those of Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn a_boost_around_functions_goes_to_their_queries() {
    let cluster = small().await;
    let (red, boat) = (json!({ "match": { "t": "red" } }), json!({ "match": { "t": "boat" } }));
    let by = |mode: &str| {
        let factor = json!({ "field": "n", "missing": 1 });
        json!({ "function_score": { "query": red, "field_value_factor": factor, "boost_mode": mode } })
    };
    let mut large = by("sum");
    large["function_score"]["min_score"] = json!(1.9);
    let mut unscored = by("sum");
    unscored["function_score"]["boost"] = json!(0);
    let squared =
        json!({ "script_score": { "script": "_score * _score" }, "boost_mode": "replace", "query": red });
    let one_more = json!({ "query": red, "script": { "source": "_score + 1" }, "min_score": 3 });
    let deep = json!({ "bool": { "must": by("max"), "boost": 2 } });
    for (query, wanted) in [
        (
            json!({ "bool": { "must": by("sum"), "should": boat, "boost": 2.5 } }),
            vec![(0, 2.942289), (1, 6.299147), (3, 2.265621)],
        ),
        (json!({ "bool": { "must": by("replace"), "boost": 2.5 } }), vec![(0, 1.0), (1, 5.0), (3, 1.0)]),
        (
            json!({ "dis_max": { "queries": [by("avg"), boat], "tie_breaker": 0.5, "boost": 2.5 } }),
            vec![(0, 1.471144), (1, 3.149574), (2, 1.181754), (3, 1.13281)],
        ),
        (json!({ "dis_max": { "queries": [deep], "boost": 1.5 } }), vec![(0, 1.165373), (1, 5.0), (3, 1.0)]),
        (
            json!({ "boosting": { "positive": by("min"), "negative": boat, "negative_boost": 0.5, "boost": 2.5 } }),
            vec![(0, 0.4855723), (1, 1.299147), (3, 0.3164052)],
        ),
        // Of these alone it is for all that comes out.
        (
            json!({ "bool": {
                "must": { "boosting": { "positive": by("sum"), "negative": boat, "negative_boost": 0.5 } },
                "boost": 2.5,
            } }),
            vec![(0, 1.735572), (1, 13.799147), (3, 1.566405)],
        ),
        (json!({ "bool": { "must": large, "boost": 2.5 } }), vec![(0, 1.971144), (1, 6.299147)]),
        (
            json!({ "bool": { "must": { "function_score": squared }, "boost": 2.5 } }),
            vec![(0, 0.9431216), (1, 1.687783), (3, 0.400449)],
        ),
        (
            json!({ "bool": { "must": { "script_score": one_more }, "boost": 2.5 } }),
            vec![(0, 3.471144), (1, 3.799147), (3, 3.132811)],
        ),
        // Without any it is a filter, in which nothing is boosted.
        (json!({ "bool": { "must": large, "boost": 0 } }), vec![(1, 0.0)]),
        (unscored, vec![(0, 0.0), (1, 0.0), (3, 0.0)]),
    ] {
        check_scores(&cluster, &query, &wanted).await;
    }
}

/// The name of a function's filter comes with the factor of the function, as
/// in Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn names_of_filters_score_as_the_functions_do() {
    let cluster = small().await;
    let on =
        |name: &str, value: &str| json!({ "term": { "k": { "value": value, "_name": name, "boost": 3 } } });
    let functions = json!([
        { "filter": on("a", "a"), "field_value_factor": { "field": "n", "factor": 2 }, "weight": 3 },
        { "filter": on("b", "b"), "weight": 0 },
        { "filter": { "match_all": { "_name": "all" } }, "script_score": { "script": "_score + 1" } },
        // Its parts are named as anywhere else.
        { "filter": { "bool": { "must": on("part", "a"), "_name": "whole" } }, "weight": 7 },
        { "filter": { "bool": { "filter": { "term": { "n": { "value": 5, "_name": "inner" } } } } }, "weight": 7 },
    ]);
    let query = json!({ "function_score": {
        "query": { "constant_score": { "filter": { "match_all": {} }, "boost": 4 } },
        "functions": functions, "_name": "top",
    } });
    let mut request = SearchRequest::from_json(&json!({ "query": query })).unwrap();
    request.named_scores = true;
    let answer = cluster.search.search("p", &request).await.unwrap();
    assert_eq!(answer.hits.len(), 4);
    for hit in answer.hits {
        let hit = serde_json::to_value(&hit).unwrap();
        let names = &hit["matched_queries"];
        let score = |name: &str| names.get(name).and_then(Value::as_f64);
        let (a, b, part, inner) = match hit["_id"].as_str().unwrap() {
            "0" => (Some(6.0), None, true, None),
            "1" => (None, Some(0.0), false, Some(1.0)),
            "2" => (Some(60.0), None, true, None),
            _ => (None, None, false, None),
        };
        assert_eq!((score("a"), score("b"), score("all")), (a, b, Some(5.0)), "{hit}");
        assert_eq!((score("part").is_some(), score("whole")), (part, part.then_some(7.0)), "{hit}");
        assert_eq!((score("inner"), score("top")), (inner, hit["_score"].as_f64()), "{hit}");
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
    delete(&cluster, "3").await;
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

/// Every document says how many of the terms it wants. The scores are those of
/// Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn documents_say_how_many_terms_they_need() {
    let cluster = index(&[
        json!({ "_id": "0", "k": ["a", "b"], "n": 2, "x": 2.9, "d": 2 }),
        json!({ "_id": "1", "k": ["a"], "n": [5, 1], "x": 1.0, "d": 1 }),
    ])
    .await;
    let more = [
        json!({ "_id": "2", "k": ["a", "b", "c"], "n": -3, "x": 0.0, "d": 0 }),
        json!({ "_id": "3", "k": ["a", "b"] }),
    ];
    cluster.ingest_docs("p", &more).await.unwrap();
    let set = |mut options: Value| {
        options["terms"] = json!(["a", "b", "c"]);
        json!({ "terms_set": { "k": options } })
    };
    let script = |source: &str| set(json!({ "minimum_should_match_script": { "source": source } }));
    let field = |name: &str| set(json!({ "minimum_should_match_field": name }));
    let by_length = script("doc['n'].size() == 0 ? 3 : doc['n'].value");
    for (query, wanted) in [
        (field("n"), vec![0, 1, 2]),
        (field("x"), vec![0, 1, 2]),
        (field("d"), vec![0, 1, 2]),
        (by_length.clone(), vec![0, 1, 2]),
        (script("params.num_terms - 1"), vec![0, 2, 3]),
        (script("params.nothing"), vec![]),
        (set(json!({ "minimum_should_match": 2 })), vec![0, 2, 3]),
        (set(json!({ "minimum_should_match": "50%" })), vec![0, 1, 2, 3]),
        (set(json!({ "minimum_should_match": 4 })), vec![]),
        // Only those that have a length are shown to the script.
        (
            json!({ "bool": { "must": script("doc['n'].value"), "filter": { "exists": { "field": "n" } } } }),
            vec![0, 1, 2],
        ),
        (json!({ "bool": { "must": { "match_all": {} }, "must_not": field("n") } }), vec![3]),
    ] {
        let found: Vec<usize> = scores(&cluster, &query).await.into_iter().map(|(id, _)| id).collect();
        assert_eq!(found, wanted, "{query}");
        let counted = cluster.search("p", json!({ "size": 0, "query": query })).await.unwrap();
        assert_eq!(counted.total, wanted.len() as u64, "{query}");
    }
    check(&cluster, &by_length, &[(0, 0.580845), (1, 0.132453), (2, 2.094411)]).await;
    check(&cluster, &field("n"), &[(0, 0.580845), (1, 0.132453), (2, 2.094411)]).await;
    // One that is named twice counts twice.
    let twice = json!({ "terms": ["a", "a"], "minimum_should_match_field": "n", "boost": 2 });
    let twice = json!({ "terms_set": { "k": twice } });
    check(&cluster, &twice, &[(0, 0.529812), (1, 0.529812), (2, 0.529812)]).await;

    let without = script("doc['n'].value");
    for (query, why) in [
        (without.clone(), "A document doesn't have a value for a field"),
        (field("k"), "holds no numbers"),
        (field("nope"), "failed to find minimum_should_match field [nope]"),
        (set(json!({})), "No minimum should match has been specified"),
        (set(json!({ "minimum_should_match": 1, "minimum_should_match_field": "n" })), "more than one of"),
        (json!({ "terms_set": { "k": ["a"] } }), "unknown token [START_ARRAY]"),
    ] {
        let error = cluster.search("p", json!({ "query": query })).await.unwrap_err();
        assert!(format!("{error:?}").contains(why), "{query}: {error:?}");
    }
    // Nobody misses the number of a document that has gone.
    delete(&cluster, "3").await;
    assert_eq!(scores(&cluster, &without).await.len(), 3);
}

/// Makes a query of another.
type Around<'a> = Box<dyn Fn(&Value) -> Value + 'a>;

/// Without a script scores are worked out in one go, which has to come to the
/// same as in steps.
#[tokio::test(flavor = "multi_thread")]
async fn scores_do_not_depend_on_how_matches_are_found() {
    let mut random = StdRng::seed_from_u64(11);
    let mut doc = |id: usize| {
        let words =
            (0..random.random_range(1..9)).map(|_| ["red", "boat", "lake", "sea"][random.random_range(0..4)]);
        let words = words.collect::<Vec<_>>().join(" ");
        let k = ["a", "b", "c"][random.random_range(0..3)];
        json!({ "_id": id.to_string(), "t": words, "k": k, "n": random.random_range(1..5), "x": random.random_range(0..90) })
    };
    let docs: Vec<Value> = (0..600).map(&mut doc).collect();
    let cluster = index(&docs[..250]).await;
    cluster.ingest_docs("p", &docs[250..]).await.unwrap();
    // Some documents are gone, and others have changed.
    let again: Vec<Value> = (0..600).step_by(7).map(&mut doc).collect();
    cluster.ingest_docs("p", &again).await.unwrap();

    let stepwise =
        |query: &Value| json!({ "bool": { "must": query, "filter": { "script": { "script": "true" } } } });
    let words = json!({ "match": { "t": "red boat" } });
    let phrase = json!({ "match_phrase": { "t": { "query": "red boat", "slop": 1 } } });
    let (some, most) = (json!({ "term": { "k": "a" } }), json!({ "range": { "n": { "gte": 2 } } }));
    let weights = json!([{ "filter": some, "weight": 3 }, { "filter": most, "weight": 0.5 }]);
    let factor = json!([{ "field_value_factor": { "field": "x", "modifier": "log1p" } }]);
    let around: Vec<Around<'_>> = vec![
        Box::new(
            |query| json!({ "boosting": { "positive": query, "negative": some, "negative_boost": 0.3 } }),
        ),
        Box::new(
            |query| json!({ "boosting": { "positive": query, "negative": most, "negative_boost": 4, "boost": 2 } }),
        ),
        Box::new(
            |query| json!({ "boosting": { "positive": query, "negative": some, "negative_boost": 0.7, "boost": 3.3 } }),
        ),
        Box::new(
            |query| json!({ "boosting": { "positive": query, "negative": some, "negative_boost": 0, "boost": 0.7 } }),
        ),
        Box::new(|query| json!({ "function_score": { "query": query, "functions": weights, "boost": 3 } })),
        Box::new(
            |query| json!({ "function_score": { "query": query, "functions": factor, "boost_mode": "replace" } }),
        ),
    ];
    let mut pairs = Vec::new();
    for query in [&words, &most, &phrase, &json!({ "bool": { "must": words, "filter": some } })] {
        pairs.extend(around.iter().map(|around| (around(query), around(&stepwise(query)))));
    }
    let terms = |more: usize| {
        let more = (0..more).map(|n| format!("none{n}"));
        let terms: Vec<String> =
            ["red", "boat", "lake", "sea"].map(String::from).into_iter().chain(more).collect();
        json!({ "terms_set": { "t": { "terms": terms, "minimum_should_match_field": "n" } } })
    };
    pairs.push((terms(0), terms(20)));
    for (straight, stepwise) in pairs {
        let wanted = scores(&cluster, &stepwise).await;
        assert!(wanted.len() > 40, "{straight}");
        assert_eq!(scores(&cluster, &straight).await, wanted, "{straight}");
        // As one clause of others, which ask it about their documents.
        let within = |query: &Value| json!({ "bool": { "must": [query, { "term": { "k": "b" } }] } });
        assert_eq!(
            scores(&cluster, &within(&straight)).await,
            scores(&cluster, &within(&stepwise)).await,
            "{straight}"
        );
        assert_eq!(
            cluster.search.count("p", Some(straight.clone())).await.unwrap(),
            wanted.len() as u64,
            "{straight}"
        );
        // The best alone, for which not all have to be looked at.
        let best = json!({ "query": straight, "size": 20, "track_total_hits": false });
        let best = cluster.search("p", best).await.unwrap();
        let best: Vec<f64> = best.hits.iter().map(|hit| f64::from(hit.score.unwrap())).collect();
        let mut all: Vec<f64> = wanted.iter().map(|(_, score)| *score).collect();
        all.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(best, all[..20], "{straight}");
    }
}

/// A script or a function may not make sense of every document. That is told
/// for all that are found, but for no others.
#[tokio::test(flavor = "multi_thread")]
async fn negative_queries_fail_for_documents_that_are_found() {
    let over_five = json!({ "script": { "script": "doc['n'].value > 5" } });
    let positive_only = json!({ "function_score": {
        "query": { "match_all": {} }, "field_value_factor": { "field": "x" }, "min_score": 1,
    } });
    let boosting = |negative: &Value, factor: f64| json!({ "boosting": { "positive": { "match": { "t": "red boat" } }, "negative": negative, "negative_boost": factor } });
    // One has no number, and one a number below zero.
    let cluster = small().await;
    for negative in [&over_five, &positive_only] {
        cluster.search("p", json!({ "query": boosting(negative, 0.5) })).await.unwrap_err();
    }
    delete(&cluster, "2").await;
    delete(&cluster, "3").await;
    for negative in [&over_five, &positive_only] {
        for factor in [0.5, 2.0] {
            let query = boosting(negative, factor);
            assert_eq!(scores(&cluster, &query).await.len(), 2, "{query}");
            let within = json!({ "bool": { "should": [query] } });
            assert_eq!(scores(&cluster, &within).await.len(), 2, "{within}");
            let best = json!({ "query": query, "size": 1, "track_total_hits": false });
            assert_eq!(cluster.search("p", best).await.unwrap().hits.len(), 1, "{query}");
        }
    }

    // It does not depend on how many of the best are wanted.
    let good = |_| json!({ "t": "red red red", "n": 1, "x": 1 });
    let mut docs: Vec<Value> = (0..601).map(good).collect();
    docs[300] = json!({ "t": "red a b c d e f g h i j k l m", "x": -1 });
    let cluster = index(&docs).await;
    for negative in [&over_five, &positive_only] {
        for size in [1, 10, 700] {
            let body = json!({ "query": boosting(negative, 0.5), "size": size, "track_total_hits": false });
            assert!(cluster.search("p", body.clone()).await.is_err(), "{body}");
        }
    }
}

/// Asked whether it finds a document, a range may name one after the last.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_asked_about_what_comes_after_the_last_document() {
    for count in [64, 65, 128] {
        let doc = |id: usize| json!({ "_id": id.to_string(), "t": "red", "n": if id + 1 == count { 0 } else { id % 7 } });
        let docs: Vec<Value> = (0..count).map(doc).collect();
        let cluster = index(&docs).await;
        delete(&cluster, "3").await;
        let wanted = (0..count - 1).filter(|id| *id != 3 && (1..5).contains(&(id % 7))).count();
        let ranged = json!({ "script_score": {
            "query": { "range": { "n": { "gte": 1, "lt": 5 } } }, "script": { "source": "_score + 1" },
        } });
        let (all, best) =
            (json!({ "bool": { "must": [ranged] } }), json!({ "dis_max": { "queries": [ranged] } }));
        for query in [&all, &best] {
            let red = json!({ "match": { "t": "red" } });
            for query in [
                query.clone(),
                json!({ "function_score": { "query": query, "weight": 2 } }),
                json!({ "boosting": { "positive": query, "negative": red, "negative_boost": 0.5 } }),
            ] {
                assert_eq!(scores(&cluster, &query).await.len(), wanted, "{count}: {query}");
            }
        }
    }
}

/// A script that says something else each time is asked once.
#[tokio::test(flavor = "multi_thread")]
async fn a_document_has_one_score() {
    let docs: Vec<Value> = (0..300).map(|id| json!({ "_id": id.to_string(), "t": "red", "n": id })).collect();
    let cluster = index(&docs).await;
    let query = json!({ "function_score": {
        "query": { "match": { "t": "red" } },
        "script_score": { "script": { "source": "Math.random()" } },
        "boost_mode": "replace",
    } });
    for sort in [json!(["_score"]), json!(["_score", "n"])] {
        let body = json!({ "query": query, "min_score": 0.5, "size": 300, "sort": sort });
        let found = cluster.search("p", body).await.unwrap();
        let scores: Vec<f32> = found.hits.iter().map(|hit| hit.score.unwrap()).collect();
        assert!(!scores.is_empty() && scores.iter().all(|score| *score >= 0.5), "{sort}: {scores:?}");
    }
}
