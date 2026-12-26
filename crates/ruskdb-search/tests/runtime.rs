//! Runtime fields in searches: finding, sorting and showing documents by
//! values that are made while searching.

use std::time::{Duration, Instant};

use ruskdb_common::{Error, IndexConfig};
use ruskdb_ingest::{Action, DocInput};
use ruskdb_search::{SearchResponse, Validation};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

/// Four trips in two splits. The mapping knows how to make `pace` and
/// `season`, and where to find `note`.
async fn trips() -> TestCluster {
    let cluster = TestCluster::new();
    let mapping = json!({
        "dynamic": "false",
        "runtime": {
            "pace": { "type": "double", "script": "if (doc['km'].size() > 0) emit(doc['km'].value / 2.0)" },
            "season": { "type": "keyword", "script": {
                "source": "emit(doc['at'].value.getMonthValue() < params.june ? 'spring' : 'autumn'); emit('any')",
                "params": { "june": 6 }
            } },
            "note": { "type": "long" },
        },
        "properties": {
            "to": { "type": "keyword" },
            "km": { "type": "long" },
            "at": { "type": "date" },
            "text": { "type": "text" },
        }
    });
    let config = json!({ "name": "trips", "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let splits = [
        [
            json!({ "_id": "a", "to": "Lund", "km": 10, "at": "2024-03-01", "text": "along the coast",
                    "note": [7, "3", "x"] }),
            json!({ "_id": "b", "to": "Oslo", "km": 40, "at": "2024-09-01", "text": "by night" }),
        ],
        [
            json!({ "_id": "c", "to": "Bergen", "km": 25, "at": "2023-10-05", "text": "through the hills",
                    "note": 5 }),
            json!({ "_id": "d", "to": "Lund", "at": "2024-04-09", "text": "the coast again" }),
        ],
    ];
    for docs in splits {
        cluster.ingest_docs("trips", &docs).await.unwrap();
    }
    assert_eq!(cluster.num_splits("trips").await, 2);
    cluster
}

fn ids(found: &SearchResponse) -> Vec<&str> {
    found.hits.iter().map(|hit| hit.id.as_str()).collect()
}

/// Whom a query finds, in the order of their names.
async fn found(cluster: &TestCluster, query: Value) -> Vec<String> {
    let body = json!({ "query": query });
    let result = cluster.search("trips", body).await.unwrap_or_else(|error| panic!("{query}: {error}"));
    let mut found: Vec<String> = ids(&result).into_iter().map(String::from).collect();
    found.sort();
    found
}

/// The reason at the bottom of an error.
async fn failure(cluster: &TestCluster, body: Value) -> String {
    failure_in("trips", cluster, body).await
}

async fn failure_in(index: &str, cluster: &TestCluster, body: Value) -> String {
    let problem = match cluster.search(index, body.clone()).await {
        Ok(_) => panic!("no problem with {body}"),
        Err(Error::Problem(problem)) => problem,
        Err(error) => return error.to_string(),
    };
    let told = serde_json::to_value(problem).unwrap();
    let mut at = &told["failed_shards"][0]["reason"];
    if at.is_null() {
        at = &told;
    }
    while at["caused_by"].is_object() {
        at = &at["caused_by"];
    }
    at["reason"].as_str().unwrap_or_default().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_go_by_values_that_are_made() {
    let trips = trips().await;
    for (query, expected) in [
        (json!({ "term": { "season": "autumn" } }), "bc"),
        (json!({ "term": { "season": { "value": "AUTUMN", "case_insensitive": true } } }), "bc"),
        (json!({ "terms": { "pace": [5, 20.0] } }), "ab"),
        (json!({ "match": { "season": "spring" } }), "ad"),
        (json!({ "range": { "pace": { "gt": 5, "lte": 20 } } }), "bc"),
        (json!({ "range": { "season": { "lt": "b" } } }), "abcd"),
        (json!({ "exists": { "field": "pace" } }), "abc"),
        (json!({ "prefix": { "season": "sp" } }), "ad"),
        (json!({ "wildcard": { "season": "*u?u*" } }), "bc"),
        (json!({ "regexp": { "season": "s.*g" } }), "ad"),
        (json!({ "fuzzy": { "season": "sprint" } }), "ad"),
        // Found in the source, where some of it is no number.
        (json!({ "term": { "note": 3 } }), "a"),
        (json!({ "range": { "note": { "gte": 5 } } }), "ac"),
        (json!({ "bool": { "must_not": { "exists": { "field": "note" } } } }), "bd"),
        (
            json!({ "bool": { "filter": [{ "term": { "season": "any" } }, { "match": { "text": "coast" } }] } }),
            "ad",
        ),
    ] {
        assert_eq!(found(&trips, query.clone()).await.concat(), expected, "{query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn query_strings_know_runtime_fields() {
    let trips = trips().await;
    for (text, expected) in [
        ("season:autumn", "bc"),
        ("season:sp*", "ad"),
        ("season:s*g", "ad"),
        ("pace:[5 TO 13]", "ac"),
        ("pace:{5 TO 13]", "c"),
        ("season:spring AND coast", "ad"),
        ("season:autumn AND NOT to:Oslo", "c"),
        ("night (autumn)", "bc"),
        // Words side by side are one value of a keyword field.
        ("night autumn", "b"),
        ("season:(spring OR any)", "abcd"),
    ] {
        let query = json!({ "query_string": { "query": text } });
        assert_eq!(found(&trips, query).await.concat(), expected, "{text}");
    }
    let one = json!({ "query_string": { "query": "spring", "fields": ["season", "text"] } });
    assert_eq!(found(&trips, one).await.concat(), "ad");
    let pattern = json!({ "query_string": { "query": "spring", "fields": ["sea*"] } });
    assert_eq!(found(&trips, pattern).await.concat(), "ad");
    let other = json!({ "query_string": { "query": "spring", "fields": ["text"] } });
    assert_eq!(found(&trips, other).await.concat(), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_match_of_a_runtime_field_scores_the_same() {
    let trips = trips().await;
    let query = json!({ "term": { "season": { "value": "autumn", "boost": 2.5 } } });
    let result = trips.search("trips", json!({ "query": query })).await.unwrap();
    assert_eq!(result.hits.iter().map(|hit| hit.score).collect::<Vec<_>>(), [Some(2.5), Some(2.5)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn functions_calculate_with_runtime_fields_and_numbers_kept_apart() {
    let trips = trips().await;
    let scores = async |function: Value| {
        let body = json!({ "sort": "at", "track_scores": true, "query": { "function_score": function } });
        let result = trips.search("trips", body).await;
        result.map(|result| result.hits.iter().map(|hit| hit.score.unwrap()).collect::<Vec<_>>())
    };
    // From the oldest trip on: c, a, d and b.
    let factor = json!({ "field_value_factor": { "field": "pace", "missing": 1, "factor": 2 } });
    assert_eq!(scores(factor).await.unwrap(), [25.0, 10.0, 2.0, 40.0]);
    let decay = json!({ "linear": { "pace": { "origin": 5, "scale": 15 } } });
    assert_eq!(scores(decay).await.unwrap(), [0.75, 1.0, 1.0, 0.5]);
    let versions = json!({ "field_value_factor": { "field": "_version" } });
    assert_eq!(scores(versions).await.unwrap(), [1.0; 4]);
    let numbers = json!({ "field_value_factor": { "field": "_seq_no" } });
    assert_eq!(scores(numbers).await.unwrap(), [2.0, 0.0, 3.0, 1.0]);
    let by_word = scores(json!({ "random_score": { "seed": 1, "field": "season" } })).await.unwrap();
    assert!(by_word[0] == by_word[3] || by_word[1] == by_word[2], "{by_word:?}");
    let words = scores(json!({ "field_value_factor": { "field": "season" } })).await.unwrap_err();
    assert!(format!("{words:?}").contains("[season] is not a field of numbers"), "{words:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_sorted_by_runtime_fields() {
    let trips = trips().await;
    let sorted = async |sort: Value| {
        let result = trips.search("trips", json!({ "sort": sort })).await.unwrap();
        let ids = ids(&result).concat();
        (ids, result.hits.iter().map(|hit| hit.sort[0].clone()).collect::<Vec<_>>())
    };
    let (order, keys) = sorted(json!([{ "pace": "desc" }])).await;
    assert_eq!(
        (order.as_str(), keys),
        ("bcad", vec![json!(20.0), json!(12.5), json!(5.0), json!("-Infinity")])
    );
    let (order, _) = sorted(json!([{ "pace": { "order": "desc", "missing": 13 } }])).await;
    assert_eq!(order, "bdca");
    let (order, keys) = sorted(json!([{ "season": { "order": "desc", "mode": "max" } }, "to"])).await;
    assert_eq!(order, "adcb");
    assert_eq!(keys, ["spring", "spring", "autumn", "autumn"]);
    let (order, _) = sorted(json!([{ "note": { "order": "asc", "mode": "max" } }, "to"])).await;
    assert_eq!(order, "cadb");
    // Going on after what was seen last.
    let body = json!({ "sort": ["pace", "to"], "search_after": [5.0, "Lund"], "size": 1 });
    assert_eq!(ids(&trips.search("trips", body).await.unwrap()), ["c"]);
}

/// Words that scripts make of nested objects, in the orders that Elasticsearch
/// 9.6 gives.
#[tokio::test(flavor = "multi_thread")]
async fn documents_are_sorted_by_words_made_of_nested_objects() {
    let cluster = TestCluster::new();
    let mapping = json!({
        "runtime": {
            "n.r": { "type": "keyword", "script": "if (doc['n.k'].size() > 0) emit(doc['n.k'].value + '!')" },
            "n.m.x": { "type": "keyword", "script": "if (doc['n.m.w'].size() > 0) emit(doc['n.m.w'].value + '?')" },
        },
        "properties": { "id": { "type": "keyword" }, "n": { "type": "nested", "properties": {
            "k": { "type": "keyword" }, "v": { "type": "long" },
            "m": { "type": "nested", "properties": { "w": { "type": "keyword" } } },
        } } },
    });
    let config = json!({ "name": "nests", "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let deep = json!([{ "k": "c", "v": 1, "m": [{ "w": "q" }, { "w": "b" }] }, { "k": "a", "v": 2 }]);
    let documents = [
        json!({ "_id": "1", "id": "1", "n": deep }),
        json!({ "_id": "2", "id": "2", "n": [{ "k": "b", "v": 1, "m": [{ "w": "z" }] }] }),
        json!({ "_id": "3", "id": "3" }),
        json!({ "_id": "4", "id": "4", "n": [{ "v": 5 }, { "k": "d", "v": 3 }] }),
        json!({ "_id": "5", "id": "5" }),
        json!({ "_id": "6", "id": "6", "n": [{ "k": "e", "v": 7 }, { "k": "aa", "v": 0 }, { "k": "zz", "v": 9 }] }),
    ];
    cluster.ingest_docs("nests", &documents).await.unwrap();
    let all = json!({ "path": "n" });
    let small = json!({ "path": "n", "filter": { "range": { "n.v": { "lt": 3 } } } });
    let made = |kind: &str, more: Value| {
        let script = "doc['n.k'].size() > 0 ? doc['n.k'].value : '~'";
        let mut sort = json!({ "type": kind, "script": script, "nested": all });
        sort.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "_script": sort })
    };
    for (sort, order, words) in [
        (json!({ "n.r": { "nested": all } }), "162435", "a! aa! b! d! - -"),
        (json!({ "n.r": { "order": "desc", "nested": all } }), "641235", "zz! d! c! b! - -"),
        (json!({ "n.r": { "order": "desc", "mode": "min", "nested": all } }), "426135", "d! b! aa! a! - -"),
        (json!({ "n.r": { "mode": "max", "nested": all } }), "214635", "b! c! d! zz! - -"),
        (json!({ "n.r": { "order": "desc", "nested": small } }), "126345", "c! b! aa! - - -"),
        // Objects without a value do not count.
        (json!({ "n.r": { "nested": { "path": "n", "max_children": 1 } } }), "214635", "b! c! d! e! - -"),
        (json!({ "n.r": { "nested": { "path": "n", "max_children": 0 } } }), "123456", "- - - - - -"),
        (
            json!({ "n.r": { "nested": { "path": "n", "filter": { "match_none": {} } } } }),
            "123456",
            "- - - - - -",
        ),
        (json!({ "n.r": { "missing": "_first", "nested": all } }), "351624", "- - a! aa! b! d!"),
        (json!({ "n.r": { "missing": "bb", "nested": all } }), "162354", "a! aa! b! bb bb d!"),
        (
            json!({ "n.m.x": { "nested": { "path": "n", "nested": { "path": "n.m" } } } }),
            "123456",
            "b? z? - - - -",
        ),
        (made("string", json!({})), "162435", "a aa b d - -"),
        (made("string", json!({ "mode": "max", "order": "desc" })), "461235", "~ zz c b - -"),
        (made("version", json!({ "order": "desc" })), "461235", "~ zz c b - -"),
    ] {
        let found = cluster.search("nests", json!({ "sort": [sort, "id"] })).await;
        let found = found.unwrap_or_else(|why| panic!("{sort}: {why}"));
        let keys: Vec<&str> = found.hits.iter().map(|hit| hit.sort[0].as_str().unwrap_or("-")).collect();
        assert_eq!((ids(&found).concat().as_str(), keys.join(" ").as_str()), (order, words), "{sort}");
    }
    // Going on after what was seen last.
    let body =
        json!({ "sort": [{ "n.r": { "nested": all } }, "id"], "search_after": ["aa!", "6"], "size": 2 });
    assert_eq!(ids(&cluster.search("nests", body).await.unwrap()), ["2", "4"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_fields_are_shown() {
    let trips = trips().await;
    let body = json!({
        "query": { "ids": { "values": ["a"] } },
        "runtime_mappings": { "day": { "type": "date", "format": "yyyy/MM/dd",
            "script": "emit(doc['at'].value.toInstant().toEpochMilli())" } },
        "fields": ["sea*", "note", "day", { "field": "at", "format": "yyyy" }],
        "docvalue_fields": [{ "field": "pace", "format": "0.00" }],
        "script_fields": { "twice": { "script": "doc['pace'].value * 2" } },
        "_source": false,
    });
    let result = trips.search("trips", body).await.unwrap();
    let hit = serde_json::to_value(&result.hits[0].fields).unwrap();
    assert_eq!(hit["season"], json!(["any", "spring"]));
    assert_eq!(hit["note"], json!([3, 7]));
    assert_eq!(hit["day"], json!(["2024/03/01"]));
    assert_eq!(hit["at"], json!(["2024"]));
    assert_eq!(hit["twice"], json!([10.0]));
    assert_eq!(hit["pace"], json!(["5.00"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_fields_are_highlighted() {
    let trips = trips().await;
    let queries = [
        json!({ "term": { "season": "spring" } }),
        json!({ "terms": { "season": ["spring", "winter"] } }),
        json!({ "wildcard": { "season": "*ring" } }),
        json!({ "fuzzy": { "season": "sprint" } }),
        json!({ "range": { "season": { "gt": "b" } } }),
        json!({ "query_string": { "query": "season:spr*" } }),
    ];
    for query in queries {
        let only = json!({ "bool": { "filter": [query, { "ids": { "values": ["a"] } }] } });
        let body = json!({ "query": only, "highlight": { "fields": { "sea*": {}, "text": {} } } });
        let found = trips.search("trips", body).await.unwrap();
        let marked = json!({ "season": ["<em>spring</em>"] });
        assert_eq!(found.hits[0].highlight, Some(marked), "{query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_fields_are_aggregated() {
    let trips = trips().await;
    let aggregated = async |query: Value, aggs: Value| {
        let body = json!({ "size": 0, "query": query, "aggs": aggs });
        trips.search("trips", body).await.unwrap().aggregations.unwrap()
    };
    let all = json!({ "match_all": {} });
    let aggs = json!({
        "seasons": { "terms": { "field": "season" }, "aggs": { "fast": { "max": { "field": "pace" } } } },
        "words": { "value_count": { "field": "season" } },
        "slow": { "missing": { "field": "pace" } },
        "notes": { "terms": { "field": "note", "missing": 0 } },
        "steps": { "histogram": { "field": "pace", "interval": 10 } },
    });
    // Twice, as what is known of whole splits may be kept.
    for _ in 0..2 {
        let found = aggregated(all.clone(), aggs.clone()).await;
        let seasons = json!([
            { "key": "any", "doc_count": 4, "fast": { "value": 20.0 } },
            { "key": "autumn", "doc_count": 2, "fast": { "value": 20.0 } },
            { "key": "spring", "doc_count": 2, "fast": { "value": 5.0 } },
        ]);
        assert_eq!(found["seasons"]["buckets"], seasons);
        assert_eq!(found["words"], json!({ "value": 8 }));
        assert_eq!(found["slow"], json!({ "doc_count": 1 }));
        let notes = json!([
            { "key": 0, "doc_count": 2 }, { "key": 3, "doc_count": 1 }, { "key": 5, "doc_count": 1 },
            { "key": 7, "doc_count": 1 },
        ]);
        assert_eq!(found["notes"]["buckets"], notes);
        let steps = json!([
            { "key": 0.0, "doc_count": 1 }, { "key": 10.0, "doc_count": 1 }, { "key": 20.0, "doc_count": 1 },
        ]);
        assert_eq!(found["steps"]["buckets"], steps);
    }
    let aggs = json!({
        "pace": { "avg": { "field": "pace" } },
        "all": { "global": {}, "aggs": { "pace": { "sum": { "field": "pace" } } } },
        "more": { "significant_terms": { "field": "season", "min_doc_count": 1 } },
    });
    let found = aggregated(json!({ "match": { "text": "coast" } }), aggs).await;
    assert_eq!(found["pace"], json!({ "value": 5.0 }));
    assert_eq!(found["all"]["pace"], json!({ "value": 37.5 }));
    assert_eq!(found["more"]["buckets"][0]["key"], "spring");
    assert_eq!(found["more"]["buckets"][0]["bg_count"], 2);
}

/// What has been counted for whole splits is kept, but not for a request that
/// understands a field in another way.
#[tokio::test(flavor = "multi_thread")]
async fn requests_do_not_get_each_others_counts() {
    let trips = trips().await;
    let far = [
        json!({ "range": { "km": { "gte": 20 } } }),
        json!({ "query_string": { "query": "km:>=20" } }),
        json!({ "script": { "script": "doc['km'].size() > 0 && doc['km'].value >= 20" } }),
    ];
    for query in far {
        let body = json!({ "size": 0, "aggs": { "far": { "filter": query } } });
        for (km, count) in [("", 2), ("emit(1)", 0), ("emit(100)", 4), ("", 2), ("emit(1)", 0)] {
            let mut body = body.clone();
            if !km.is_empty() {
                body["runtime_mappings"] = json!({ "km": { "type": "long", "script": km } });
            }
            let found = trips.search("trips", body).await.unwrap().aggregations.unwrap();
            assert_eq!(found["far"]["doc_count"], count, "{query} with [{km}]");
        }
    }
}

/// A script may well fail for documents that nobody asks about.
#[tokio::test(flavor = "multi_thread")]
async fn aggregations_fail_with_the_values_they_need() {
    let trips = trips().await;
    let runtime = json!({ "km_only": { "type": "long", "script": "emit(doc['km'].value)" } });
    let most = json!({ "most": { "max": { "field": "km_only" } } });
    let with = |aggs: Value| json!({ "size": 0, "runtime_mappings": runtime, "aggs": aggs });
    let why = failure(&trips, with(most.clone())).await;
    assert!(why.starts_with("A document doesn't have a value for a field!"), "{why}");
    let known = json!({ "known": { "filter": { "exists": { "field": "km" } }, "aggs": most } });
    let found = trips.search("trips", with(known)).await.unwrap().aggregations.unwrap();
    assert_eq!(found["known"], json!({ "doc_count": 3, "most": { "value": 40.0 } }));
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_replace_fields_of_the_mapping() {
    let trips = trips().await;
    let runtime =
        json!({ "to": { "type": "keyword", "script": "emit(doc['km'].size() == 0 ? 'none' : 'some')" } });
    let body =
        json!({ "runtime_mappings": runtime, "query": { "term": { "to": "none" } }, "fields": ["to"] });
    let result = trips.search("trips", body).await.unwrap();
    assert_eq!(ids(&result), ["d"]);
    assert_eq!(serde_json::to_value(&result.hits[0].fields).unwrap(), json!({ "to": ["none"] }));
    // Without a trace in the next request.
    assert_eq!(found(&trips, json!({ "term": { "to": "Lund" } })).await.concat(), "ad");
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_fields_fail_the_search_unless_told_otherwise() {
    let trips = trips().await;
    let with = |script: &str, more: Value| {
        let mut field = json!({ "type": "long", "script": script });
        field.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "runtime_mappings": { "odd": field }, "query": { "exists": { "field": "odd" } } })
    };
    let script = "emit(1); if (doc['km'].size() == 0) throw new Exception('how far?')";
    assert_eq!(failure(&trips, with(script, json!({}))).await, "how far?");
    let kept = trips.search("trips", with(script, json!({ "on_script_error": "continue" }))).await.unwrap();
    assert_eq!(kept.total, 4);
    let many = with("for (int i = 0; i < 101; i++) emit(i)", json!({}));
    assert_eq!(
        failure(&trips, many).await,
        "Runtime field [odd] is emitting [101] values while the maximum number of values allowed is [100]"
    );
    assert_eq!(failure(&trips, with("emit(nothing)", json!({}))).await, "cannot resolve symbol [nothing]");
    let circle = json!({
        "runtime_mappings": {
            "one": { "type": "long", "script": "emit(doc['two'].value)" },
            "two": { "type": "long", "script": "emit(doc['one'].value)" },
        },
        "sort": "one",
    });
    assert_eq!(
        failure(&trips, circle).await,
        "Cyclic dependency detected while resolving runtime fields: one -> two -> one"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_fields_come_to_an_end() {
    let trips = trips().await;
    let runtime = json!({ "odd": { "type": "long", "script": "int i = 0; while (true) { i++ }" } });
    let started = Instant::now();
    // Where loops may only go on for so long, and where the time is up.
    for part in [json!({ "sort": "odd" }), json!({ "fields": ["odd"] })] {
        let mut body = part;
        body["runtime_mappings"] = runtime.clone();
        assert_eq!(
            failure(&trips, body).await,
            "The maximum number of statements that can be executed in a loop has been reached."
        );
    }
    let query = json!({ "term": { "odd": 1 } });
    let body = json!({ "runtime_mappings": runtime, "query": query, "timeout": "20ms" });
    assert!(trips.search("trips", body).await.unwrap().timed_out);
    assert!(started.elapsed() < Duration::from_secs(20), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn runtime_fields_hide_vectors_and_features() {
    let cluster = TestCluster::new();
    let mapping = json!({ "properties": {
        "v": { "type": "dense_vector", "dims": 2, "similarity": "l2_norm" },
        "r": { "type": "rank_feature" },
        "s": { "type": "sparse_vector" },
        "n": { "type": "long" },
    } });
    let config = json!({ "name": "trips", "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let doc = |n: u32| json!({ "_id": n.to_string(), "v": [n, 1], "r": n + 1, "s": { "a": n + 1 }, "n": n });
    cluster.ingest_docs("trips", &[doc(0), doc(1), doc(2)]).await.unwrap();
    for name in ["v", "r", "s"] {
        let hiding = json!({ name: { "type": "long", "script": "emit(doc['n'].value * 10)" } });
        let search = async |mut body: Value| {
            body["runtime_mappings"] = hiding.clone();
            cluster.search("trips", body).await
        };
        let body = json!({
            "query": { "range": { name: { "gte": 10 } } },
            "sort": [{ name: "desc" }],
            "fields": [name],
            "docvalue_fields": [name],
            "_source": { "exclude_vectors": false },
            "aggs": { "most": { "max": { "field": name } } },
        });
        let result = search(body).await.unwrap();
        assert_eq!(ids(&result), ["2", "1"], "{name}");
        for (hit, value) in result.hits.iter().zip([20, 10]) {
            assert_eq!((&hit.sort[..], &hit.fields[name]), (&[json!(value)][..], &json!([value])), "{name}");
        }
        // What documents were given is not touched.
        let source: Value = serde_json::from_str(result.hits[0].source.as_ref().unwrap().get()).unwrap();
        assert_eq!((&source["v"], &source["s"]), (&json!([2.0, 1.0]), &json!({ "a": 3.0 })), "{name}");
        assert_eq!(result.aggregations.unwrap()["most"], json!({ "value": 20.0 }), "{name}");
        let script = format!("doc['{name}'].value > 10");
        for (query, count) in [
            (json!({ "term": { name: 20 } }), 1),
            (json!({ "exists": { "field": name } }), 3),
            (json!({ "script": { "script": script } }), 1),
        ] {
            let result = search(json!({ "query": query })).await.unwrap_or_else(|e| panic!("{query}: {e}"));
            assert_eq!(result.hits.len(), count, "{query}");
        }
    }
    let queries = [
        ("v", json!({ "knn": { "field": "v", "query_vector": [0, 1], "k": 2, "num_candidates": 5 } })),
        ("r", json!({ "rank_feature": { "field": "r" } })),
        ("s", json!({ "sparse_vector": { "field": "s", "query_vector": { "a": 1 } } })),
    ];
    for (name, query) in queries {
        assert!(cluster.search("trips", json!({ "query": query })).await.is_ok(), "{query}");
        let hiding = json!({ name: { "type": "long", "script": "emit(1)" } });
        let body = json!({ "query": query, "runtime_mappings": hiding });
        assert!(cluster.search("trips", body).await.is_err(), "{query}");
    }
}

#[tokio::test]
async fn documents_may_ask_for_matches_with_runtime_fields() {
    let cluster = TestCluster::new();
    let needs =
        "if (doc['bad'].size() > 0) throw new IllegalArgumentException('bad'); emit(doc['n'].value + 1)";
    let mapping = json!({
        "runtime": {
            "needs": { "type": "long", "script": needs },
            "word": { "type": "keyword", "script": "emit(doc['n'].value > 0 ? 'many' : 'one')" },
        },
        "properties": {
            "k": { "type": "keyword" },
            "n": { "type": "long" },
            "bad": { "type": "long" },
        }
    });
    let config = json!({ "name": "trips", "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let docs = [
        json!({ "_id": "1", "k": ["a", "b"], "n": 0 }),
        json!({ "_id": "2", "k": ["a", "b"], "n": 1 }),
        json!({ "_id": "3", "k": ["a"], "n": 1 }),
        json!({ "_id": "4", "k": ["a", "b", "c"], "n": 2 }),
        json!({ "_id": "5", "k": ["a"], "n": 0, "bad": 1 }),
    ];
    cluster.ingest_docs("trips", &docs).await.unwrap();
    let set = |name: &str, terms: Value, field: &str| json!({ "terms_set": { name: { "terms": terms, "minimum_should_match_field": field } } });
    let by_needs = set("k", json!(["a", "b", "c", "d"]), "needs");
    // The script never sees what another clause excludes.
    let but_bad = |query: &Value| json!({ "must": query, "must_not": { "exists": { "field": "bad" } } });
    let source = "if (doc['bad'].size() > 0) throw new IllegalArgumentException('bad'); doc['n'].value > 0";
    let script = json!({ "script": { "script": source } });
    let own = json!({ "exists": { "field": "needs" } });
    for (query, wanted) in
        [(&by_needs, vec!["1", "2", "4"]), (&script, vec!["2", "3", "4"]), (&own, vec!["1", "2", "3", "4"])]
    {
        assert_eq!(found(&cluster, json!({ "bool": but_bad(query) })).await, wanted, "{query}");
        let optional = json!({ "bool": { "should": query, "must_not": { "exists": { "field": "bad" } } } });
        assert_eq!(found(&cluster, optional).await, wanted, "{query}");
        let within = json!({ "bool": { "filter": { "bool": but_bad(query) } } });
        assert_eq!(found(&cluster, within).await, wanted, "{query}");
        let demoted = json!({ "bool": { "must": query, "filter": { "match_all": {} }, "must_not": { "term": { "bad": 1 } } } });
        assert_eq!(found(&cluster, demoted).await, wanted, "{query}");
    }
    assert!(failure(&cluster, json!({ "query": by_needs })).await.contains("bad"));
    // The rule shows what was asked, and what is excluded is not marked.
    let query = json!({ "bool": {
        "must": [{ "term": { "k": "b" } }, script],
        "must_not": [{ "term": { "k": "c" } }, { "exists": { "field": "bad" } }],
    } });
    let highlight = json!({ "fields": { "k": {} } });
    let marked = cluster.search("trips", json!({ "query": query, "highlight": highlight })).await.unwrap();
    assert_eq!(ids(&marked), ["2"]);
    assert_eq!(marked.hits[0].highlight, Some(json!({ "k": ["<em>b</em>"] })));
    let Validation::By(told) = cluster.search.validate("trips", Some(&query)).await.unwrap() else {
        panic!()
    };
    let told = told[0].outcome.as_ref().unwrap();
    assert!(told.contains(" -k:c -"), "{told}");
    let gone = DocInput { id: Some("5".into()), action: Action::Delete, ..DocInput::default() };
    cluster.ingest.write("trips", vec![gone]).await.unwrap();
    assert_eq!(found(&cluster, by_needs).await, ["1", "2", "4"]);
    let filtered = json!({ "bool": {
        "filter": [set("k", json!(["a", "b"]), "needs"), { "term": { "n": 1 } }]
    } });
    assert_eq!(found(&cluster, filtered).await, ["2"]);
    assert_eq!(found(&cluster, set("word", json!(["many", "one"]), "n")).await, ["1", "2", "3"]);
}

/// Three towns, one with a second harbour, and one that lies nowhere.
async fn harbours() -> TestCluster {
    let cluster = TestCluster::new();
    let mapping = json!({
        "runtime": {
            "at": { "type": "geo_point", "script": "for (i in doc['i']) emit(doc['lat'].value + i, 10.0 * i)" },
            "given": { "type": "geo_point" },
        },
        "properties": { "i": { "type": "long" }, "lat": { "type": "double" }, "given": { "enabled": false } }
    });
    let config = json!({ "name": "harbours", "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let docs = [
        json!({ "_id": "a", "i": 1, "lat": 50, "given": "50.5,3" }),
        json!({ "_id": "b", "i": [2, 1], "lat": 60, "given": [{ "lat": 1, "lon": 2 }, [3, 4]] }),
        json!({ "_id": "c", "i": 3, "lat": 40 }),
        json!({ "_id": "d", "lat": 0, "given": "nowhere" }),
    ];
    for docs in docs.chunks(2) {
        cluster.ingest_docs("harbours", docs).await.unwrap();
    }
    cluster
}

#[tokio::test(flavor = "multi_thread")]
async fn points_are_made_and_found() {
    let harbours = harbours().await;
    let corners = |top: f64, left: f64, bottom: f64, right: f64| json!({ "top_left": { "lat": top, "lon": left }, "bottom_right": { "lat": bottom, "lon": right } });
    for (query, expected) in [
        (json!({ "geo_distance": { "distance": "10km", "at": "51,10" } }), "a"),
        (json!({ "geo_distance": { "distance": "1200km", "at": [10, 51] } }), "ab"),
        (json!({ "geo_bounding_box": { "at": corners(62.5, 15.0, 42.0, 31.0) } }), "bc"),
        (json!({ "geo_bounding_box": { "at": corners(90.0, 29.0, -90.0, 11.0) } }), "abc"),
        (json!({ "geo_distance": { "distance": "1km", "given": { "lat": 4, "lon": 3 } } }), "b"),
        (json!({ "exists": { "field": "at" } }), "abc"),
        (json!({ "exists": { "field": "given" } }), "ab"),
        (json!({ "script": { "script": "doc['at'].size() == 2 && doc['at'].lat < 61.5" } }), "b"),
        (json!({ "terms": { "at": [] } }), ""),
    ] {
        let mut ids = harbours.search_ids("harbours", json!({ "query": query })).await;
        ids.sort();
        assert_eq!(ids.concat(), expected, "{query}");
    }
    for (query, why) in [
        (json!({ "term": { "at": "51,10" } }), "Geometry fields do not support exact searching"),
        (json!({ "match": { "at": "51,10" } }), "Geometry fields do not support exact searching"),
        (
            json!({ "range": { "at": { "gt": 1 } } }),
            "Runtime field [at] of type [geo_point] does not support",
        ),
    ] {
        let error = failure_in("harbours", &harbours, json!({ "query": query })).await;
        assert!(error.contains(why), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn points_that_are_made_sort_score_and_show() {
    let harbours = harbours().await;
    let near = |mode: &str| json!([{ "_geo_distance": { "at": "57,10", "unit": "km", "mode": mode } }]);
    for (mode, nearest, order) in [("min", 445.0, "bacd"), ("max", 667.0, "abcd")] {
        let found = harbours.search("harbours", json!({ "sort": near(mode) })).await.unwrap();
        assert_eq!(ids(&found).concat(), order, "{mode}");
        assert_eq!(found.hits[0].sort[0].as_f64().unwrap().round(), nearest);
    }
    let error = failure_in("harbours", &harbours, json!({ "sort": ["at"] })).await;
    assert!(error.contains("can't sort on geo_point field"), "{error}");

    let decay = json!({ "gauss": { "at": { "origin": "51,10", "scale": "500km" } } });
    let body = json!({ "query": { "function_score": { "query": { "exists": { "field": "at" } }, "functions": [decay] } } });
    let found = harbours.search("harbours", body).await.unwrap();
    assert_eq!((ids(&found).concat().as_str(), found.hits[0].score), ("abc", Some(1.0)));

    // As the script says it, while columns have rounded points in order.
    let body = json!({
        "query": { "ids": { "values": ["b"] } },
        "fields": ["at", { "field": "given", "format": "wkt" }],
        "docvalue_fields": ["at"],
    });
    let hit = &harbours.search("harbours", body.clone()).await.unwrap().hits[0];
    let point = |lon: f64, lat: f64| json!({ "type": "Point", "coordinates": [lon, lat] });
    assert_eq!(hit.fields["given"], json!(["POINT (2.0 1.0)", "POINT (3.0 4.0)"]));
    let shown = hit.fields["at"].as_array().unwrap();
    assert!(shown.contains(&point(20.0, 62.0)), "{shown:?}");

    let aggs =
        json!({ "with": { "value_count": { "field": "at" } }, "without": { "missing": { "field": "at" } } });
    let found = harbours.search("harbours", json!({ "size": 0, "aggs": aggs })).await.unwrap();
    assert_eq!(found.aggregations, Some(json!({ "with": { "value": 4 }, "without": { "doc_count": 1 } })));
}

/// A script can say where no point can be. That it is there, and what it said,
/// can still be told.
#[tokio::test(flavor = "multi_thread")]
async fn points_have_to_be_on_the_earth() {
    let harbours = harbours().await;
    let runtime = json!({ "off": { "type": "geo_point", "script": "emit(91.0, 0.0)" } });
    let with = |mut body: Value| {
        body["runtime_mappings"] = runtime.clone();
        body
    };
    let body = with(json!({ "query": { "exists": { "field": "off" } }, "fields": ["off"] }));
    let found = harbours.search("harbours", body).await.unwrap();
    assert_eq!(found.total, 4);
    let shown = json!([{ "type": "Point", "coordinates": [0.0, 91.0] }]);
    assert_eq!(found.hits[0].fields["off"], shown);
    let near = json!({ "geo_distance": { "distance": "1km", "off": "0,0" } });
    let error = failure_in("harbours", &harbours, with(json!({ "query": near }))).await;
    assert!(error.contains("invalid latitude 91.0; must be between -90.0 and 90.0"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn values_are_written_the_way_java_writes_them() {
    let cluster = TestCluster::new();
    let mapping = json!({ "dynamic": "false", "runtime": {
        "word": { "type": "keyword" },
        "of": { "type": "composite", "script": "emit('a', params._source.word)",
                "fields": { "a": { "type": "keyword" } } },
        "whole": { "type": "long", "script": "emit(9007199254740993L)" },
        "zero": { "type": "double", "script": "emit(params._source.word == 100 ? 0.0 : -0.0)" },
    }, "properties": {} });
    let config = json!({ "name": "numbers", "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let big = "123456789012345678901234567890";
    let raw = format!(r#"{{ "x": [{{}}], "word": [{big}, 1e7, 0.0001, 12345678.90, 7, -0, true, "1e7"] }}"#);
    let doc = DocInput { id: Some("a".into()), raw, ..DocInput::default() };
    cluster.ingest.write("numbers", vec![doc]).await.unwrap();
    cluster.ingest_docs("numbers", &[json!({ "_id": "b", "word": 100 })]).await.unwrap();

    let body = json!({ "fields": ["word"], "query": { "ids": { "values": ["a"] } } });
    let found = cluster.search("numbers", body).await.unwrap();
    let words = json!(["0", "1.0E-4", "1.0E7", "1.23456789E7", big, "1e7", "7", "true"]);
    assert_eq!(found.hits[0].fields["word"], words);
    for (query, expected) in [
        (json!({ "term": { "word": big } }), "a"),
        (json!({ "term": { "word": 1e7 } }), "a"),
        (json!({ "range": { "word": { "gte": 1.0e-4, "lte": 0.0001 } } }), "a"),
        (json!({ "term": { "of.a": 100 } }), "b"),
        // Zero has a sign only among several.
        (json!({ "term": { "zero": 0 } }), "ab"),
        (json!({ "term": { "zero": -0.0 } }), "ab"),
        (json!({ "terms": { "zero": [0] } }), "b"),
        (json!({ "terms": { "zero": [0.0, -0.0] } }), "ab"),
    ] {
        let mut ids = cluster.search_ids("numbers", json!({ "query": query })).await;
        ids.sort();
        assert_eq!(ids.concat(), expected, "{query}");
    }
    let body = json!({ "docvalue_fields": [{ "field": "whole", "format": "#,##0.0" }] });
    let found = cluster.search("numbers", body).await.unwrap();
    assert_eq!(found.hits[0].fields["whole"], json!(["9,007,199,254,740,993.0"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_field_may_have_any_number_of_flags() {
    let cluster = trips().await;
    let flags = |count: u32| {
        let script = format!("for (int i = 0; i < {count}; i++) emit(i % 2 == 0)");
        json!({ "size": 1, "fields": ["flag"], "query": { "term": { "flag": true } },
                "runtime_mappings": { "flag": { "type": "boolean", "script": script } } })
    };
    let found = cluster.search("trips", flags(101)).await.unwrap();
    let shown = found.hits[0].fields["flag"].as_array().unwrap();
    assert_eq!((shown.len(), &shown[49], &shown[50]), (101, &json!(false), &json!(true)));
    let why = failure(&cluster, flags(100_000_000)).await;
    assert!(why.contains("more memory than one run may"), "{why}");
}
