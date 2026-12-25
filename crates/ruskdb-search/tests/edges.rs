//! What aggregations make of values at the edges: dates at both ends of time,
//! numbers that are infinite or none at all, zeros of both signs, very long
//! words, and values that no document of the query has.

use ruskdb_common::IndexConfig;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn create(cluster: &TestCluster, name: &str, fields: Value) {
    let config = json!({ "name": name, "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
}

fn all_fields() -> Value {
    json!({
        "tag": { "type": "keyword" },
        "count": { "type": "long" },
        "size": { "type": "double" },
        "day": { "type": "date" },
        "ip": { "type": "ip" },
        "flag": { "type": "boolean" },
    })
}

/// The answer to `agg`, or what is wrong with it.
async fn answer(cluster: &TestCluster, indexes: &str, body: Value, agg: Value) -> Result<Value, String> {
    let mut body = body;
    (body["size"], body["aggs"]) = (json!(0), json!({ "it": agg }));
    let answer = cluster.search(indexes, body).await.map_err(|error| format!("{error:?}"))?;
    Ok(answer.aggregations.unwrap()["it"].take())
}

/// The keys of buckets and how many documents these have.
fn counts(answer: &Value) -> Vec<(Value, u64)> {
    let buckets = answer["buckets"].as_array().unwrap();
    buckets.iter().map(|bucket| (bucket["key"].clone(), bucket["doc_count"].as_u64().unwrap())).collect()
}

const FIRST: i64 = i64::MIN + 1;

#[tokio::test(flavor = "multi_thread")]
async fn there_is_no_bucket_for_every_day_between_the_ends_of_time() {
    let cluster = TestCluster::new();
    for name in ["ends", "first", "last"] {
        create(&cluster, name, all_fields()).await;
    }
    let docs = [(FIRST, -1e300), (i64::MAX, 1e300)]
        .map(|(moment, size)| [json!({ "tag": "a", "day": moment, "count": moment, "size": size })]);
    for (index, docs) in [("ends", &docs[0]), ("ends", &docs[1]), ("first", &docs[0]), ("last", &docs[1])] {
        cluster.ingest_docs(index, docs).await.unwrap();
    }
    let mut far_too_many = Vec::new();
    for options in [
        json!({ "field": "day" }),
        json!({ "field": "day", "buckets": 1 }),
        json!({ "field": "day", "buckets": 2000, "minimum_interval": "year" }),
        json!({ "field": "day", "time_zone": "America/New_York" }),
    ] {
        far_too_many.push(json!({ "auto_date_histogram": options }));
    }
    for (kind, options) in [
        ("date_histogram", json!({ "field": "day", "calendar_interval": "1y" })),
        ("date_histogram", json!({ "field": "day", "fixed_interval": "1ms" })),
        ("date_histogram", json!({ "field": "day", "fixed_interval": "1d", "time_zone": "Asia/Tokyo" })),
        ("date_histogram", {
            json!({ "field": "nowhere", "calendar_interval": "day", "extended_bounds": { "min": FIRST, "max": i64::MAX } })
        }),
        ("histogram", json!({ "field": "count", "interval": 1 })),
        ("histogram", json!({ "field": "size", "interval": 0.5 })),
        ("histogram", {
            json!({ "field": "nowhere", "interval": 1, "extended_bounds": { "min": -1e300, "max": 1e300 } })
        }),
    ] {
        far_too_many.push(json!({ kind: options }));
    }
    let gaps = far_too_many[4].clone();
    let sum = json!({ "sum": { "field": "size" } });
    far_too_many.push(json!({ "terms": { "field": "tag" }, "aggs": { "days": gaps } }));
    far_too_many.push(
        json!({ "terms": { "field": "tag", "order": { "sum": "asc" } }, "aggs": { "sum": sum, "days": gaps } }),
    );
    let mut with_pipelines = gaps.clone();
    let pipelines = json!({
        "sum": sum,
        "total": { "cumulative_sum": { "buckets_path": "sum" } },
        "slope": { "derivative": { "buckets_path": "sum", "unit": "1s" } },
        "before": { "serial_diff": { "buckets_path": "sum", "lag": i32::MAX } },
        "most": { "moving_fn": { "buckets_path": "sum", "window": i32::MAX, "script": "MovingFunctions.max(values)" } },
    });
    with_pipelines["aggs"] = pipelines.clone();
    far_too_many.push(with_pipelines);

    for indexes in ["ends", "first,last"] {
        for agg in &far_too_many {
            let error = answer(&cluster, indexes, json!({}), agg.clone()).await.unwrap_err();
            assert!(error.contains("Trying to create too many buckets"), "{indexes} {agg}: {error}");
        }

        // Where gaps are left alone there are two.
        for how in [json!({ "calendar_interval": "1d" }), json!({ "fixed_interval": "1ms" })] {
            let mut options = json!({ "field": "day", "min_doc_count": 1 });
            options.as_object_mut().unwrap().extend(how.as_object().unwrap().clone());
            let agg = json!({ "date_histogram": options, "aggs": pipelines });
            let answer = answer(&cluster, indexes, json!({}), agg).await.unwrap();
            assert_eq!(counts(&answer).iter().map(|(_, count)| *count).collect::<Vec<_>>(), [1, 1], "{how}");
            assert_eq!(answer["buckets"][1]["total"]["value"], json!(0.0), "{how}");
        }

        // The values of all these fields together are more than there are
        // numbers for combinations.
        let sources = json!([
            { "day": { "date_histogram": { "field": "day", "calendar_interval": "1d", "order": "desc" } } },
            { "moment": { "date_histogram": { "field": "day", "fixed_interval": "1ms" } } },
            { "count": { "histogram": { "field": "count", "interval": 1 } } },
            { "size": { "histogram": { "field": "size", "interval": 1 } } },
            { "each": { "terms": { "field": "size" } } },
        ]);
        let (mut after, mut sizes) = (Value::Null, Vec::new());
        loop {
            let mut options = json!({ "size": 1, "sources": sources });
            if !after.is_null() {
                options["after"] = after;
            }
            let mut page =
                answer(&cluster, indexes, json!({}), json!({ "composite": options })).await.unwrap();
            sizes.extend(counts(&page).into_iter().map(|(key, count)| (key["each"].clone(), count)));
            after = page["after_key"].take();
            if after.is_null() {
                break;
            }
        }
        assert_eq!(sizes, [(json!(1e300), 1), (json!(-1e300), 1)], "{indexes}");
    }
}

/// The unit is that of all dates together, however few buckets they are in.
#[tokio::test(flavor = "multi_thread")]
async fn units_get_longer_when_dates_are_far_apart() {
    let cluster = TestCluster::new();
    for (name, days) in [("near", 7), ("far", 8)] {
        create(&cluster, name, all_fields()).await;
        // A document counts once for each bucket there was before.
        let docs = [json!({ "day": [0, 86_400_000 * days] }), json!({ "day": [0, 86_400_000 * days] })];
        cluster.ingest_docs(name, &docs).await.unwrap();
        let agg = json!({ "auto_date_histogram": { "field": "day", "buckets": 1 } });
        let answer = answer(&cluster, name, json!({}), agg).await.unwrap();
        assert_eq!(answer["interval"], "1M", "{name}");
        assert_eq!(counts(&answer), [(json!(0), if name == "near" { 4 } else { 3 })], "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn values_without_documents_are_those_of_the_index() {
    let cluster = TestCluster::new();
    create(&cluster, "all", all_fields()).await;
    let docs = [
        json!({ "tag": "a", "count": 1, "ip": "1.2.3.4" }),
        json!({ "tag": "b", "count": 2, "ip": ["::1", "10.0.0.200"] }),
        json!({ "tag": "c", "count": 3, "ip": "10.0.0.1" }),
        json!({ "tag": "d" }),
    ];
    cluster.ingest_docs("all", &docs).await.unwrap();
    let runtime = json!({
        "own_tag": { "type": "keyword", "script": "emit(doc['tag'].value)" },
        "own_count": { "type": "long", "script": "if (doc['count'].size() > 0) emit(doc['count'].value)" },
        "own_ip": { "type": "ip", "script": "for (def ip : doc['ip']) emit(ip)" },
    });
    let body = json!({ "query": { "term": { "tag": "b" } }, "runtime_mappings": runtime });
    let ips = json!([["::1", 1], ["1.2.3.4", 0], ["10.0.0.1", 0], ["10.0.0.200", 1]]);
    let tags = json!([["a", 0], ["b", 1], ["c", 0], ["d", 0]]);
    let numbers = json!([[1, 0], [2, 1], [3, 0]]);
    for (options, wanted) in [
        (json!({ "field": "ip" }), &ips),
        (json!({ "field": "own_ip" }), &ips),
        (json!({ "field": "own_tag" }), &tags),
        (json!({ "field": "own_count" }), &numbers),
        (json!({ "script": "doc['tag'].value" }), &tags),
        // Of documents that are not found there is no score.
        (json!({ "script": "'' + _score" }), &json!([["0.0", 0], ["1.0", 1]])),
        (json!({ "field": "own_tag", "include": "[bc]" }), &json!([["b", 1], ["c", 0]])),
    ] {
        let mut options = options;
        options["min_doc_count"] = json!(0);
        options["order"] = json!({ "_key": "asc" });
        let query = json!({ "constant_score": { "filter": body["query"] } });
        let body = json!({ "query": query, "runtime_mappings": runtime });
        let answer = answer(&cluster, "all", body, json!({ "terms": options })).await.unwrap();
        assert_eq!(json!(counts(&answer)), *wanted, "{options}");
    }

    // Each address is in one part, whatever numbers they have in the segment.
    let mut parts = Vec::new();
    for part in 0..3 {
        let include = json!({ "partition": part, "num_partitions": 3 });
        let agg = json!({ "terms": { "field": "ip", "include": include } });
        parts.extend(counts(&answer(&cluster, "all", json!({}), agg).await.unwrap()));
    }
    parts.sort_by_key(|(key, _)| key.to_string());
    let once = ["1.2.3.4", "10.0.0.1", "10.0.0.200", "::1"].map(|ip| (json!(ip), 1));
    assert_eq!(parts, once);
}

#[tokio::test(flavor = "multi_thread")]
async fn kinds_that_are_not_there_are_told_apart_from_unknown_ones() {
    let cluster = TestCluster::new();
    create(&cluster, "none", all_fields()).await;
    for (kind, reason) in [
        ("geohex_grid", "Aggregation type [geohex_grid] is not supported yet"),
        ("geo_line", "Aggregation type [geo_line] is not supported yet"),
        ("geo_circle", "Unknown aggregation type [geo_circle]"),
    ] {
        let error = answer(&cluster, "none", json!({}), json!({ kind: {} })).await.unwrap_err();
        assert!(error.contains(reason) && error.contains("status: 400"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_type_of_values_does_not_cut_them() {
    let cluster = TestCluster::new();
    create(&cluster, "typed", all_fields()).await;
    let docs: Vec<Value> = (0..4).map(|n| json!({ "count": n, "flag": n > 1, "tag": "a" })).collect();
    cluster.ingest_docs("typed", &docs).await.unwrap();
    let ask = async |kind: &str, options: Value| {
        answer(&cluster, "typed", json!({}), json!({ kind: options })).await
    };

    let script = "doc['count'].value % 2 == 0 ? 0.25 : 1.5";
    for (kind, text) in [
        ("long", json!(null)),
        ("double", json!(null)),
        ("date", json!("1970-01-01T00:00:00.003Z")),
        ("boolean", json!("true")),
    ] {
        let sum = ask("sum", json!({ "script": script, "value_type": kind })).await.unwrap();
        assert_eq!((&sum["value"], &sum["value_as_string"]), (&json!(3.5), &text), "{kind}");
        let ranges = json!({ "script": script, "value_type": kind, "ranges": [{ "from": 1.2 }] });
        assert_eq!(counts(&ask("range", ranges).await.unwrap())[0].1, 2, "{kind}");
    }
    // Buckets of whole numbers are for whole numbers.
    let terms = ask("terms", json!({ "script": script, "value_type": "long" })).await.unwrap();
    assert_eq!(counts(&terms), [(json!(0), 2), (json!(1), 2)]);
    let seven = json!({ "script": "7", "value_type": "boolean" });
    let bucket = json!({ "key": 7, "key_as_string": "true", "doc_count": 4 });
    assert_eq!(ask("terms", seven).await.unwrap()["buckets"], json!([bucket]));

    // Whether it fits is up to the type that was asked for.
    let deviation = "median_absolute_deviation";
    for (kind, field, asked, refusal) in [
        ("boxplot", "flag", Some("long"), None),
        ("boxplot", "flag", None, Some("unknown type")),
        ("boxplot", "count", Some("date"), Some("date")),
        (deviation, "count", Some("boolean"), Some("boolean")),
        (deviation, "count", Some("string"), Some("string")),
        ("date_histogram", "count", Some("boolean"), Some("boolean")),
        ("sum", "count", Some("date"), None),
    ] {
        let mut options = json!({ "field": field, "script": "_value" });
        if kind == "date_histogram" {
            options["fixed_interval"] = json!("1d");
        }
        if let Some(asked) = asked {
            options["value_type"] = json!(asked);
        }
        let answer = ask(kind, options.clone()).await;
        match refusal {
            None => assert!(answer.is_ok(), "{kind} {options}: {answer:?}"),
            Some(what) => {
                let reason = format!("Script yielding [{what}] is not supported for aggregation [{kind}]");
                assert!(answer.as_ref().is_err_and(|error| error.contains(&reason)), "{options}: {answer:?}");
            }
        }
    }
}

/// What stands in for a value is of the type that the field has in another
/// index, also after that has changed.
#[tokio::test(flavor = "multi_thread")]
async fn stand_ins_have_the_type_of_other_indexes() {
    let cluster = TestCluster::new();
    create(&cluster, "a-without", json!({ "tag": { "type": "keyword" } })).await;
    create(&cluster, "b-numbers", all_fields()).await;
    create(&cluster, "c-words", json!({ "count": { "type": "keyword" } })).await;
    create(&cluster, "d-unset", json!({ "tag": { "type": "constant_keyword" }, "n": { "type": "long" } }))
        .await;
    cluster.ingest_docs("d-unset", &[json!({ "n": 1 })]).await.unwrap();
    cluster.ingest_docs("a-without", &[json!({ "tag": "x" }), json!({ "tag": "y" })]).await.unwrap();
    cluster
        .ingest_docs("b-numbers", &[json!({ "count": 3, "day": 5 }), json!({ "tag": "z" })])
        .await
        .unwrap();
    cluster.ingest_docs("c-words", &[json!({ "count": "3" })]).await.unwrap();
    let agg = |field: &str, missing: Value| json!({ "terms": { "field": field, "missing": missing } });
    for _ in 0..2 {
        // An answer that was kept for one of them does not do for the other.
        let numbers =
            answer(&cluster, "a-without,b-numbers", json!({}), agg("count", json!("3"))).await.unwrap();
        assert_eq!(counts(&numbers), [(json!(3), 4)]);
        let words = answer(&cluster, "a-without,c-words", json!({}), agg("count", json!("3"))).await.unwrap();
        assert_eq!(counts(&words), [(json!("3"), 3)]);
        // A field that is the same for all is of words, with or without them.
        let unset = answer(&cluster, "b-numbers,d-unset", json!({}), agg("tag", json!("y"))).await.unwrap();
        assert_eq!(counts(&unset), [(json!("y"), 2), (json!("z"), 1)]);
        let days = agg("day", json!("1970-01-01T00:00:00.005Z"));
        let days = answer(&cluster, "a-without,b-numbers", json!({}), days).await.unwrap();
        assert_eq!(counts(&days), [(json!(5), 4)]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zeros_of_both_signs_are_two_pages() {
    let cluster = TestCluster::new();
    create(&cluster, "zeros", all_fields()).await;
    let docs = [3.5, -0.0, -0.0, 0.0, 0.5].map(|size| json!({ "size": size }));
    cluster.ingest_docs("zeros", &docs).await.unwrap();
    let mut wanted = vec![("-0.0", 2), ("0.0", 1), ("0.5", 1), ("3.5", 1)];
    for order in ["asc", "desc"] {
        let (mut after, mut found) = (Value::Null, Vec::new());
        while found.len() < 10 {
            let source = json!({ "size": { "terms": { "field": "size", "order": order } } });
            let mut options = json!({ "size": 1, "sources": [source] });
            if !after.is_null() {
                options["after"] = after;
            }
            let mut page =
                answer(&cluster, "zeros", json!({}), json!({ "composite": options })).await.unwrap();
            found.extend(counts(&page).into_iter().map(|(key, count)| (key["size"].to_string(), count)));
            after = page["after_key"].take();
            if after.is_null() {
                break;
            }
        }
        let found: Vec<(&str, u64)> = found.iter().map(|(key, count)| (key.as_str(), *count)).collect();
        assert_eq!(found, wanted, "{order}");
        wanted.reverse();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn numbers_without_end_are_told() {
    let cluster = TestCluster::new();
    create(&cluster, "numbers", all_fields()).await;
    // In two splits, one of which has only ordinary numbers.
    for docs in
        [[json!({ "count": 0 }), json!({ "count": 1 })], [json!({ "count": 3 }), json!({ "count": 5 })]]
    {
        cluster.ingest_docs("numbers", &docs).await.unwrap();
    }
    let ask = async |kind: &str, some: &str| {
        let script = json!(format!("doc['count'].value == 0 ? {some} : 1.5"));
        let options = match kind {
            "weighted_avg" => json!({ "value": { "script": script }, "weight": { "field": "count" } }),
            "percentile_ranks" => json!({ "script": script, "values": [1] }),
            _ => json!({ "script": script }),
        };
        answer(&cluster, "numbers", json!({}), json!({ kind: options })).await
    };
    let (inf, less, nan, none) = ("Infinity", "-Infinity", "NaN", Value::Null);
    for (some, name, wanted) in [
        (
            "1.0/0",
            inf,
            [("sum", json!(inf)), ("avg", json!(inf)), ("min", json!(1.5)), ("max", none.clone())],
        ),
        ("-1.0/0", less, [("sum", json!(less)), ("avg", json!(less)), ("min", none), ("max", json!(1.5))]),
        ("Double.NaN", nan, ["sum", "avg", "min", "max"].map(|kind| (kind, json!(nan)))),
    ] {
        for (kind, wanted) in wanted {
            assert_eq!(ask(kind, some).await.unwrap()["value"], wanted, "{kind} of {some}");
        }
        // The first of the weights is zero.
        assert_eq!(ask("weighted_avg", some).await.unwrap()["value"], nan, "{some}");
        for kind in ["stats", "extended_stats"] {
            let stats = ask(kind, some).await.unwrap();
            assert_eq!((&stats["sum"], &stats["count"]), (&json!(name), &json!(4)), "{kind} of {some}");
            assert_eq!(stats["min"] == nan && stats["max"] == nan, some == "Double.NaN", "{kind}: {stats}");
        }
        for kind in ["percentiles", "percentile_ranks", "boxplot", "median_absolute_deviation"] {
            let error = ask(kind, some).await.unwrap_err();
            assert!(error.contains(&format!("Invalid value: {name}")), "{kind} of {some}: {error}");
        }
    }
}

/// The same numbers in several segments are one bucket, also if there may be
/// more buckets than there are numbers.
#[tokio::test(flavor = "multi_thread")]
async fn equal_numbers_are_never_apart() {
    let cluster = TestCluster::new();
    create(&cluster, "clusters", all_fields()).await;
    for times in [3, 1, 7] {
        let docs: Vec<Value> =
            (0..times).flat_map(|_| [0.1, -4.0].map(|size| json!({ "size": size }))).collect();
        cluster.ingest_docs("clusters", &docs).await.unwrap();
    }
    for buckets in [2, 50] {
        let agg = json!({ "variable_width_histogram": { "field": "size", "buckets": buckets } });
        let answer = answer(&cluster, "clusters", json!({}), agg).await.unwrap();
        assert_eq!(counts(&answer), [(json!(-4.0), 11), (json!(0.1), 11)], "{buckets}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn words_may_be_repeated_and_very_long() {
    let cluster = TestCluster::new();
    create(&cluster, "words", all_fields()).await;
    let docs = [json!({ "count": [1, 1, 2], "tag": "a" }), json!({ "count": 3, "tag": "b" })];
    cluster.ingest_docs("words", &docs).await.unwrap();
    let long =
        "String s = 'é'; while (s.length() < 40000) s += s; emit(s.substring(0, 40000) + doc['tag'].value)";
    let runtime = json!({
        "twice": { "type": "keyword", "script": "emit('x'); emit(doc['tag'].value); emit('x')" },
        "long": { "type": "keyword", "script": long },
    });
    let body = json!({ "runtime_mappings": runtime });
    let ask = async |agg: Value| answer(&cluster, "words", body.clone(), agg).await.unwrap();

    // A script gets every value there is.
    let twice = json!({ "value_count": { "field": "twice", "script": "_value + '!'" } });
    assert_eq!(ask(twice).await["value"], 6);
    let options = json!({ "field": "count", "script": "_value.toString()", "value_type": "string" });
    assert_eq!(ask(json!({ "value_count": options })).await["value"], 4);

    let word = |tag: &str| json!("é".repeat(40_000) + tag);
    let terms = ask(json!({ "terms": { "field": "long" } })).await;
    assert_eq!(counts(&terms), [(word("a"), 1), (word("b"), 1)]);
    let some = ask(json!({ "terms": { "field": "long", "include": "é+b", "missing": "x" } })).await;
    assert_eq!(counts(&some), [(word("b"), 1)]);
    assert_eq!(ask(json!({ "cardinality": { "field": "long" } })).await["value"], 2);
    let source = json!({ "word": { "terms": { "field": "long" } } });
    let after = json!({ "word": word("a") });
    let page = ask(json!({ "composite": { "sources": [source], "after": after } })).await;
    assert_eq!(counts(&page), [(json!({ "word": word("b") }), 1)]);
}
