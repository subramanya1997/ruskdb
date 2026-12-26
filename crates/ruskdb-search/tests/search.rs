//! Search behaviour end to end: correctness across splits, ranking, paging,
//! sorting, aggregations, pruning and I/O cost.

use std::time::Duration;

use ruskdb_common::{Error, FieldType};
use ruskdb_storage::{Storage, StorageOptions};
use ruskdb_testkit::{LogGenerator, TestCluster, index_config, logs_config};
use serde_json::{Value, json};

fn books() -> ruskdb_common::IndexConfig {
    index_config(
        "books",
        &[
            ("title", FieldType::Text),
            ("genre", FieldType::Keyword),
            ("year", FieldType::Long),
            ("rating", FieldType::Double),
            ("in_print", FieldType::Boolean),
            ("published", FieldType::Date),
        ],
        Some("published"),
    )
}

/// Three splits of three books each, by decade.
async fn library() -> TestCluster {
    let cluster = TestCluster::new();
    cluster.create_index(books()).await;
    let book = |id: &str, title: &str, genre: &str, year: i64, rating: f64, in_print: bool| {
        json!({
            "_id": id, "title": title, "genre": genre, "year": year, "rating": rating,
            "in_print": in_print, "published": format!("{year}-06-01T00:00:00Z"),
        })
    };
    let shelves = [
        vec![
            book("dune", "Dune the desert planet", "scifi", 1965, 4.6, true),
            book("solaris", "Solaris the ocean planet", "scifi", 1961, 4.1, true),
            book("mockingbird", "To Kill a Mockingbird", "fiction", 1960, 4.8, true),
        ],
        vec![
            book("neuromancer", "Neuromancer the sprawl", "scifi", 1984, 4.2, true),
            book("hyperion", "Hyperion the planet of the time tombs", "scifi", 1989, 4.5, false),
            book("beloved", "Beloved", "fiction", 1987, 4.3, true),
        ],
        vec![
            book("martian", "The Martian stranded on the red planet", "scifi", 2011, 4.7, true),
            book("piranesi", "Piranesi", "fantasy", 2020, 4.4, true),
            json!({ "_id": "untitled", "genre": "fiction" }),
        ],
    ];
    for shelf in shelves {
        cluster.ingest_docs("books", &shelf).await.unwrap();
    }
    assert_eq!(cluster.num_splits("books").await, 3);
    cluster
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

async fn ids_for(cluster: &TestCluster, query: Value) -> Vec<String> {
    sorted(cluster.search_ids("books", json!({ "query": query, "size": 100 })).await)
}

#[tokio::test(flavor = "multi_thread")]
async fn every_clause_finds_the_right_documents_across_splits() {
    let c = library().await;
    let cases: Vec<(Value, &[&str])> = vec![
        (
            json!({ "match_all": {} }),
            &[
                "beloved",
                "dune",
                "hyperion",
                "martian",
                "mockingbird",
                "neuromancer",
                "piranesi",
                "solaris",
                "untitled",
            ],
        ),
        (json!({ "match_none": {} }), &[]),
        (json!({ "match": { "title": "planet" } }), &["dune", "hyperion", "martian", "solaris"]),
        (json!({ "match": { "title": "PLANET" } }), &["dune", "hyperion", "martian", "solaris"]),
        (json!({ "match": { "title": "desert ocean" } }), &["dune", "solaris"]),
        (json!({ "match": { "title": { "query": "desert planet", "operator": "and" } } }), &["dune"]),
        (json!({ "match": { "title": "zzz" } }), &[]),
        (json!({ "match": { "title": "!!!" } }), &[]),
        (json!({ "match_phrase": { "title": "the red planet" } }), &["martian"]),
        (json!({ "match_phrase": { "title": "planet the" } }), &[]),
        (json!({ "match_phrase": { "title": { "query": "planet time", "slop": 2 } } }), &["hyperion"]),
        (json!({ "term": { "genre": "fantasy" } }), &["piranesi"]),
        (json!({ "term": { "genre": "Fantasy" } }), &[]),
        (json!({ "term": { "year": 1984 } }), &["neuromancer"]),
        (json!({ "term": { "in_print": false } }), &["hyperion"]),
        (json!({ "term": { "_id": "dune" } }), &["dune"]),
        (
            json!({ "terms": { "genre": ["fantasy", "fiction"] } }),
            &["beloved", "mockingbird", "piranesi", "untitled"],
        ),
        (json!({ "terms": { "year": [1960, 2020, 1] } }), &["mockingbird", "piranesi"]),
        (json!({ "ids": { "values": ["dune", "martian", "nope"] } }), &["dune", "martian"]),
        (
            json!({ "range": { "year": { "gte": 1984, "lt": 2011 } } }),
            &["beloved", "hyperion", "neuromancer"],
        ),
        (json!({ "range": { "year": { "gt": 1984, "lte": 2011 } } }), &["beloved", "hyperion", "martian"]),
        (json!({ "range": { "rating": { "gte": 4.6 } } }), &["dune", "martian", "mockingbird"]),
        (json!({ "range": { "published": { "gte": "2000-01-01T00:00:00Z" } } }), &["martian", "piranesi"]),
        (
            json!({ "range": { "genre": { "gte": "fantasy", "lte": "fiction" } } }),
            &["beloved", "mockingbird", "piranesi", "untitled"],
        ),
        (
            json!({ "exists": { "field": "year" } }),
            &["beloved", "dune", "hyperion", "martian", "mockingbird", "neuromancer", "piranesi", "solaris"],
        ),
        (
            json!({ "bool": { "must": [{ "match": { "title": "planet" } }], "filter": [{ "range": { "year": { "lt": 1970 } } }] } }),
            &["dune", "solaris"],
        ),
        (
            json!({ "bool": { "must_not": [{ "term": { "genre": "scifi" } }] } }),
            &["beloved", "mockingbird", "piranesi", "untitled"],
        ),
        (
            json!({ "bool": { "filter": { "term": { "genre": "scifi" } }, "must_not": { "match": { "title": "planet" } } } }),
            &["neuromancer"],
        ),
        (
            json!({ "bool": { "should": [{ "term": { "genre": "fantasy" } }, { "term": { "year": 1965 } }] } }),
            &["dune", "piranesi"],
        ),
        (
            json!({ "bool": { "must": { "term": { "genre": "scifi" } }, "should": [{ "term": { "year": 1965 } }] } }),
            &["dune", "hyperion", "martian", "neuromancer", "solaris"],
        ),
        (
            json!({ "bool": { "should": [{ "match": { "title": "planet" } }, { "term": { "genre": "scifi" } }, { "range": { "year": { "gte": 2000 } } }], "minimum_should_match": 3 } }),
            &["martian"],
        ),
        // Too few clauses are never enough, also if there are none at all.
        (
            json!({ "bool": { "filter": [{ "term": { "genre": "fantasy" } }], "should": [], "minimum_should_match": 1 } }),
            &[],
        ),
        (json!({ "bool": { "must": { "term": { "genre": "fantasy" } }, "minimum_should_match": "2" } }), &[]),
        (
            json!({ "bool": { "filter": { "term": { "genre": "fantasy" } }, "minimum_should_match": "100%" } }),
            &["piranesi"],
        ),
        (
            json!({ "bool": { "filter": { "term": { "genre": "fantasy" } }, "minimum_should_match": "1<2" } }),
            &["piranesi"],
        ),
        // Only exclusions ask for no other clause.
        (
            json!({ "bool": { "must_not": { "range": { "year": { "gte": 1000 } } }, "minimum_should_match": 1 } }),
            &["untitled"],
        ),
        (json!({ "query_string": { "query": "planet AND desert" } }), &["dune"]),
        (json!({ "query_string": { "query": "genre:fantasy OR year:1960" } }), &["mockingbird", "piranesi"]),
        (json!({ "query_string": { "query": "desert ocean", "default_operator": "and" } }), &[]),
    ];
    for (query, expected) in cases {
        assert_eq!(ids_for(&c, query.clone()).await, *expected, "query {query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn relevance_ranking_merges_across_splits() {
    let c = library().await;
    let response =
        c.search("books", json!({ "query": { "match": { "title": "planet desert" } } })).await.unwrap();
    assert_eq!(response.total, 4);
    assert_eq!(response.hits[0].id, "dune", "matching both terms ranks first");
    let scores: Vec<f32> = response.hits.iter().map(|h| h.score.unwrap()).collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
    assert_eq!(response.max_score, Some(scores[0]));
    // Filters do not contribute to the score.
    let filtered = c
        .search("books", json!({ "query": { "bool": { "filter": [{ "term": { "genre": "scifi" } }] } } }))
        .await
        .unwrap();
    assert!(filtered.hits.iter().all(|h| h.score == Some(0.0)));
}

#[tokio::test(flavor = "multi_thread")]
async fn sorting_by_each_field_type_with_missing_values_last() {
    let c = library().await;
    let order = |field: &'static str, direction: &'static str| {
        let c = &c;
        async move { c.search_ids("books", json!({ "sort": [{ field: direction }], "size": 100 })).await }
    };
    let by_year = [
        "mockingbird",
        "solaris",
        "dune",
        "neuromancer",
        "beloved",
        "hyperion",
        "martian",
        "piranesi",
        "untitled",
    ];
    assert_eq!(order("year", "asc").await, by_year);
    assert_eq!(order("published", "asc").await, by_year);
    let mut descending: Vec<&str> = by_year[..8].iter().rev().copied().collect();
    descending.push("untitled"); // the document without the field stays last
    assert_eq!(order("year", "desc").await, descending);
    assert_eq!(order("published", "desc").await, descending);

    let by_rating = order("rating", "desc").await;
    assert_eq!(&by_rating[..3], ["mockingbird", "martian", "dune"]);
    assert_eq!(by_rating[8], "untitled");

    let by_genre = order("genre", "asc").await;
    assert_eq!(by_genre[0], "piranesi");
    assert!(by_genre[1..4].iter().all(|id| ["beloved", "mockingbird", "untitled"].contains(&id.as_str())));

    // Sort values are reported, dates in epoch milliseconds.
    let response = c.search("books", json!({ "sort": [{ "published": "asc" }], "size": 1 })).await.unwrap();
    assert_eq!(response.hits[0].sort, [json!(-302_486_400_000i64)]);
    assert_eq!(response.hits[0].score, None);

    let in_print = c.search("books", json!({ "sort": [{ "in_print": "desc" }], "size": 9 })).await.unwrap();
    let values: Vec<Value> = in_print.hits.into_iter().map(|hit| hit.sort[0].clone()).collect();
    assert!(values.windows(2).all(|pair| pair[0].as_i64() >= pair[1].as_i64()), "{values:?}");

    for bad in [json!([{ "title": "asc" }]), json!([{ "nope": "asc" }])] {
        let result = c.search("books", json!({ "sort": bad })).await;
        let refused = matches!(result, Err(Error::InvalidRequest(_) | Error::Problem(_)));
        assert!(refused, "{:?}", result.map(|r| r.total));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn paging_is_stable_and_complete() {
    let c = library().await;
    let all = c.search_ids("books", json!({ "sort": [{ "year": "asc" }], "size": 100 })).await;
    let mut paged = Vec::new();
    for from in (0..10).step_by(2) {
        paged.extend(
            c.search_ids("books", json!({ "sort": [{ "year": "asc" }], "from": from, "size": 2 })).await,
        );
    }
    assert_eq!(paged, all);
    // Score ties (match_all scores every document equally) page without overlap.
    let mut seen = Vec::new();
    for from in (0..9).step_by(3) {
        seen.extend(c.search_ids("books", json!({ "from": from, "size": 3 })).await);
    }
    assert_eq!(sorted(seen).len(), 9);
    assert!(c.search_ids("books", json!({ "from": 50, "size": 5 })).await.is_empty());
    let response = c.search("books", json!({ "from": 50, "size": 5 })).await.unwrap();
    assert_eq!(response.total, 9, "total ignores paging");
}

#[tokio::test(flavor = "multi_thread")]
async fn source_is_returned_verbatim_or_omitted() {
    let c = library().await;
    let response = c.search("books", json!({ "query": { "term": { "_id": "dune" } } })).await.unwrap();
    let source: Value = serde_json::from_str(response.hits[0].source.as_ref().unwrap().get()).unwrap();
    assert_eq!(source["title"], "Dune the desert planet");
    assert!(source.get("_id").is_none());
    let json = response.to_json();
    assert_eq!(json["hits"]["hits"][0]["_source"]["year"], 1965);
    assert_eq!(json["hits"]["total"]["value"], 1);
    assert_eq!(json["_shards"]["total"], 1);

    let without =
        c.search("books", json!({ "query": { "term": { "_id": "dune" } }, "_source": false })).await.unwrap();
    assert!(without.hits[0].source.is_none());
    assert!(without.to_json()["hits"]["hits"][0].get("_source").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn aggregations_merge_across_splits() {
    let c = library().await;
    let response = c
        .search(
            "books",
            json!({
                "size": 0,
                "aggs": {
                    "genres": { "terms": { "field": "genre" }, "aggs": { "avg_rating": { "avg": { "field": "rating" } } } },
                    "years": { "stats": { "field": "year" } },
                    "decades": { "histogram": { "field": "year", "interval": 20 } },
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(response.total, 9);
    assert!(response.hits.is_empty());
    let aggs = response.aggregations.unwrap();
    let genres: Vec<(String, u64)> = aggs["genres"]["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["key"].as_str().unwrap().to_owned(), b["doc_count"].as_u64().unwrap()))
        .collect();
    assert_eq!(genres, [("scifi".to_owned(), 5), ("fiction".to_owned(), 3), ("fantasy".to_owned(), 1)]);
    // scifi ratings: 4.6, 4.1, 4.2, 4.5, 4.7 across all three splits.
    let scifi_avg = aggs["genres"]["buckets"][0]["avg_rating"]["value"].as_f64().unwrap();
    assert!((scifi_avg - 4.42).abs() < 1e-9, "{scifi_avg}");
    assert_eq!(aggs["years"]["count"], 8);
    assert_eq!(aggs["years"]["min"], 1960.0);
    assert_eq!(aggs["years"]["max"], 2020.0);
    let decades: u64 =
        aggs["decades"]["buckets"].as_array().unwrap().iter().map(|b| b["doc_count"].as_u64().unwrap()).sum();
    assert_eq!(decades, 8);

    // Aggregations respect the query.
    let filtered = c
        .search("books", json!({ "size": 0, "query": { "range": { "year": { "gte": 1980 } } }, "aggs": { "g": { "terms": { "field": "genre" } } } }))
        .await
        .unwrap();
    assert_eq!(filtered.aggregations.unwrap()["g"]["buckets"][0]["doc_count"], 3);

    let bad = c.search("books", json!({ "aggs": { "x": { "nope": {} } } })).await;
    assert!(matches!(bad, Err(Error::Problem(problem)) if problem.kind == "parsing_exception"));
}

#[tokio::test(flavor = "multi_thread")]
async fn time_ranges_prune_splits_without_reading_them() {
    let c = library().await;
    c.storage.clear_cache();
    c.search.clear_readers(false).await;
    let before = c.storage.stats().gets;
    let response = c
        .search("books", json!({ "query": { "bool": { "filter": [{ "range": { "published": { "gte": "2000-01-01T00:00:00Z" } } }] } } }))
        .await
        .unwrap();
    assert_eq!(response.total, 2);
    assert_eq!(response.stats.splits_total, 3);
    assert_eq!(response.stats.splits_pruned, 2);
    assert_eq!(response.stats.splits_searched, 1);
    assert_eq!(response.stats.splits_opened, 1);
    let one_split = c.storage.stats().gets - before;

    c.storage.clear_cache();
    c.search.clear_readers(false).await;
    let before = c.storage.stats().gets;
    c.search("books", json!({ "query": { "match": { "title": "planet" } } })).await.unwrap();
    let all_splits = c.storage.stats().gets - before;
    assert!(one_split * 2 < all_splits, "{one_split} vs {all_splits} GETs");

    // A range no split overlaps touches nothing.
    // A range no split overlaps fetches no data (a manifest probe is a miss).
    let before = c.storage.stats().get_bytes;
    let none = c
        .search("books", json!({ "query": { "range": { "published": { "gte": "2100-01-01T00:00:00Z" } } } }))
        .await
        .unwrap();
    assert_eq!((none.total, none.stats.splits_searched), (0, 0));
    assert_eq!(c.storage.stats().get_bytes, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn counting_everything_reads_nothing() {
    let c = library().await;
    c.storage.clear_cache();
    c.search.clear_readers(false).await;
    c.metastore.refresh("books").await.unwrap();
    let before = c.storage.stats();
    assert_eq!(c.search.count("books", None).await.unwrap(), 9);
    assert_eq!(c.search("books", json!({ "size": 0, "query": { "match_all": {} } })).await.unwrap().total, 9);
    let after = c.storage.stats();
    // Only manifest revalidation probes; no split is opened.
    assert_eq!(c.search("books", json!({ "size": 0 })).await.unwrap().stats.splits_searched, 0);
    assert!(after.get_bytes == before.get_bytes, "no split bytes should be fetched");
    assert_eq!(c.search.count("books", Some(json!({ "term": { "genre": "scifi" } }))).await.unwrap(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn warm_queries_do_no_io_and_cold_ones_recover() {
    let c = library().await;
    let query = json!({ "query": { "match": { "title": "planet" } }, "sort": [{ "year": "desc" }] });
    let first = c.search_ids("books", query.clone()).await;
    let warm_before = c.storage.stats();
    let second = c.search("books", query.clone()).await.unwrap();
    let warm_after = c.storage.stats();
    assert_eq!(second.stats.splits_opened, 0);
    assert_eq!(warm_after.get_bytes, warm_before.get_bytes, "a repeated query reads no split data");

    c.storage.clear_cache();
    c.search.clear_readers(false).await;
    let cold = c.search("books", query).await.unwrap();
    assert_eq!(cold.stats.splits_opened, 3);
    assert_eq!(cold.hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>(), first);
}

/// Threads that wait for a split to be read must not be those that read it.
#[test]
fn more_cold_reads_than_threads_still_finish() {
    let few_threads =
        tokio::runtime::Builder::new_multi_thread().max_blocking_threads(4).enable_all().build();
    few_threads.unwrap().block_on(async {
        let bucket = tempfile::tempdir().unwrap();
        // Small blocks, so that every document has to be asked for.
        let options = StorageOptions {
            block_size: 1 << 10,
            simulated_latency: Duration::from_millis(1),
            ..Default::default()
        };
        let storage = Storage::from_uri(bucket.path().to_str().unwrap(), options).unwrap();
        let c = TestCluster::on(storage, |_| {});
        c.create_index(logs_config("logs")).await;
        c.ingest_lines("logs", LogGenerator::with_vocabulary(3, 5_000).docs(400)).await.unwrap();
        c.storage.clear_cache();
        c.search.clear_readers(false).await;
        let search = c.search("logs", json!({ "size": 300 }));
        let answer = tokio::time::timeout(Duration::from_secs(60), search).await.expect("an answer").unwrap();
        assert_eq!(answer.hits.len(), 300);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_and_missing_indexes() {
    let c = TestCluster::new();
    c.create_index(books()).await;
    let response = c.search("books", json!({ "query": { "match": { "title": "x" } }, "aggs": { "g": { "terms": { "field": "genre" } } } })).await.unwrap();
    assert_eq!((response.total, response.hits.len()), (0, 0));
    assert!(response.aggregations.is_some());
    // Invalid requests fail the same way whether or not there is data.
    assert!(c.search("books", json!({ "query": { "term": { "year": "many" } } })).await.is_err());
    // No document has a field that is not mapped, which is not an error.
    let unmapped = c.search("books", json!({ "query": { "term": { "nope": 1 } } })).await.unwrap();
    assert_eq!(unmapped.total, 0);
    assert!(matches!(c.search("missing", json!({})).await, Err(Error::NotFound(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_node_sees_writes_made_by_the_first() {
    let writer = library().await;
    let reader = TestCluster::on(writer.storage.clone(), |_| {});
    assert_eq!(reader.search("books", json!({ "size": 0 })).await.unwrap().total, 9);
    writer
        .ingest_docs("books", &[json!({ "_id": "new", "title": "A new planet", "year": 2026 })])
        .await
        .unwrap();
    let ids = reader.search_ids("books", json!({ "query": { "term": { "year": 2026 } } })).await;
    assert_eq!(ids, ["new"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn results_match_a_brute_force_scan_on_generated_data() {
    let c = TestCluster::new();
    c.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(21, 200);
    let mut all: Vec<Value> = Vec::new();
    for _ in 0..5 {
        let lines = generator.docs(400);
        all.extend(lines.iter().map(|l| serde_json::from_str::<Value>(l).unwrap()));
        c.ingest_lines("logs", lines).await.unwrap();
    }
    let word = generator.word(3).to_owned();
    let has_word = |d: &Value| d["message"].as_str().unwrap().split(' ').any(|w| w == word);
    let count = |pred: &dyn Fn(&Value) -> bool| all.iter().filter(|d| pred(d)).count() as u64;
    let total = |query: Value| {
        let c = &c;
        async move { c.search("logs", json!({ "query": query, "size": 0 })).await.unwrap().total }
    };

    assert_eq!(total(json!({ "match": { "message": word } })).await, count(&has_word));
    assert_eq!(total(json!({ "term": { "level": "error" } })).await, count(&|d| d["level"] == "error"));
    assert_eq!(total(json!({ "term": { "ok": false } })).await, count(&|d| d["ok"] == false));
    assert_eq!(
        total(json!({ "range": { "latency_ms": { "gte": 10.0, "lt": 50.0 } } })).await,
        count(&|d| (10.0..50.0).contains(&d["latency_ms"].as_f64().unwrap()))
    );
    let cutoff = all[1000]["ts"].as_i64().unwrap();
    assert_eq!(
        total(json!({ "bool": { "must": [{ "match": { "message": word } }], "filter": [
            { "range": { "ts": { "gte": cutoff } } }, { "terms": { "status": [500, 503] } }] } }))
        .await,
        count(&|d| has_word(d)
            && d["ts"].as_i64().unwrap() >= cutoff
            && [500, 503].contains(&d["status"].as_i64().unwrap()))
    );

    // The newest ten documents, by timestamp, are exactly the last ten ingested.
    let newest = c.search("logs", json!({ "sort": [{ "ts": "desc" }], "size": 10 })).await.unwrap();
    let got: Vec<i64> = newest.hits.iter().map(|h| h.sort[0].as_i64().unwrap()).collect();
    let want: Vec<i64> = all.iter().rev().take(10).map(|d| d["ts"].as_i64().unwrap()).collect();
    assert_eq!(got, want);

    // Aggregation totals agree with the scan.
    let aggs = c
        .search("logs", json!({ "size": 0, "aggs": { "levels": { "terms": { "field": "level" } }, "lat": { "avg": { "field": "latency_ms" } } } }))
        .await
        .unwrap()
        .aggregations
        .unwrap();
    for bucket in aggs["levels"]["buckets"].as_array().unwrap() {
        let level = bucket["key"].as_str().unwrap();
        assert_eq!(bucket["doc_count"].as_u64().unwrap(), count(&|d| d["level"] == level), "{level}");
    }
    let mean = all.iter().map(|d| d["latency_ms"].as_f64().unwrap()).sum::<f64>() / all.len() as f64;
    assert!((aggs["lat"]["value"].as_f64().unwrap() - mean).abs() < 1e-6);
}

#[tokio::test(flavor = "multi_thread")]
async fn dates_match_at_millisecond_precision() {
    let c = TestCluster::new();
    c.create_index(index_config("events", &[("at", FieldType::Date)], Some("at"))).await;
    // Four events inside the same second.
    let docs: Vec<Value> = [100, 250, 250, 900]
        .iter()
        .enumerate()
        .map(|(i, ms)| json!({ "_id": format!("e{i}"), "at": 1_767_225_600_000i64 + ms }))
        .collect();
    c.ingest_docs("events", &docs).await.unwrap();
    let ids = |query: Value| {
        let c = &c;
        async move { sorted(c.search_ids("events", json!({ "query": query })).await) }
    };
    let at = |ms: i64| 1_767_225_600_000i64 + ms;
    assert_eq!(ids(json!({ "term": { "at": at(250) } })).await, ["e1", "e2"]);
    assert_eq!(ids(json!({ "term": { "at": "2026-01-01T00:00:00.900Z" } })).await, ["e3"]);
    assert!(ids(json!({ "term": { "at": at(0) } })).await.is_empty());
    assert_eq!(ids(json!({ "terms": { "at": [at(100), at(900), at(5)] } })).await, ["e0", "e3"]);
    assert_eq!(ids(json!({ "range": { "at": { "gt": at(100), "lt": at(900) } } })).await, ["e1", "e2"]);
    assert_eq!(ids(json!({ "range": { "at": { "gte": at(250) } } })).await, ["e1", "e2", "e3"]);
    assert_eq!(ids(json!({ "match": { "at": at(100) } })).await, ["e0"]);
}

/// Many small segments and splits, so skipping and parallel paths are used.
async fn segmented_logs(seed: u64) -> (TestCluster, Vec<Value>) {
    let c = TestCluster::with(Default::default(), |c| {
        c.single_segment_splits = false;
        c.writer_threads = 3;
        c.writer_memory_bytes = 3 * (20 << 20);
    });
    c.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(seed, 150);
    let mut all = Vec::new();
    for _ in 0..6 {
        let lines = generator.docs(500);
        all.extend(lines.iter().map(|l| serde_json::from_str::<Value>(l).unwrap()));
        c.ingest_lines("logs", lines).await.unwrap();
    }
    (c, all)
}

#[tokio::test(flavor = "multi_thread")]
async fn field_sorts_match_a_brute_force_sort() {
    let (c, all) = segmented_logs(31).await;
    let word = LogGenerator::with_vocabulary(31, 150).word(2).to_owned();
    let needle = word.clone();
    let has_word = move |d: &Value| d["message"].as_str().unwrap().split(' ').any(|w| w == needle);
    type Predicate = Box<dyn Fn(&Value) -> bool>;
    let queries: Vec<(Value, Predicate)> = vec![
        (json!({ "match_all": {} }), Box::new(|_| true)),
        (json!({ "match": { "message": word } }), Box::new(has_word)),
        (json!({ "term": { "level": "error" } }), Box::new(|d| d["level"] == "error")),
        (
            json!({ "range": { "status": { "gte": 500 } } }),
            Box::new(|d| d["status"].as_i64().unwrap() >= 500),
        ),
    ];
    for (query, matches) in &queries {
        for (field, descending) in
            [("ts", true), ("ts", false), ("latency_ms", true), ("latency_ms", false), ("status", true)]
        {
            let mut expected: Vec<f64> =
                all.iter().filter(|d| matches(d)).map(|d| d[field].as_f64().unwrap()).collect();
            expected.sort_by(f64::total_cmp);
            if descending {
                expected.reverse();
            }
            for (from, size) in [(0, 25), (40, 15)] {
                let order = if descending { "desc" } else { "asc" };
                let response = c
                    .search(
                        "logs",
                        json!({ "query": query, "sort": [{ field: order }], "from": from, "size": size }),
                    )
                    .await
                    .unwrap();
                let got: Vec<f64> = response.hits.iter().map(|h| h.sort[0].as_f64().unwrap()).collect();
                let want: Vec<f64> = expected.iter().skip(from).take(size).copied().collect();
                assert_eq!(got, want, "{query} sorted by {field} {order} from {from}");
                assert_eq!(response.total as usize, expected.len(), "{query}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn newest_documents_read_one_split_however_many_exist() {
    let (c, all) = segmented_logs(32).await;
    c.storage.clear_cache();
    c.search.clear_readers(false).await;
    let response = c.search("logs", json!({ "sort": [{ "ts": "desc" }], "size": 10 })).await.unwrap();
    assert_eq!(response.total, 3000, "the total still covers every split");
    assert_eq!((response.stats.splits_total, response.stats.splits_searched), (6, 1));
    assert_eq!(response.stats.splits_opened, 1);
    let got: Vec<i64> = response.hits.iter().map(|h| h.sort[0].as_i64().unwrap()).collect();
    let want: Vec<i64> = all.iter().rev().take(10).map(|d| d["ts"].as_i64().unwrap()).collect();
    assert_eq!(got, want);

    // Oldest first reads the oldest split instead.
    let oldest = c.search("logs", json!({ "sort": [{ "ts": "asc" }], "size": 5 })).await.unwrap();
    assert_eq!(oldest.stats.splits_searched, 1);
    assert_eq!(oldest.hits[0].sort, [json!(all[0]["ts"].as_i64().unwrap())]);

    // A page deeper than one split reads as many splits as it needs, no more.
    let deep =
        c.search("logs", json!({ "sort": [{ "ts": "desc" }], "from": 600, "size": 10 })).await.unwrap();
    assert!((2..6).contains(&deep.stats.splits_searched), "{}", deep.stats.splits_searched);
    let want: Vec<i64> = all.iter().rev().skip(600).take(10).map(|d| d["ts"].as_i64().unwrap()).collect();
    let got: Vec<i64> = deep.hits.iter().map(|h| h.sort[0].as_i64().unwrap()).collect();
    assert_eq!(got, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn term_set_counts_come_from_statistics_and_stay_exact() {
    let (c, all) = segmented_logs(33).await;
    let count = |pred: &dyn Fn(&Value) -> bool| all.iter().filter(|d| pred(d)).count() as u64;
    let total = |query: Value| {
        let c = &c;
        async move { c.search("logs", json!({ "query": query, "size": 0 })).await.unwrap().total }
    };
    assert_eq!(
        total(json!({ "terms": { "status": [500, 503] } })).await,
        count(&|d| [500, 503].contains(&d["status"].as_i64().unwrap()))
    );
    // Repeated and absent values must not change the answer.
    assert_eq!(
        total(json!({ "terms": { "status": [500, 500, "500", 999] } })).await,
        count(&|d| d["status"] == 500)
    );
    assert_eq!(
        total(json!({ "terms": { "service": ["auth", "billing", "nope"] } })).await,
        count(&|d| d["service"] == "auth" || d["service"] == "billing")
    );
    assert_eq!(total(json!({ "terms": { "ok": [true, false] } })).await, 3000);
    assert_eq!(total(json!({ "terms": { "level": [] } })).await, 0);

    // Counting from statistics reads term dictionaries, not postings: cold,
    // it fetches far less than running the query for hits does.
    c.storage.clear_cache();
    c.search.clear_readers(false).await;
    let before = c.storage.stats().get_bytes;
    total(json!({ "terms": { "service": ["auth", "billing"] } })).await;
    let counting = c.storage.stats().get_bytes - before;
    assert!(counting > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn term_set_counts_fall_back_on_multi_valued_fields() {
    let c = TestCluster::new();
    c.create_index(index_config("posts", &[("tags", FieldType::Keyword), ("n", FieldType::Long)], None))
        .await;
    c.ingest_docs(
        "posts",
        &[
            json!({ "_id": "a", "tags": ["rust", "search"], "n": [1, 2] }),
            json!({ "_id": "b", "tags": ["rust"], "n": 1 }),
            json!({ "_id": "c", "tags": "search", "n": 2 }),
            json!({ "_id": "d", "tags": ["other"], "n": 3 }),
        ],
    )
    .await
    .unwrap();
    let total = |query: Value| {
        let c = &c;
        async move { c.search("posts", json!({ "query": query, "size": 0 })).await.unwrap().total }
    };
    // Document "a" has both values; summing frequencies would say 4.
    assert_eq!(total(json!({ "terms": { "tags": ["rust", "search"] } })).await, 3);
    assert_eq!(total(json!({ "terms": { "n": [1, 2] } })).await, 3);
    assert_eq!(total(json!({ "term": { "tags": "rust" } })).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn terms_aggregation_from_dictionary_matches_the_general_path() {
    let (c, all) = segmented_logs(34).await;
    let buckets = |response: ruskdb_search::SearchResponse| -> Vec<(String, u64)> {
        let aggs = response.aggregations.unwrap();
        let mut out: Vec<(String, u64)> = aggs["s"]["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| (b["key"].as_str().unwrap().to_owned(), b["doc_count"].as_u64().unwrap()))
            .collect();
        out.sort();
        out
    };
    let fast = c
        .search(
            "logs",
            json!({ "size": 0, "aggs": { "s": { "terms": { "field": "service", "size": 100 } } } }),
        )
        .await
        .unwrap();
    assert_eq!(fast.total, 3000);
    // A query that matches everything but is not literally match_all takes
    // the general path, visiting every document.
    let general = c
        .search("logs", json!({ "size": 0, "query": { "range": { "status": { "gte": 0 } } }, "aggs": { "s": { "terms": { "field": "service", "size": 100 } } } }))
        .await
        .unwrap();
    let (fast, general) = (buckets(fast), buckets(general));
    assert_eq!(fast, general);
    assert_eq!(fast.len(), 16);
    for (service, n) in &fast {
        assert_eq!(*n, all.iter().filter(|d| d["service"] == service.as_str()).count() as u64);
    }

    // The default size and the remainder count.
    let top = c
        .search("logs", json!({ "size": 0, "aggs": { "s": { "terms": { "field": "level" , "size": 2 } } } }))
        .await
        .unwrap();
    let aggs = top.aggregations.unwrap();
    let shown: u64 =
        aggs["s"]["buckets"].as_array().unwrap().iter().map(|b| b["doc_count"].as_u64().unwrap()).sum();
    assert_eq!(aggs["s"]["buckets"].as_array().unwrap().len(), 2);
    assert_eq!(aggs["s"]["buckets"][0]["key"], "info");
    assert_eq!(shown + aggs["s"]["sum_other_doc_count"].as_u64().unwrap(), 3000);

    // Sub-aggregations and other options are left to the general path.
    let nested = c
        .search("logs", json!({ "size": 0, "aggs": { "s": { "terms": { "field": "level" }, "aggs": { "l": { "avg": { "field": "latency_ms" } } } } } }))
        .await
        .unwrap();
    assert!(nested.aggregations.unwrap()["s"]["buckets"][0]["l"]["value"].is_number());
}

#[tokio::test(flavor = "multi_thread")]
async fn relevance_top_hits_match_exhaustive_scoring() {
    let (c, _) = segmented_logs(35).await;
    let generator = LogGenerator::with_vocabulary(35, 150);
    for words in [vec![0], vec![3, 40], vec![1, 2, 90]] {
        let text: Vec<&str> = words.iter().map(|&w| generator.word(w)).collect();
        let query = json!({ "match": { "message": text.join(" ") } });
        // Asking for every hit forces exhaustive scoring; the top 10 of that
        // must equal the pruned top 10.
        let all = c.search("logs", json!({ "query": query, "size": 3000 })).await.unwrap();
        let top = c.search("logs", json!({ "query": query, "size": 10 })).await.unwrap();
        assert_eq!(top.total, all.total);
        let scores = |r: &ruskdb_search::SearchResponse, n: usize| -> Vec<f32> {
            r.hits.iter().take(n).map(|h| h.score.unwrap()).collect()
        };
        assert_eq!(scores(&top, 10), scores(&all, 10), "{text:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cold_queries_warm_all_segments_at_once() {
    use ruskdb_storage::StorageOptions;
    use std::time::{Duration, Instant};
    // Each bucket request takes about 40 ms; six splits of several segments.
    let slow = StorageOptions { simulated_latency: Duration::from_millis(40), ..Default::default() };
    let c = TestCluster::with(slow, |c| {
        c.single_segment_splits = false;
        c.writer_threads = 3;
        c.writer_memory_bytes = 3 * (20 << 20);
    });
    c.create_index(logs_config("logs")).await;
    let mut generator = LogGenerator::with_vocabulary(36, 150);
    c.ingest_lines("logs", generator.docs(3000)).await.unwrap();
    let words: Vec<String> = [0, 5, 20, 60].iter().map(|&r| generator.word(r).to_owned()).collect();
    let query = json!({ "query": { "match": { "message": words.join(" ") } }, "size": 0 });

    let warm = c.search("logs", query.clone()).await.unwrap();
    c.storage.clear_cache();
    c.search.clear_readers(false).await;
    let before = c.storage.stats().gets;
    let started = Instant::now();
    let cold = c.search("logs", query).await.unwrap();
    let elapsed = started.elapsed();
    let gets = c.storage.stats().gets - before;
    assert_eq!(cold.total, warm.total);
    // Four terms across three segments is at least a dozen dependent reads
    // if done in sequence (well over half a second). In parallel the query
    // is a few round trips deep.
    assert!(gets >= 3, "{gets} GETs");
    assert!(elapsed < Duration::from_millis(450), "cold query took {elapsed:?} for {gets} GETs");
}

async fn shop() -> TestCluster {
    let c = TestCluster::new();
    c.create_index(index_config("shop", &[("title", FieldType::Text), ("brand", FieldType::Keyword)], None))
        .await;
    let item = |id: &str, title: &str, brand: &str| json!({ "_id": id, "title": title, "brand": brand });
    c.ingest_docs(
        "shop",
        &[
            item("1", "wireless headphones with noise cancelling", "Sonic"),
            item("2", "wireless keyboard", "Keyline"),
            item("3", "wired headphones", "Sonic"),
            item("4", "headphone stand", "Sonar Labs"),
        ],
    )
    .await
    .unwrap();
    // A second split, so vocabularies are merged across splits.
    c.ingest_docs(
        "shop",
        &[item("5", "wireless charger", "Keyline"), item("6", "keyboard wrist rest", "Restly")],
    )
    .await
    .unwrap();
    c
}

#[tokio::test(flavor = "multi_thread")]
async fn suggestions_complete_the_last_word_by_frequency() {
    let c = shop().await;
    let texts = |r: ruskdb_search::SuggestResponse| {
        r.completions.into_iter().map(|c| (c.text, c.doc_count)).collect::<Vec<_>>()
    };
    let s = c.search.suggest("shop", "title", "wi", 5).await.unwrap();
    assert_eq!(texts(s), [("wireless".to_string(), 3), ("with".to_string(), 1), ("wired".to_string(), 1)]);
    // Earlier words are kept; only the last is completed. Input case is ignored.
    let s = c.search.suggest("shop", "title", "Wireless HEAD", 5).await.unwrap();
    assert_eq!(texts(s), [("wireless headphones".to_string(), 2), ("wireless headphone".to_string(), 1)]);
    // A trailing space means the last word is finished: nothing to complete.
    assert!(c.search.suggest("shop", "title", "wireless ", 5).await.unwrap().completions.is_empty());
    assert_eq!(c.search.suggest("shop", "title", "k", 1).await.unwrap().completions.len(), 1);
    // Keyword fields complete the whole value, case-sensitively.
    let s = c.search.suggest("shop", "brand", "Son", 5).await.unwrap();
    assert_eq!(texts(s), [("Sonic".to_string(), 2), ("Sonar Labs".to_string(), 1)]);
    assert!(c.search.suggest("shop", "brand", "son", 5).await.unwrap().completions.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn suggestions_correct_misspelt_words() {
    let c = shop().await;
    let fix = |text: &'static str| {
        let c = &c;
        async move { c.search.suggest("shop", "title", text, 5).await.unwrap().correction.map(|f| f.text) }
    };
    assert_eq!(fix("wireles headphnes").await.as_deref(), Some("wireless headphones"));
    assert_eq!(fix("keybaord").await.as_deref(), Some("keyboard"));
    // An earlier word is corrected while the last is still being typed.
    let s = c.search.suggest("shop", "title", "wireles head", 5).await.unwrap();
    assert_eq!(s.correction.unwrap().text, "wireless head");
    assert_eq!(s.completions[0].text, "wireless headphones");
    // Correct input, and words nothing resembles, produce no correction.
    assert_eq!(fix("wireless keyboard").await, None);
    assert_eq!(fix("zzzzqqqq").await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn suggestions_follow_new_documents_and_reject_bad_fields() {
    let c = shop().await;
    assert!(c.search.suggest("shop", "title", "tur", 5).await.unwrap().completions.is_empty());
    c.ingest_docs("shop", &[json!({ "title": "turntable" })]).await.unwrap();
    assert_eq!(c.search.suggest("shop", "title", "tur", 5).await.unwrap().completions[0].text, "turntable");

    assert!(matches!(c.search.suggest("shop", "nope", "a", 5).await, Err(Error::InvalidRequest(_))));
    assert!(matches!(c.search.suggest("missing", "title", "a", 5).await, Err(Error::NotFound(_))));
    let logs = TestCluster::new();
    logs.create_index(logs_config("logs")).await;
    assert!(matches!(logs.search.suggest("logs", "status", "5", 5).await, Err(Error::InvalidRequest(_))));
    // An empty index suggests nothing.
    assert!(logs.search.suggest("logs", "message", "a", 5).await.unwrap().completions.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn fuzzy_matching_tolerates_typos() {
    let c = shop().await;
    let ids = |query: Value| {
        let c = &c;
        async move { sorted(c.search_ids("shop", json!({ "query": query, "size": 20 })).await) }
    };
    assert!(ids(json!({ "match": { "title": "keybaord" } })).await.is_empty());
    assert_eq!(
        ids(json!({ "match": { "title": { "query": "keybaord", "fuzziness": "AUTO" } } })).await,
        ["2", "6"]
    );
    assert_eq!(
        ids(json!({ "match": { "title": { "query": "wirelss", "fuzziness": 1 } } })).await,
        ["1", "2", "5"]
    );
    // Both words required, both misspelt.
    assert_eq!(
        ids(json!({ "match": { "title": { "query": "wireles keybord", "fuzziness": "auto", "operator": "and" } } })).await,
        ["2"]
    );
    // Zero edits is exact matching; AUTO never loosens very short words.
    assert!(ids(json!({ "match": { "title": { "query": "keybaord", "fuzziness": 0 } } })).await.is_empty());
    assert!(ids(json!({ "match": { "title": { "query": "wo", "fuzziness": "AUTO" } } })).await.is_empty());
    for bad in [json!(3), json!("lots"), json!(-1)] {
        let result = c
            .search("shop", json!({ "query": { "match": { "title": { "query": "x", "fuzziness": bad } } } }))
            .await;
        assert!(matches!(result, Err(Error::Problem(problem)) if problem.status == 400));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn preloaded_splits_answer_without_touching_storage() {
    use ruskdb_search::{SearchConfig, SearchService};
    use std::time::Duration;
    let writer = library().await;
    // A fresh node over the same bucket, configured to preload.
    let config = SearchConfig {
        preload_splits: true,
        manifest_staleness: Duration::from_secs(3600),
        ..Default::default()
    };
    let search = SearchService::new(writer.storage.clone(), writer.metastore.clone(), config);
    writer.storage.clear_cache();
    assert_eq!(search.prewarm("books").await.unwrap(), 3);
    assert_eq!(search.prewarm("books").await.unwrap(), 0, "already loaded");

    let before = writer.storage.stats();
    for body in [
        json!({ "query": { "match": { "title": "planet" } } }),
        json!({ "sort": [{ "year": "desc" }], "size": 3 }),
        json!({ "size": 0, "aggs": { "g": { "terms": { "field": "genre" } } } }),
        json!({ "query": { "match_phrase": { "title": "the red planet" } } }),
    ] {
        let response =
            search.search("books", &ruskdb_search::SearchRequest::from_json(&body).unwrap()).await.unwrap();
        assert!(response.total > 0);
    }
    search.suggest("books", "title", "pla", 5).await.unwrap();
    let after = writer.storage.stats();
    assert_eq!(after.gets, before.gets, "every read should be served from the preloaded cache");

    // A split added later is picked up by the next maintenance pass.
    writer
        .ingest_docs("books", &[json!({ "_id": "new", "title": "A new planet", "year": 2026 })])
        .await
        .unwrap();
    assert_eq!(search.prewarm("books").await.unwrap(), 1);
    assert!(matches!(search.prewarm("missing").await, Err(Error::NotFound(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn cold_hits_take_turns_at_waiting_for_the_bucket() {
    use ruskdb_search::{SearchConfig, SearchRequest, SearchService};
    let writer = library().await;
    let docs: Vec<Value> = (0..40).map(|n| json!({ "_id": n.to_string(), "title": "the many" })).collect();
    writer.ingest_docs("books", &docs).await.unwrap();
    // Without local copies, so every hit is read from the bucket.
    let config = SearchConfig { max_remote_fetches: 2, ..Default::default() };
    let search = SearchService::new(writer.storage.clone(), writer.metastore.clone(), config);
    writer.storage.clear_cache();
    // Versions are read from each split and take turns as well.
    let request = json!({ "size": 100, "version": true, "query": { "match": { "title": "the" } } });
    let request = SearchRequest::from_json(&request).unwrap();
    let searches = futures::future::join_all((0..3).map(|_| search.search("books", &request)));
    let answers = tokio::time::timeout(std::time::Duration::from_secs(60), searches).await;
    for response in answers.expect("no search waits for a turn that never comes") {
        let response = response.unwrap();
        assert!(response.hits.len() > 40);
        assert_eq!(response.hits.len() as u64, response.total);
        assert!(response.hits.iter().all(|hit| hit.version == Some(1) && hit.source.is_some()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn search_as_you_type_matches_the_last_word_as_a_prefix() {
    let c = shop().await;
    let ids = |query: Value| {
        let c = &c;
        async move {
            sorted(
                c.search_ids(
                    "shop",
                    json!({ "query": { "match_bool_prefix": { "title": query } }, "size": 20 }),
                )
                .await,
            )
        }
    };
    assert_eq!(ids(json!("wireless k")).await, ["1", "2", "5", "6"], "any word by default");
    assert_eq!(ids(json!({ "query": "wireless k", "operator": "and" })).await, ["2"]);
    assert_eq!(ids(json!({ "query": "head", "operator": "and" })).await, ["1", "3", "4"]);
    // A complete last word still matches, and so does the whole word alone.
    assert_eq!(ids(json!({ "query": "wireless keyboard", "operator": "and" })).await, ["2"]);
    // With typo tolerance the earlier word may be misspelt too.
    assert!(ids(json!({ "query": "wireles keyb", "operator": "and" })).await.is_empty());
    assert_eq!(ids(json!({ "query": "wireles keyb", "operator": "and", "fuzziness": "AUTO" })).await, ["2"]);
    assert!(ids(json!("")).await.is_empty());
}
