//! What aggregations answer: over nothing, over dates, over gaps, and over
//! documents that are spread in different ways.

use std::collections::{BTreeMap, BTreeSet};

use ruskdb_common::{Error, IndexConfig};
use ruskdb_geo::{Point, geohash, haversine, tile_of};
use ruskdb_search::request::read;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

fn config(name: &str) -> IndexConfig {
    let fields = json!({
        "tag": { "type": "keyword" },
        "count": { "type": "long" },
        "price": { "type": "double" },
        "flag": { "type": "boolean" },
        "day": { "type": "date" },
        "short": { "type": "date", "format": "yyyy-MM-dd" },
        "exact": { "type": "date_nanos" },
        "narrow": { "type": "date", "format": "date_hour_minute_second_millis" },
        "ip": { "type": "ip" },
        "note": { "type": "text" },
    });
    let config = json!({
        "name": name, "format": 3, "timestamp_field": "day", "mapping": { "properties": fields },
    });
    serde_json::from_value(config).unwrap()
}

async fn aggregate(cluster: &TestCluster, index: &str, query: Value, aggs: Value) -> Value {
    let body = json!({ "size": 0, "query": query, "aggs": aggs });
    cluster.search(index, body).await.unwrap().aggregations.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_has_an_answer_for_every_aggregation() {
    let cluster = TestCluster::new();
    cluster.create_index(config("empty")).await;
    cluster.create_index(config("full")).await;
    let doc = json!({ "tag": "a", "count": 1, "price": 1.5, "day": "2020-12-12", "ip": "10.0.0.1" });
    cluster.ingest_docs("full", &[doc]).await.unwrap();

    let no_buckets = json!({ "buckets": [] });
    let none = json!({ "value": null });
    let cases = [
        ("terms", json!({ "field": "tag" }), {
            json!({ "doc_count_error_upper_bound": 0, "sum_other_doc_count": 0, "buckets": [] })
        }),
        ("histogram", json!({ "field": "count", "interval": 5 }), no_buckets.clone()),
        ("date_histogram", json!({ "field": "day", "fixed_interval": "1d" }), no_buckets.clone()),
        ("rare_terms", json!({ "field": "tag" }), no_buckets.clone()),
        ("ip_prefix", json!({ "field": "ip", "prefix_length": 8 }), no_buckets.clone()),
        ("variable_width_histogram", json!({ "field": "count" }), no_buckets),
        ("auto_date_histogram", json!({ "field": "day" }), json!({ "buckets": [], "interval": "1s" })),
        ("value_count", json!({ "field": "tag" }), json!({ "value": 0 })),
        ("cardinality", json!({ "field": "tag" }), json!({ "value": 0 })),
        ("sum", json!({ "field": "price" }), json!({ "value": 0.0 })),
        ("sum", json!({ "field": "short" }), json!({ "value": 0.0, "value_as_string": "1970-01-01" })),
        ("min", json!({ "field": "price" }), none.clone()),
        ("max", json!({ "field": "day" }), none.clone()),
        ("avg", json!({ "field": "nowhere" }), none),
        ("stats", json!({ "field": "count" }), {
            json!({ "count": 0, "min": null, "max": null, "avg": null, "sum": 0.0 })
        }),
        ("percentiles", json!({ "field": "price", "percents": [50] }), json!({ "values": { "50.0": null } })),
        ("range", json!({ "field": "count", "ranges": [{ "to": 5 }] }), {
            json!({ "buckets": [{ "key": "*-5.0", "to": 5.0, "doc_count": 0 }] })
        }),
        // One range need not be in a list.
        ("ip_range", json!({ "field": "ip", "ranges": { "to": "10.0.0.1" } }), {
            json!({ "buckets": [{ "key": "*-10.0.0.1", "to": "10.0.0.1", "doc_count": 0 }] })
        }),
        ("filter", json!({ "term": { "tag": "a" } }), json!({ "doc_count": 0 })),
        ("filters", json!({ "filters": { "a": { "term": { "tag": "a" } } } }), {
            json!({ "buckets": { "a": { "doc_count": 0 } } })
        }),
        ("missing", json!({ "field": "tag" }), json!({ "doc_count": 0 })),
        ("roaring_bitmap", json!({ "field": "count" }), json!({ "value": "AAAAAAAAAAA=" })),
        ("top_hits", json!({}), {
            json!({ "hits": { "total": { "value": 0, "relation": "eq" }, "max_score": null, "hits": [] } })
        }),
    ];
    let mut aggs = serde_json::Map::new();
    for (n, (kind, options, _)) in cases.iter().enumerate() {
        aggs.insert(n.to_string(), json!({ *kind: options }));
    }
    let inner = json!({ "field": "day" });
    aggs.insert(
        "outer".into(),
        json!({ "filter": { "match_all": {} }, "aggs": { "inner": { "max": inner } } }),
    );
    aggs.insert("notable".into(), json!({ "significant_terms": { "field": "tag" } }));
    aggs.insert("words".into(), json!({ "significant_text": { "field": "note" } }));
    let ways = [
        // Without splits, with one that no document is found in, and with
        // one that need not be looked at.
        ("empty", json!({ "match_all": {} })),
        ("full", json!({ "match_none": {} })),
        ("full", json!({ "term": { "tag": "b" } })),
        ("full", json!({ "range": { "day": { "gte": "2030-01-01" } } })),
    ];
    for (index, query) in ways {
        let answers = aggregate(&cluster, index, query.clone(), Value::Object(aggs.clone())).await;
        for (n, (kind, options, wanted)) in cases.iter().enumerate() {
            assert_eq!(&answers[n.to_string()], wanted, "{kind} {options} on {index}, {query}");
        }
        assert_eq!(answers["outer"], json!({ "doc_count": 0, "inner": { "value": null } }));
        // These know of the others all the same.
        let others = u64::from(index == "full");
        for name in ["notable", "words"] {
            assert_eq!(answers[name], json!({ "doc_count": 0, "bg_count": others, "buckets": [] }));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn moments_are_milliseconds_and_written_like_their_field() {
    let cluster = TestCluster::new();
    cluster.create_index(config("days")).await;
    let docs = ["2020-12-12T00:00:00.000Z", "2020-12-14T12:00:00.250Z"].map(|moment| {
        json!({ "tag": "a", "day": moment, "short": moment[..10], "exact": moment.replace('Z', "123456Z") })
    });
    cluster.ingest_docs("days", &docs).await.unwrap();

    let first = 1_607_731_200_000.0;
    let texts = [
        ("day", 1_607_947_200_250.0, ["2020-12-12T00:00:00.000Z", "2020-12-14T12:00:00.250Z"]),
        ("exact", 1_607_947_200_250.0, ["2020-12-12T00:00:00.000Z", "2020-12-14T12:00:00.250Z"]),
        ("short", 1_607_904_000_000.0, ["2020-12-12", "2020-12-14"]),
    ];
    for (field, last, [first_text, last_text]) in texts {
        let of = json!({ "field": field });
        let answers = aggregate(
            &cluster,
            "days",
            json!({ "match_all": {} }),
            json!({
                "min": { "min": of }, "max": { "max": of }, "avg": { "avg": of }, "stats": { "stats": of },
                "ends": { "percentiles": { "field": field, "percents": [0, 100] } },
                "top": { "top_metrics": { "metrics": of, "sort": { field: "desc" } } },
                "terms": { "terms": { "field": field, "order": { "_key": "desc" }, "size": 1 } },
                "by_tag": { "terms": { "field": "tag" }, "aggs": { "last": { "max": of } } },
                "months": { "date_histogram": { "field": field, "calendar_interval": "month" } },
            }),
        )
        .await;
        let number = |number: f64, text: &str| json!({ "value": number, "value_as_string": text });
        assert_eq!(answers["min"], number(first, first_text), "{field}");
        assert_eq!(answers["max"], number(last, last_text), "{field}");
        assert_eq!(answers["avg"]["value"], (first + last) / 2.0, "{field}");
        assert_eq!(answers["stats"]["max"], last, "{field}");
        assert_eq!(answers["stats"]["max_as_string"], last_text, "{field}");
        assert_eq!(answers["ends"]["values"]["100.0"], last, "{field}");
        assert_eq!(answers["ends"]["values"]["0.0_as_string"], first_text, "{field}");
        assert_eq!(answers["top"]["top"][0]["metrics"][field], last_text, "{field}");
        assert_eq!(answers["top"]["top"][0]["sort"], json!([last_text]), "{field}");
        let bucket = json!({ "key": last as i64, "key_as_string": last_text, "doc_count": 1 });
        assert_eq!(answers["terms"]["buckets"], json!([bucket]), "{field}");
        assert_eq!(answers["by_tag"]["buckets"][0]["last"], number(last, last_text), "{field}");
        assert_eq!(answers["months"]["buckets"][0]["key"], 1_606_780_800_000_i64, "{field}");
        assert_eq!(answers["months"]["buckets"][0]["doc_count"], 2, "{field}");
    }
    let refused = json!({ "aggs": { "a": { "boxplot": { "field": "day" } } } });
    let error = cluster.search("days", refused).await.unwrap_err();
    let Error::Problem(problem) = error else { panic!("{error:?}") };
    let reason = &problem.cause.as_ref().unwrap_or(&problem).reason;
    assert!(reason.ends_with("of type [date] is not supported for aggregation [boxplot]"), "{reason}");

    // Two of these add up to a year that the format cannot write.
    let late = json!({ "day": docs[0]["day"], "short": "9000-01-01", "narrow": "9000-01-01T00:00:00.000" });
    cluster.ingest_docs("days", &[late.clone(), late]).await.unwrap();
    let stats = |field: &str| json!({ "aggs": { "a": { "stats": { "field": field } } } });
    let answers = cluster.search("days", stats("short")).await.unwrap().aggregations.unwrap();
    assert!(answers["a"]["sum_as_string"].as_str().unwrap().starts_with("+16"), "{answers}");
    let error = format!("{:?}", cluster.search("days", stats("narrow")).await.unwrap_err());
    let reason = "Cannot format stat [sum] with format [DocValueFormat.DateTime(format[date_hour_minute_second_millis] \
                  locale[en], Z, MILLISECONDS)]";
    assert!(error.contains(reason), "{error}");
}

/// Numbers may differ in what adding in another order loses.
fn assert_same(a: &Value, b: &Value, at: &str) {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            assert!(a.keys().eq(b.keys()), "{at}: {a:?} {b:?}");
            a.iter().for_each(|(key, value)| assert_same(value, &b[key], &format!("{at}.{key}")));
        }
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "{at}: {a:?} {b:?}");
            a.iter().zip(b).enumerate().for_each(|(n, (a, b))| assert_same(a, b, &format!("{at}[{n}]")));
        }
        (Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            assert!((x - y).abs() <= 1e-9 * x.abs().max(y.abs()), "{at}: {a} {b}");
        }
        _ => assert_eq!(a, b, "{at}"),
    }
}

/// The same documents in one split and in many, where dictionaries, bounds
/// and orders of values differ, have the same answers. A part of them is
/// also counted by hand.
#[tokio::test(flavor = "multi_thread")]
async fn answers_do_not_depend_on_how_documents_are_spread() {
    let mut state = 11u64;
    let mut below = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let docs: Vec<Value> = (0..3000)
        .map(|n| {
            // Later documents have other tags, and more and more dates.
            let mut doc = json!({ "day": 1_600_000_000_000u64 + n * 5_000_000 + below(9_000_000) });
            let tag = |n: u64| format!("t{n:02}");
            match below(4) {
                0 => {}
                1 => doc["tag"] = json!([tag(below(20) + n / 100), tag(below(20))]),
                _ => doc["tag"] = json!(tag(below(20) + n / 100)),
            }
            if below(3) > 0 {
                doc["count"] = json!(below(200) as i64 - 100);
            }
            if below(5) > 0 {
                doc["price"] = json!(below(100_000) as f64 / 100.0);
            }
            if below(2) > 0 {
                doc["flag"] = json!(below(3) == 0);
                doc["ip"] = json!(format!("10.0.{}.{}", below(4), below(3)));
                doc["note"] = json!(format!("Word{} and word{}", below(9), below(30)));
            }
            doc
        })
        .collect();
    let cluster = TestCluster::new();
    for (name, size) in [("one", 3000), ("few", 1100), ("many", 230)] {
        cluster.create_index(config(name)).await;
        for some in docs.chunks(size) {
            cluster.ingest_docs(name, some).await.unwrap();
        }
    }
    assert_eq!(cluster.num_splits("one").await, 1);
    assert!(cluster.num_splits("many").await > 3);

    let metrics = json!({
        "stats": { "extended_stats": { "field": "price" } }, "tags": { "cardinality": { "field": "tag" } },
        "ips": { "cardinality": { "field": "ip" } }, "last": { "max": { "field": "day" } },
        "given": { "value_count": { "field": "tag" } }, "words": { "string_stats": { "field": "tag" } },
        "top": { "top_metrics": { "metrics": { "field": "count" }, "sort": { "day": "desc" } } },
        "weighted": { "weighted_avg": { "value": { "field": "price" }, "weight": { "field": "price" } } },
    });
    let tags = json!({ "field": "tag", "size": 100 });
    let every = json!({ "every": { "terms": { "field": "tag", "size": 100, "min_doc_count": 0 },
                                   "aggs": { "sum": { "sum": { "field": "count" } } } } });
    let aggs = json!({
        "tags": { "terms": tags, "aggs": metrics },
        "rich": { "terms": { "field": "tag", "size": 100, "order": { "price": "desc" } },
                  "aggs": { "price": { "avg": { "field": "price" } } } },
        "nested": { "terms": tags, "aggs": {
            "flags": { "terms": { "field": "flag" }, "aggs": { "sum": { "sum": { "field": "count" } } } },
            "ips": { "terms": { "field": "ip", "size": 50 } } } },
        "counts": { "histogram": { "field": "count", "interval": 7, "offset": 2, "min_doc_count": 0 },
                    "aggs": { "sum": { "sum": { "field": "price" } }, "all": { "cumulative_sum": { "buckets_path": "sum" } } } },
        "months": { "date_histogram": { "field": "day", "calendar_interval": "month", "time_zone": "Europe/Paris" },
                    "aggs": { "tags": { "terms": tags } } },
        "hours": { "date_histogram": { "field": "day", "fixed_interval": "36h" } },
        "ranges": { "range": { "field": "price", "ranges": [{ "to": 100 }, { "from": 50, "to": 500 }, { "from": 500 }] }, "aggs": metrics },
        "nets": { "ip_range": { "field": "ip", "ranges": [{ "mask": "10.0.1.0/24" }, { "from": "10.0.2.0" }] } },
        "filters": { "filters": { "filters": [{ "term": { "tag": "t03" } }, { "range": { "count": { "gt": 5 } } }], "other_bucket": true }, "aggs": metrics },
        "without": { "missing": { "field": "price" }, "aggs": metrics },
        "pairs": { "multi_terms": { "terms": [{ "field": "tag" }, { "field": "flag", "missing": false }], "size": 100 },
                   "aggs": metrics },
        "page": { "composite": { "size": 40, "sources": [
            { "tag": { "terms": { "field": "tag", "order": "desc" } } },
            { "ip": { "terms": { "field": "ip", "missing_bucket": true } } } ] }, "aggs": metrics },
        "rare": { "rare_terms": { "field": "tag", "max_doc_count": 60 }, "aggs": metrics },
        "subnets": { "ip_prefix": { "field": "ip", "prefix_length": 31 }, "aggs": metrics },
        "auto": { "auto_date_histogram": { "field": "day", "buckets": 12 }, "aggs": metrics },
        "tag_auto": { "terms": tags, "aggs": {
            "auto": { "auto_date_histogram": { "field": "day", "buckets": 3 }, "aggs": { "tags": { "terms": tags } } } } },
        "notable": { "significant_terms": { "field": "tag", "size": 50, "min_doc_count": 2 }, "aggs": metrics },
        "flags": { "terms": { "field": "flag" }, "aggs": {
            "tags": { "significant_terms": { "field": "tag", "background_filter": { "range": { "count": { "gt": 5 } } } } },
            "words": { "significant_text": { "field": "note", "chi_square": {} } } } },
        "close": { "variable_width_histogram": { "field": "count", "buckets": 8 }, "aggs": metrics },
        // Tags without documents, of which each split has others.
        "gaps": { "terms": { "field": "ip", "size": 50 }, "aggs": every },
        "gap_steps": { "histogram": { "field": "count", "interval": 40, "min_doc_count": 1 }, "aggs": {
            "small": { "filters": { "filters": [{ "range": { "price": { "lt": 5 } } }] }, "aggs": every } } },
        "gap_days": { "auto_date_histogram": { "field": "day", "buckets": 12 }, "aggs": every },
        "gap_page": { "composite": { "size": 30, "sources": [{ "ip": { "terms": { "field": "ip" } } },
            { "flag": { "terms": { "field": "flag" } } }] }, "aggs": every },
        "gap_rare": { "rare_terms": { "field": "count", "max_doc_count": 9 }, "aggs": {
            "flags": { "terms": { "field": "flag", "min_doc_count": 0 }, "aggs": every } } },
    });
    for query in [
        json!({ "match_all": {} }),
        json!({ "range": { "count": { "gte": 0 } } }),
        json!({ "term": { "tag": "t07" } }),
    ] {
        let one = aggregate(&cluster, "one", query.clone(), aggs.clone()).await;
        for name in ["few", "many"] {
            let other = aggregate(&cluster, name, query.clone(), aggs.clone()).await;
            assert_same(&one, &other, &format!("{name} {query}"));
        }

        let has = |doc: &Value, tag: &str| match &doc["tag"] {
            Value::Array(tags) => tags.iter().any(|other| other == tag),
            other => other == tag,
        };
        let found =
            docs.iter().filter(|doc| match query.as_object().unwrap().keys().next().unwrap().as_str() {
                "range" => doc["count"].as_i64().is_some_and(|count| count >= 0),
                "term" => has(doc, "t07"),
                _ => true,
            });
        let found: Vec<&Value> = found.collect();
        for bucket in one["tags"]["buckets"].as_array().unwrap() {
            let own: Vec<&&Value> =
                found.iter().filter(|doc| has(doc, bucket["key"].as_str().unwrap())).collect();
            assert_eq!(bucket["doc_count"], own.len(), "{bucket}");
            let prices: Vec<f64> = own.iter().filter_map(|doc| doc["price"].as_f64()).collect();
            assert_eq!(bucket["stats"]["count"], prices.len(), "{bucket}");
            let sum = json!(prices.iter().sum::<f64>());
            assert_same(&bucket["stats"]["sum"], &sum, "sum of prices");
            let last = own.iter().map(|doc| doc["day"].as_u64().unwrap()).max().unwrap();
            assert_eq!(bucket["last"]["value"], last as f64, "{bucket}");
        }
        let rare = one["tags"]["buckets"].as_array().unwrap().iter();
        let rare = rare.filter(|bucket| bucket["doc_count"].as_u64().unwrap() <= 60).count();
        assert_eq!(one["rare"]["buckets"].as_array().unwrap().len(), rare);
        let dated = one["auto"]["buckets"].as_array().unwrap();
        assert!((1..=12).contains(&dated.len()), "{}", dated.len());
        let counts = dated.iter().map(|bucket| bucket["doc_count"].as_u64().unwrap());
        assert_eq!(counts.sum::<u64>(), found.len() as u64);
        for bucket in one["notable"]["buckets"].as_array().unwrap() {
            let all = docs.iter().filter(|doc| has(doc, bucket["key"].as_str().unwrap())).count();
            assert_eq!(bucket["bg_count"], all, "{bucket}");
        }
    }
}

/// The same number is one value, whatever type each index has it with. What
/// Elasticsearch says to these.
#[tokio::test(flavor = "multi_thread")]
async fn numbers_of_different_types_are_the_same_numbers() {
    let cluster = TestCluster::new();
    let most = u64::MAX;
    let big = 9_007_199_254_740_993u64;
    for (name, kind, values) in [
        ("huge", "unsigned_long", json!([1, 5, big, most])),
        ("long", "long", json!([1, 5, big, -3])),
        ("int", "integer", json!([1, 5, 0])),
        ("double", "double", json!([1, 0.5])),
        ("flag", "boolean", json!([true, false])),
    ] {
        let fields = json!({ "v": { "type": kind }, "g": { "type": "keyword" } });
        let config = json!({ "name": name, "format": 3, "mapping": { "properties": fields } });
        cluster.create_index(serde_json::from_value(config).unwrap()).await;
        let docs = values.as_array().unwrap().iter().map(|v| json!({ "v": v, "g": (v == 1).to_string() }));
        cluster.ingest_docs(name, &docs.collect::<Vec<_>>()).await.unwrap();
    }
    let all = json!({ "match_all": {} });
    let buckets = |answer: &Value| -> Vec<(Value, u64)> {
        let buckets = answer["buckets"].as_array().unwrap().iter();
        buckets.map(|one| (one["key"].clone(), one["doc_count"].as_u64().unwrap())).collect()
    };
    let aggs = json!({
        "keys": { "terms": { "field": "v", "order": { "_key": "asc" } } },
        "twice": { "terms": { "field": "v", "min_doc_count": 2 } },
        "seen": { "cardinality": { "field": "v" } },
    });
    let big_one = big as f64;
    for (indexes, keys, seen) in [
        ("huge,long", json!([[-3.0, 1], [1.0, 2], [5.0, 2], [big_one, 2], [most as f64, 1]]), None),
        ("int,huge", json!([[0.0, 1], [1.0, 2], [5.0, 2], [big_one, 1], [most as f64, 1]]), None),
        ("huge,double", json!([[0.5, 1], [1.0, 2], [5.0, 1], [big_one, 1], [most as f64, 1]]), None),
        ("long,int", json!([[-3, 1], [0, 1], [1, 2], [5, 2], [big, 1]]), Some(5)),
        ("flag,int", json!([[0, 2], [1, 2], [5, 1]]), Some(3)),
        ("long,flag", json!([[-3, 1], [0, 1], [1, 2], [5, 1], [big, 1]]), Some(5)),
    ] {
        let answer = aggregate(&cluster, indexes, all.clone(), aggs.clone()).await;
        assert_eq!(json!(buckets(&answer["keys"])), keys, "{indexes}");
        let twice = keys.as_array().unwrap().iter().filter(|bucket| bucket[1] == 2).count();
        assert_eq!(buckets(&answer["twice"]).len(), twice, "{indexes}");
        if let Some(seen) = seen {
            assert_eq!(answer["seen"]["value"], seen, "{indexes}");
        }
    }

    // These keep whole numbers as they are. What is rare in one index only
    // is not rare.
    let more = [json!({ "v": big, "g": "false" }), json!({ "v": big, "g": "false" })];
    cluster.ingest_docs("huge", &more).await.unwrap();
    let ones = json!({ "term": { "g": "true" } });
    for indexes in ["huge,long", "long,huge"] {
        let rare = json!({ "rare": { "rare_terms": { "field": "v", "max_doc_count": 2 } } });
        let answer = aggregate(&cluster, indexes, all.clone(), rare).await;
        let expected = json!([[-3, 1], [most, 1], [1, 2], [5, 2]]);
        assert_eq!(json!(buckets(&answer["rare"])), expected, "{indexes}");
        let notable = json!({ "notable": { "significant_terms": { "field": "v", "min_doc_count": 1 } } });
        let answer = aggregate(&cluster, indexes, ones.clone(), notable.clone()).await;
        let bucket = json!({ "key": 1, "doc_count": 2, "bg_count": 2, "score": 4.0 });
        assert_eq!(answer["notable"], json!({ "doc_count": 2, "bg_count": 10, "buckets": [bucket] }));
        let answer = aggregate(&cluster, indexes, json!({ "term": { "v": big } }), notable).await;
        let bucket = &answer["notable"]["buckets"][0];
        assert_eq!((&bucket["key"], &bucket["bg_count"]), (&json!(big), &json!(4)), "{indexes}");
    }
    // An index that cannot answer takes no part in the comparison either.
    let notable = json!({ "it": { "significant_terms": { "field": "v", "min_doc_count": 1 } } });
    let body = json!({ "size": 0, "query": ones, "aggs": notable });
    let found = cluster.search("long,double", body).await.unwrap();
    assert_eq!(found.failures.len(), 1);
    let found = &found.aggregations.unwrap()["it"];
    let bucket = json!({ "key": 1, "doc_count": 1, "bg_count": 1, "score": 3.0 });
    assert_eq!(*found, json!({ "doc_count": 1, "bg_count": 4, "buckets": [bucket] }));
}

/// Those listed as without documents have none, and are the ones that the
/// order wants, however many others there are.
#[tokio::test(flavor = "multi_thread")]
async fn terms_listed_without_documents_have_none() {
    let docs: Vec<Value> = (0..900u32)
        .map(|n| {
            // One group has most of the tags, the others have few.
            let group = if n % 3 == 0 { n % 7 } else { 7 };
            json!({ "count": group, "tag": format!("t{:03}", n * 7 % 450), "price": 1 + n % 5 })
        })
        .collect();
    let mut found: BTreeMap<u64, BTreeMap<&str, (u64, u64)>> = BTreeMap::new();
    for doc in &docs {
        let tags = found.entry(doc["count"].as_u64().unwrap()).or_default();
        let one = tags.entry(doc["tag"].as_str().unwrap()).or_default();
        *one = (one.0 + 1, one.1 + doc["price"].as_u64().unwrap());
    }
    let cluster = TestCluster::new();
    cluster.create_index(config("one")).await;
    cluster.ingest_docs("one", &docs).await.unwrap();
    cluster.create_index(config("many")).await;
    for part in docs.chunks(150) {
        cluster.ingest_docs("many", part).await.unwrap();
    }
    assert!(cluster.num_splits("many").await > 1);
    let orders = [
        json!([{ "_count": "asc" }]),
        json!([{ "_count": "asc" }, { "_key": "desc" }]),
        json!([{ "_key": "desc" }]),
        json!([{ "_key": "asc" }]),
        json!([{ "sum": "asc" }]),
        json!([{ "_count": "desc" }]),
    ];
    for order in &orders {
        let tags = json!({ "field": "tag", "min_doc_count": 0, "size": 6, "order": order });
        let sum = json!({ "sum": { "sum": { "field": "price" } } });
        let tags = json!({ "tags": { "terms": tags, "aggs": sum } });
        let aggs = json!({ "groups": { "terms": { "field": "count" }, "aggs": tags } });
        for index in ["one", "many"] {
            let answer = aggregate(&cluster, index, json!({ "match_all": {} }), aggs.clone()).await;
            for group in answer["groups"]["buckets"].as_array().unwrap() {
                let in_group = &found[&group["key"].as_u64().unwrap()];
                let shown = group["tags"]["buckets"].as_array().unwrap();
                assert_eq!(shown.len(), 6, "{index} {order}");
                let all: BTreeSet<&str> = found.values().flat_map(BTreeMap::keys).copied().collect();
                let mut expected: Vec<(&str, u64, u64)> = all
                    .into_iter()
                    .map(|tag| {
                        let (count, sum) = in_group.get(tag).copied().unwrap_or_default();
                        (tag, count, sum)
                    })
                    .collect();
                match order[0].as_object().unwrap().iter().next().unwrap() {
                    (by, way) if by == "_key" && way == "desc" => expected.reverse(),
                    (by, way) if by == "_count" && way == "desc" => {
                        expected.sort_by_key(|(_, count, _)| std::cmp::Reverse(*count));
                    }
                    (by, _) if by == "_count" => {
                        if order.as_array().unwrap().len() > 1 {
                            expected.reverse();
                        }
                        expected.sort_by_key(|(_, count, _)| *count);
                    }
                    (by, _) if by == "sum" => expected.sort_by_key(|(_, _, sum)| *sum),
                    _ => {}
                }
                let seen = |bucket: &Value| {
                    let sum = bucket["sum"]["value"].as_f64().unwrap() as u64;
                    (bucket["key"].as_str().unwrap().to_string(), bucket["doc_count"].as_u64().unwrap(), sum)
                };
                let shown: Vec<_> = shown.iter().map(seen).collect();
                let expected =
                    expected.iter().take(6).map(|(tag, count, sum)| (tag.to_string(), *count, *sum));
                assert_eq!(shown, expected.collect::<Vec<_>>(), "{index} {order} in {}", group["key"]);
            }
        }
    }
}

/// A document may have several weights as long as it has no value.
#[tokio::test(flavor = "multi_thread")]
async fn only_documents_with_values_need_one_weight() {
    let cluster = TestCluster::new();
    cluster.create_index(config("weighed")).await;
    let docs = [
        json!({ "count": [1, 2] }),
        json!({ "price": 3, "count": 2 }),
        json!({ "price": 1, "count": 0 }),
        json!({ "price": [4, 5], "count": 1 }),
    ];
    cluster.ingest_docs("weighed", &docs).await.unwrap();
    let ask = |value: Value| {
        let average = json!({ "weighted_avg": { "value": value, "weight": { "field": "count" } } });
        cluster.search("weighed", json!({ "size": 0, "aggs": { "it": average } }))
    };
    let found = ask(json!({ "field": "price" })).await.unwrap().aggregations.unwrap();
    assert_eq!(found["it"]["value"], 3.75);
    let failure = format!("{:?}", ask(json!({ "field": "price", "missing": 1 })).await.unwrap_err());
    assert!(failure.contains("more than one weight for a single document"), "{failure}");
}

/// Whatever is asked inside of a bucket has the answer of a search for the
/// documents of that bucket, also where there are none of them.
#[tokio::test(flavor = "multi_thread")]
async fn terms_without_documents_do_not_mix_up_what_is_inside_of_others() {
    let docs = (0..1200).map(|n| {
        let ip = format!("10.0.{}.{}", n % 5, n % 7);
        json!({
            "tag": format!("t{:02}", n % 40), "flag": n % 2 == 1, "count": n * 7, "price": (n % 9) as f64 / 2.0,
            "day": 1_600_000_000_000u64 + n * 5_000_000, "ip": ip, "note": format!("word{} thing", n % 3),
        })
    });
    let cluster = TestCluster::new();
    cluster.create_index(config("odd")).await;
    cluster.ingest_docs("odd", &docs.collect::<Vec<_>>()).await.unwrap();

    let sum = json!({ "sum": { "sum": { "field": "count" } } });
    let few = json!([{ "to": 1 }, { "from": 1, "to": 3 }, { "from": 2 }]);
    let small = json!({ "range": { "price": { "lt": 2 } } });
    let late = json!({ "range": { "count": { "gte": 4000 } } });
    let days = json!([{ "to": "2020-09-20" }, { "from": "2020-09-20" }]);
    let subs = json!({
        "one": { "filters": { "filters": { "late": late } }, "aggs": sum },
        "filters": { "filters": { "filters": [late, small], "other_bucket": true }, "aggs": sum },
        "pairs": { "adjacency_matrix": { "filters": { "late": late, "small": small } }, "aggs": sum },
        "range": { "range": { "field": "price", "ranges": [{ "from": 2 }] }, "aggs": sum },
        "ranges": { "range": { "field": "price", "ranges": few }, "aggs": {
            "again": { "range": { "field": "count", "ranges": [{ "to": 5000 }, { "from": 5000 }] }, "aggs": sum } } },
        "bare": { "range": { "field": "price", "ranges": few } },
        "days": { "date_range": { "field": "day", "ranges": days }, "aggs": sum },
        "nets": { "ip_range": { "field": "ip", "ranges": [{ "mask": "10.0.1.0/24" }, { "from": "10.0.2.0" }] } },
        "filter": { "filter": late, "aggs": { "ranges": { "range": { "field": "price", "ranges": few } } } },
        "missing": { "missing": { "field": "price" } },
        "sample": { "sampler": { "shard_size": 5 }, "aggs": sum },
        "counts": { "terms": { "field": "count", "size": 3, "order": { "_key": "desc" } } },
        "with_sum": { "terms": { "field": "count", "size": 3 }, "aggs": sum },
        "best": { "terms": { "field": "count", "size": 3, "order": { "sum": "desc" } }, "aggs": sum },
        "empty": { "terms": { "field": "ip", "min_doc_count": 0 }, "aggs": {
            "ranges": { "range": { "field": "price", "ranges": few }, "aggs": sum } } },
        "rare": { "rare_terms": { "field": "count" } },
        "notable": { "significant_terms": { "field": "ip" } },
        "words": { "significant_text": { "field": "note" } },
        "steps": { "histogram": { "field": "count", "interval": 7, "min_doc_count": 1 } },
        "auto": { "auto_date_histogram": { "field": "day", "buckets": 4 }, "aggs": sum },
        "subnets": { "ip_prefix": { "field": "ip", "prefix_length": 24 }, "aggs": sum },
        "tuples": { "multi_terms": { "terms": [{ "field": "ip" }, { "field": "price" }] }, "aggs": sum },
        "stats": { "extended_stats": { "field": "price" } }, "middle": { "percentiles": { "field": "price" } },
        "hdr": { "percentiles": { "field": "price", "hdr": {} } }, "seen": { "cardinality": { "field": "count" } },
        "strings": { "string_stats": { "field": "tag" } }, "matrix": { "matrix_stats": { "fields": ["price", "count"] } },
        "weighted": { "weighted_avg": { "value": { "field": "price" }, "weight": { "field": "count" } } },
        "top": { "top_metrics": { "metrics": { "field": "count" }, "sort": { "day": "desc" } } },
        "hits": { "top_hits": { "size": 2, "sort": { "day": "desc" } } }, "sum": { "sum": { "field": "count" } },
    });
    let odd = json!({ "term": { "flag": true } });
    let tags = |more: Value| {
        let mut tags = json!({ "field": "tag", "min_doc_count": 0 });
        tags.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "terms": tags, "aggs": subs })
    };
    let aggs = json!({
        "all": tags(json!({ "size": 100 })), "few": tags(json!({ "size": 21 })),
        "names": tags(json!({ "size": 5, "order": { "_key": "desc" } })),
        "sums": tags(json!({ "size": 23, "order": { "sum": "desc" } })),
    });
    let mut alone = BTreeMap::new();
    for n in 0..40 {
        let tag = format!("t{n:02}");
        let query = json!({ "bool": { "filter": [odd, { "term": { "tag": tag } }] } });
        alone.insert(tag, aggregate(&cluster, "odd", query, subs.clone()).await);
    }
    let answer = aggregate(&cluster, "odd", odd.clone(), aggs).await;
    for (name, buckets, empty) in [("all", 40, 20), ("few", 21, 1), ("names", 5, 2), ("sums", 23, 3)] {
        let found = answer[name]["buckets"].as_array().unwrap();
        assert_eq!(found.len(), buckets, "{name}");
        assert_eq!(found.iter().filter(|bucket| bucket["doc_count"] == 0).count(), empty, "{name}");
        for bucket in found {
            let tag = bucket["key"].as_str().unwrap();
            for (sub, wanted) in alone[tag].as_object().unwrap() {
                assert_same(&bucket[sub], wanted, &format!("{name}.{tag}.{sub}"));
            }
        }
    }
}

/// Going from page to page finds every combination of values once, in order,
/// with as many documents as there are.
#[tokio::test(flavor = "multi_thread")]
async fn pages_of_a_composite_are_all_there_is() {
    let cluster = TestCluster::new();
    cluster.create_index(config("pages")).await;
    let docs: Vec<Value> = (0..600u64)
        .map(|n| {
            let mut doc = json!({ "day": 1_600_000_000_000u64 + n * 40_000_000 });
            if n % 5 > 0 {
                doc["tag"] = json!([format!("t{}", n * 7 % 11), format!("t{}", n * 3 % 4)]);
            }
            if n % 3 > 0 {
                doc["count"] = json!((n * 13 % 50) as i64 - 25);
            }
            doc
        })
        .collect();
    for some in docs.chunks(170) {
        cluster.ingest_docs("pages", some).await.unwrap();
    }

    const DAY: i64 = 86_400_000;
    let mut wanted: std::collections::BTreeMap<(i64, Option<i64>, String), u64> = Default::default();
    for doc in &docs {
        let mut tags: Vec<&str> =
            doc["tag"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        tags.sort_unstable();
        tags.dedup();
        let week = doc["day"].as_i64().unwrap() / (7 * DAY) * (7 * DAY);
        let step = doc["count"].as_i64().map(|count| count.div_euclid(10) * 10);
        for tag in tags {
            *wanted.entry((-week, step, tag.to_owned())).or_default() += 1;
        }
    }

    for size in [1000, 37] {
        let mut after = Value::Null;
        let mut found = Vec::new();
        loop {
            let mut composite = json!({ "size": size, "sources": [
                { "week": { "date_histogram": { "field": "day", "fixed_interval": "7d", "order": "desc" } } },
                { "step": { "histogram": { "field": "count", "interval": 10, "missing_bucket": true } } },
                { "tag": { "terms": { "field": "tag" } } },
            ] });
            if !after.is_null() {
                composite["after"] = after;
            }
            let aggs = json!({ "all": { "composite": composite } });
            let mut answer = aggregate(&cluster, "pages", json!({ "match_all": {} }), aggs).await;
            let buckets = answer["all"]["buckets"].as_array().unwrap();
            found.extend(buckets.iter().map(|bucket| {
                let key = &bucket["key"];
                let step = key["step"].as_f64().map(|step| step as i64);
                let tag = key["tag"].as_str().unwrap().to_owned();
                ((-key["week"].as_i64().unwrap(), step, tag), bucket["doc_count"].as_u64().unwrap())
            }));
            assert!(buckets.len() <= size);
            after = answer["all"]["after_key"].take();
            if after.is_null() {
                break;
            }
        }
        assert_eq!(found, wanted.clone().into_iter().collect::<Vec<_>>(), "pages of {size}");
    }
}

/// A bucket without documents counts as a gap even where its metrics have a
/// value, such as a sum of 0.
#[tokio::test(flavor = "multi_thread")]
async fn pipelines_treat_empty_buckets_as_asked() {
    let cluster = TestCluster::new();
    cluster.create_index(config("gaps")).await;
    let docs = [(0, 1.0), (0, 2.0), (2, 5.0)].map(|(count, price)| json!({ "count": count, "price": price }));
    cluster.ingest_docs("gaps", &docs).await.unwrap();

    let (none, null) = (Value::Null, json!({ "value": null }));
    let number = |number: f64| json!({ "value": number });
    let cases = [
        ("skip", 4.0, [none.clone(), null.clone(), null], [number(3.0), none.clone(), number(8.0)], 2),
        (
            "insert_zeros",
            8.0 / 3.0,
            [none.clone(), number(-3.0), number(5.0)],
            [3.0, 3.0, 5.0].map(number),
            3,
        ),
        ("keep_values", 8.0 / 3.0, [none, number(-3.0), number(5.0)], [3.0, 3.0, 5.0].map(number), 3),
    ];
    for (gaps, mean, slopes, moved, sorted) in cases {
        let histogram = json!({ "field": "count", "interval": 1 });
        let sum = json!({ "sum": { "field": "price" } });
        let answers = aggregate(
            &cluster,
            "gaps",
            json!({ "match_all": {} }),
            json!({
                "steps": { "histogram": histogram, "aggs": {
                    "sum": sum,
                    "running": { "cumulative_sum": { "buckets_path": "sum" } },
                    "slope": { "derivative": { "buckets_path": "sum", "gap_policy": gaps } },
                    "moved": { "moving_fn": {
                        "buckets_path": "sum", "window": 2, "shift": 1, "gap_policy": gaps,
                        "script": "MovingFunctions.sum(values)",
                    } },
                } },
                "mean": { "avg_bucket": { "buckets_path": "steps>sum", "gap_policy": gaps } },
                "least": { "min_bucket": { "buckets_path": "steps>_count", "gap_policy": gaps } },
                "sorted": { "histogram": histogram, "aggs": {
                    "sum": sum, "order": { "bucket_sort": { "sort": [{ "sum": "desc" }], "gap_policy": gaps } },
                } },
            }),
        )
        .await;
        let steps = &answers["steps"]["buckets"];
        for (at, running) in [3.0, 3.0, 8.0].into_iter().enumerate() {
            assert_eq!(steps[at]["running"], number(running), "{gaps} {at}");
            assert_eq!(steps[at]["slope"], slopes[at], "{gaps} {at}");
            assert_eq!(steps[at]["moved"], moved[at], "{gaps} {at}");
        }
        assert_eq!(answers["mean"], number(mean), "{gaps}");
        // A count is never missing.
        assert_eq!(answers["least"], json!({ "value": 0.0, "keys": ["1.0"] }), "{gaps}");
        assert_eq!(answers["sorted"]["buckets"].as_array().unwrap().len(), sorted, "{gaps}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn profiles_tell_what_each_aggregation_did() {
    let cluster = TestCluster::new();
    cluster.create_index(config("measured")).await;
    let docs = [("a", 1), ("a", 12), ("b", 25)].map(|(tag, count)| json!({ "tag": tag, "count": count }));
    cluster.ingest_docs("measured", &docs).await.unwrap();
    let profile = async |query: Value, aggs: Value| {
        let body = json!({ "size": 0, "profile": true, "query": query, "aggs": aggs });
        let answer = cluster.search("measured", body).await.unwrap();
        answer.profile.unwrap()["shards"][0]["aggregations"].clone()
    };

    let steps = json!({
        "steps": { "histogram": { "field": "count", "interval": 10 }, "aggs": { "most": { "max": { "field": "count" } } } },
    });
    // The second time as well, though the answer could have been kept.
    for _ in 0..2 {
        let measured = profile(json!({ "match_all": {} }), steps.clone()).await;
        assert_eq!(measured[0]["type"], "NumericHistogramAggregator");
        assert_eq!(measured[0]["description"], "steps");
        assert_eq!(measured[0]["breakdown"]["collect_count"], 3);
        assert_eq!(measured[0]["debug"]["total_buckets"], 3);
        let most = &measured[0]["children"][0];
        assert_eq!((&most["type"], &most["description"]), (&json!("MaxAggregator"), &json!("most")));
        assert_eq!(most["breakdown"]["collect_count"], 3);
        assert!(measured[0]["time_in_nanos"].as_u64() >= most["time_in_nanos"].as_u64());
    }
    // Over everything the index knows the counts, over less it does not.
    let tags = json!({ "tags": { "terms": { "field": "tag" } } });
    let counted = profile(json!({ "match_all": {} }), tags.clone()).await;
    assert_eq!(counted[0]["breakdown"]["collect_count"], 0);
    let walked = profile(json!({ "range": { "count": { "gt": 5 } } }), tags).await;
    assert_eq!(walked[0]["breakdown"]["collect_count"], 2);

    // Measuring changes no answer, whether words are only counted, as in the
    // one split, or have to be compared with those of another.
    let distinct = json!({ "tags": { "cardinality": { "field": "tag" } } });
    for splits in 1..=2 {
        let mut body = json!({ "size": 0, "aggs": distinct });
        let plain = cluster.search("measured", body.clone()).await.unwrap().aggregations;
        body["profile"] = true.into();
        assert_eq!(cluster.search("measured", body).await.unwrap().aggregations, plain);
        let steps = &profile(json!({ "match_all": {} }), distinct.clone()).await[0]["breakdown"];
        assert_eq!(
            (&steps["initialize_count"], &steps["post_collection_count"]),
            (&json!(1), &json!(splits))
        );
        assert!(steps["initialize"].as_u64() > Some(0) && steps["post_collection"].as_u64() > Some(0));
        if splits == 1 {
            let docs = ["red red, blue", "red"].map(|note| json!({ "tag": "b", "note": note }));
            cluster.ingest_docs("measured", &docs).await.unwrap();
        }
    }
    let notes = json!({ "notes": { "significant_text": { "field": "note" } } });
    let read = profile(json!({ "exists": { "field": "note" } }), notes).await[0]["debug"].take();
    assert_eq!(read["collection_strategy"], "analyze note from _source");
    for (what, count) in [("extract", 2), ("collect_analyzed", 3)] {
        assert_eq!(read[format!("{what}_count")], count, "{read}");
        assert!(read[format!("{what}_ns")].as_u64() > Some(0), "{read}");
    }
    assert_eq!((&read["values_fetched"], &read["chars_fetched"]), (&json!(2), &json!(16)));
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_compute_with_the_answers_of_others() {
    let cluster = TestCluster::new();
    cluster.create_index(config("scripted")).await;
    let docs = [(0, 1.0, "a"), (0, 2.0, "a"), (2, 5.0, "a"), (3, 4.0, "b")]
        .map(|(count, price, tag)| json!({ "count": count, "price": price, "tag": tag, "flag": count > 1 }));
    cluster.ingest_docs("scripted", &docs).await.unwrap();
    let steps = async |name: &str, pipeline: Value| {
        let mut aggs =
            json!({ "sum": { "sum": { "field": "price" } }, "avg": { "avg": { "field": "price" } } });
        aggs[name] = pipeline;
        let steps = json!({ "histogram": { "field": "count", "interval": 1 }, "aggs": aggs });
        let body = json!({ "size": 0, "aggs": { "steps": steps } });
        cluster.search("scripted", body).await
    };
    let answers = async |pipeline: Value| {
        let found = steps("it", pipeline).await.unwrap().aggregations.unwrap();
        let of_bucket =
            |bucket: &Value| (bucket["key"].as_f64().unwrap() as i64, bucket["it"]["value"].clone());
        found["steps"]["buckets"].as_array().unwrap().iter().map(of_bucket).collect::<Vec<_>>()
    };
    let compute = |script: Value, gaps: &str| {
        let paths = json!({ "sum": "sum", "count": "_count" });
        json!({ "bucket_script": { "buckets_path": paths, "script": script, "gap_policy": gaps } })
    };

    // A script may count on its parameters, whatever the last run did to them.
    let script = json!({
        "source": "params.more += 1; params.sum / params.count + params.more", "params": { "more": 1 },
    });
    let expected = [(0, json!(3.5)), (1, Value::Null), (2, json!(7.0)), (3, json!(6.0))];
    assert_eq!(answers(compute(script, "skip")).await, expected);
    // What is inside of these it keeps, for all buckets there are.
    let script = json!({
        "source": "params.seen.all += params.count; params.seen.all", "params": { "seen": { "all": 0 } },
    });
    let expected = [(0, json!(2.0)), (1, Value::Null), (2, json!(3.0)), (3, json!(4.0))];
    assert_eq!(answers(compute(script, "skip")).await, expected);
    // Zeros take the place of what is not there, and null says nothing.
    let script = json!("params.count == 0 ? -1 : params.sum > 4 ? null : params.sum");
    let expected = [(0, json!(3.0)), (1, json!(-1.0)), (2, Value::Null), (3, json!(4.0))];
    assert_eq!(answers(compute(script, "insert_zeros")).await, expected);
    // Buckets are chosen with the gaps in them.
    let select =
        |script: &str| json!({ "bucket_selector": { "buckets_path": { "avg": "avg" }, "script": script } });
    let keys = async |script: &str| {
        answers(select(script)).await.into_iter().map(|(key, _)| key).collect::<Vec<_>>()
    };
    assert_eq!(keys("params.avg >= 4").await, [2, 3]);
    assert_eq!(keys("Double.isNaN(params.avg)").await, [1]);
    // Windows are of any length, down to none.
    let script = json!({ "source": "values.length * params.by", "params": { "by": 10 } });
    let moving = json!({ "moving_fn": { "buckets_path": "sum", "window": 2, "script": script } });
    let expected = [(0, json!(0.0)), (1, Value::Null), (2, json!(10.0)), (3, json!(20.0))];
    assert_eq!(answers(moving).await, expected);

    for script in ["params.sum +", "params.nothing.length()"] {
        let error = steps("it", compute(json!(script), "skip")).await.unwrap_err();
        let Error::Problem(problem) = error else { panic!("{error}") };
        assert_eq!((problem.status, problem.kind), (400, "search_phase_execution_exception"));
        assert_eq!(problem.cause.unwrap().kind, "script_exception", "{script}");
    }

    let script = "params._subset_freq * 1.0 / params._superset_size";
    let answer = aggregate(
        &cluster,
        "scripted",
        json!({ "term": { "flag": true } }),
        json!({ "tags": { "significant_terms": {
            "field": "tag", "min_doc_count": 1, "script_heuristic": { "script": script },
        } } }),
    )
    .await;
    let scores: Vec<_> = answer["tags"]["buckets"].as_array().unwrap().iter().map(|b| &b["score"]).collect();
    assert_eq!(scores, [0.25, 0.25]);
}

/// The answers are those of Elasticsearch 9.6, but for names with capitals:
/// it finds nothing under those.
#[tokio::test(flavor = "multi_thread")]
async fn pipelines_compute_with_the_only_document_of_top_hits() {
    let cluster = TestCluster::new();
    cluster.create_index(config("best")).await;
    // In two splits.
    for docs in [
        [json!({ "tag": "a", "count": 5, "Kept": 1.5 }), json!({ "tag": "b", "count": 6, "Kept": 4.5 })],
        [json!({ "tag": "a", "count": 7, "Kept": 2.5 }), json!({ "tag": "b", "count": 4, "note": "x" })],
    ] {
        cluster.ingest_docs("best", &docs).await.unwrap();
    }
    let search = async |top: Value, pipeline: Value, beside: Value| {
        let mut hits = json!({ "size": 1, "sort": [{ "count": "desc" }] });
        hits.as_object_mut().unwrap().extend(top.as_object().unwrap().clone());
        let mut inside = json!({ "h": { "top_hits": hits } });
        inside.as_object_mut().unwrap().extend(pipeline.as_object().unwrap().clone());
        let mut aggs = json!({ "g": { "terms": { "field": "tag" }, "aggs": inside } });
        aggs.as_object_mut().unwrap().extend(beside.as_object().unwrap().clone());
        let found = cluster.search("best", json!({ "size": 0, "aggs": aggs })).await?;
        Ok::<_, Error>(found.aggregations.unwrap())
    };
    let values = async |top: Value, path: &str| {
        let script = json!({ "bucket_script": { "buckets_path": { "n": path }, "script": "params.n" } });
        let found = search(top, json!({ "p": script }), json!({})).await?;
        let buckets = found["g"]["buckets"].as_array().unwrap();
        // The document is in the answer all the same.
        assert!(buckets.iter().all(|bucket| bucket["h"]["hits"]["hits"][0]["_id"].is_string()));
        Ok::<_, Error>(buckets.iter().map(|bucket| bucket["p"]["value"].clone()).collect::<Value>())
    };
    for (path, expected) in [
        ("h[_source.count]", json!([7.0, 6.0])),
        ("h[_source.Kept]", json!([2.5, 4.5])),
        ("h[_sort.count]", json!([7.0, 6.0])),
        ("h[_sort]", json!([7.0, 6.0])),
        ("h[_score]", json!([null, null])),
    ] {
        assert_eq!(values(json!({}), path).await.unwrap(), expected, "{path}");
    }
    assert_eq!(values(json!({ "track_scores": true }), "h[_score]").await.unwrap(), json!([1.0, 1.0]));
    let two = json!([{ "count": "asc" }, "tag"]);
    for (top, path, why) in [
        (json!({ "size": 2 }), "h[_source.count]", "size to 1"),
        (json!({ "_source": false }), "h[_source.count]", "path not supported for [h]: [_source.count]"),
        (json!({ "sort": two }), "h[_sort.count]", "requires a single sort value, got 2"),
        (json!({}), "h[_source.tag]", "got: [String] at aggregation [h]"),
        (json!({}), "h[_source.nothing]", "path not supported for [h]: [_source.nothing]"),
        (json!({}), "h", "got: [InternalTopHits] at aggregation [h]"),
        // It is in one of the two buckets only.
        (json!({ "sort": ["count"] }), "h[_source.note]", "path not supported for [h]: [_source.note]"),
    ] {
        let error = format!("{:?}", values(top, path).await.unwrap_err());
        assert!(error.contains(why), "{path}: {error}");
    }

    let path = json!({ "n": "h[_source.count]" });
    let select = json!({ "p": { "bucket_selector": { "buckets_path": path, "script": "params.n > 6" } } });
    let most = json!({ "m": { "max_bucket": { "buckets_path": "g>h[_source.Kept]" } } });
    let found = search(json!({}), select, most.clone()).await.unwrap();
    assert_eq!(found["g"]["buckets"].as_array().unwrap().len(), 1);
    assert_eq!(found["m"], json!({ "value": 2.5, "keys": ["a"] }));
    let sort = json!({ "p": { "bucket_sort": { "sort": [{ "h[_source.count]": "asc" }] } } });
    let found = search(json!({}), sort, most).await.unwrap();
    assert_eq!(found["g"]["buckets"][0]["key"], "b");
    assert_eq!(found["m"], json!({ "value": 4.5, "keys": ["b"] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelines_run_in_the_order_of_the_request() {
    let cluster = TestCluster::new();
    cluster.create_index(config("ordered")).await;
    let docs: Vec<Value> = [("d", 5), ("e", 4), ("a", 3), ("b", 2), ("c", 1)]
        .iter()
        .flat_map(|(tag, count)| (0..*count).map(move |n| json!({ "tag": tag, "count": n })))
        .collect();
    cluster.ingest_docs("ordered", &docs).await.unwrap();
    // The order is lost in a [`Value`], so these are written as text.
    let search = async |inside: &str| {
        let body =
            format!(r#"{{"size":0,"aggs":{{"g":{{"terms":{{"field":"tag"}},"aggs":{{{inside}}}}}}}}}"#);
        cluster.search("ordered", read(body.as_bytes()).unwrap()).await
    };
    let keys = async |inside: &str| -> String {
        let found = search(inside).await.unwrap().aggregations.unwrap();
        found["g"]["buckets"].as_array().unwrap().iter().map(|b| b["key"].as_str().unwrap()).collect()
    };
    let select = |name: &str, path: &str, test: &str| {
        format!(
            r#""{name}":{{"bucket_selector":{{"buckets_path":{{"n":"{path}"}},"script":"params.n {test}"}}}}"#
        )
    };
    let compute = |name: &str, path: &str| {
        format!(r#""{name}":{{"bucket_script":{{"buckets_path":{{"n":"{path}"}},"script":"params.n * 2"}}}}"#)
    };
    let first = |name: &str| format!(r#""{name}":{{"bucket_sort":{{"size":2}}}}"#);

    let small = |name: &str| select(name, "_count", "< 5");
    assert_eq!(keys(&format!("{},{}", small("z"), first("a"))).await, "ea");
    assert_eq!(keys(&format!("{},{}", first("z"), small("a"))).await, "e");
    // What another one needs comes just before that, and not any sooner.
    let (twice, chosen) = (compute("x", "_count"), select("s", "x", "< 10"));
    assert_eq!(keys(&format!("{chosen},{},{twice}", first("l"))).await, "ea");
    assert_eq!(keys(&format!("{},{chosen},{twice}", first("l"))).await, "e");
    // What is written first is sorted by first.
    let sum = r#""sum":{"sum":{"field":"count"}},"least":{"min":{"field":"count"}}"#;
    let sort = |by: &str| format!(r#"{sum},"p":{{"bucket_sort":{{"sort":{{{by}}}}}}}"#);
    assert_eq!(keys(&sort(r#""sum":"asc","least":"asc""#)).await, "cbaed");
    assert_eq!(keys(&sort(r#""least":"asc","_count":"desc""#)).await, "deabc");

    for (inside, met) in [
        (format!("{},{},{}", compute("p", "q"), compute("q", "r"), compute("r", "q")), "q"),
        (compute("p", "p"), "p"),
    ] {
        let error = search(&inside).await.unwrap_err().to_string();
        let expected = format!("Cyclical dependency found with pipeline aggregator [{met}]");
        assert!(error.contains(&expected), "{error}");
    }
    let error = search(r#""[order]":{"max":{"field":"count"}}"#).await.unwrap_err().to_string();
    assert!(error.contains("Invalid aggregation name [[order]]"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelines_compute_with_keys_that_are_numbers() {
    let cluster = TestCluster::new();
    cluster.create_index(config("keyed")).await;
    let docs = [(0, "a"), (1, "b"), (1, "c")]
        .map(|(count, tag)| json!({ "count": count, "tag": tag, "flag": count == 0, "day": "2024-05-01" }));
    cluster.ingest_docs("keyed", &docs).await.unwrap();
    let search = async |buckets: Value, pipeline: Value| {
        let mut buckets = buckets;
        buckets["aggs"] = json!({ "p": pipeline });
        let body = json!({ "size": 0, "aggs": { "g": buckets } });
        cluster.search("keyed", body).await.map(|found| found.aggregations.unwrap()["g"]["buckets"].clone())
    };
    let total = || json!({ "cumulative_sum": { "buckets_path": "_key" } });
    let numbers = json!({ "histogram": { "field": "count", "interval": 1 } });
    let answer = search(numbers.clone(), total()).await.unwrap();
    assert_eq!(answer[1]["p"]["value"], 1.0, "{answer}");

    let select = json!({ "bucket_selector": { "buckets_path": { "k": "_key" }, "script": "params.k > 0" } });
    let terms = |field: &str| json!({ "terms": { "field": field } });
    let days = json!({ "date_histogram": { "field": "day", "calendar_interval": "day" } });
    let pair = json!({ "multi_terms": { "terms": [{ "field": "tag" }, { "field": "count" }] } });
    let ranges = json!({ "range": { "field": "count", "ranges": [{ "to": 1 }] } });
    assert_eq!(search(terms("flag"), select.clone()).await.unwrap().as_array().unwrap().len(), 1);
    for (buckets, class) in
        [(terms("tag"), "String"), (ranges, "String"), (days, "ZonedDateTime"), (pair, "ArrayList")]
    {
        let Err(Error::Problem(problem)) = search(buckets, select.clone()).await else { panic!("{class}") };
        let cause = problem.cause.unwrap();
        assert_eq!((problem.status, cause.kind), (400, "illegal_argument_exception"));
        assert!(cause.reason.ends_with(&format!("got: [{class}] at aggregation [_key]")), "{}", cause.reason);
    }
    // Sorting takes any key.
    let last = json!({ "bucket_sort": { "sort": [{ "_key": "desc" }], "size": 1 } });
    assert_eq!(search(terms("tag"), last).await.unwrap()[0]["key"], "c");

    // Some take the policy in any case, others only as it is written.
    let gaps = |kind: &str, more: Value| {
        let mut pipeline = json!({ "gap_policy": "SKIP" });
        pipeline.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ kind: pipeline })
    };
    let script = |script: &str| json!({ "buckets_path": { "n": "_count" }, "script": script });
    let moving = json!({ "buckets_path": "_count", "window": 2, "script": "1" });
    for pipeline in [
        gaps("bucket_script", script("1")),
        gaps("bucket_sort", json!({ "size": 3 })),
        gaps("moving_fn", moving),
    ] {
        search(numbers.clone(), pipeline).await.unwrap();
    }
    for pipeline in
        [gaps("bucket_selector", script("true")), gaps("derivative", json!({ "buckets_path": "_count" }))]
    {
        let error = search(numbers.clone(), pipeline).await.unwrap_err().to_string();
        assert!(error.contains("Invalid gap policy: [SKIP]"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_measure_what_is_in_each_bucket() {
    let cluster = TestCluster::new();
    cluster.create_index(config("measured")).await;
    let docs: Vec<Value> = (0..600u32)
        .map(|n| json!({ "tag": format!("t{}", n * n % 23), "count": n * 7919 % 50, "price": n % 7, "note": "a" }))
        .collect();
    for some in docs.chunks(170) {
        cluster.ingest_docs("measured", some).await.unwrap();
    }
    let measure = |more: Value| {
        let mut scripts = json!({
            "init_script": "state.sum = 0L; state.seen = [:]",
            "map_script": "state.sum += doc.count.value * params.by; state.seen[doc.tag.value] = true",
            "combine_script": "return ['sum': state.sum, 'seen': state.seen.keySet()]",
            "reduce_script": "long sum = 0; def seen = new HashSet();
                for (state in states) { sum += state.sum; seen.addAll(state.seen) }
                return ['sum': sum, 'seen': seen.size()]",
            "params": { "by": 2 },
        });
        scripts.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({ "scripted_metric": scripts })
    };
    let subs = json!({
        "it": measure(json!({})),
        "sum": { "sum": { "field": "count" } }, "seen": { "cardinality": { "field": "tag" } },
    });
    let aggs = json!({
        "all": { "global": {}, "aggs": subs },
        "tags": { "terms": { "field": "tag", "size": 4, "min_doc_count": 0 }, "aggs": subs },
        "best": { "terms": { "field": "tag", "size": 3, "order": { "sum": "desc" } }, "aggs": subs },
        "steps": { "histogram": { "field": "count", "interval": 6 }, "aggs": subs },
        "ranges": { "range": { "field": "price", "ranges": [{ "to": 3 }, { "from": 2 }] }, "aggs": subs },
        "none": { "filter": { "term": { "tag": "nowhere" } }, "aggs": subs },
    });
    let answer = aggregate(&cluster, "measured", json!({ "range": { "price": { "gte": 2 } } }), aggs).await;
    let mut checked = 0;
    for (name, answer) in answer.as_object().unwrap() {
        let buckets = answer.get("buckets").and_then(Value::as_array);
        for bucket in buckets.map_or_else(|| vec![answer], |buckets| buckets.iter().collect()) {
            let sum = bucket["sum"]["value"].as_f64().unwrap() as i64;
            let expected = json!({ "value": { "sum": 2 * sum, "seen": bucket["seen"]["value"] } });
            assert_eq!(bucket["it"], expected, "{name}: {bucket}");
            checked += 1;
        }
    }
    assert!(checked > 15, "{checked}");

    // Scores are there for those who ask, and what never saw a document has
    // the state that it began with.
    let scored = measure(json!({
        "map_script": "state.sum += (long) (_score * 10)", "combine_script": "return state.sum",
        "reduce_script": "long all = 0; for (sum in states) { all += sum } return all",
    }));
    let query = json!({ "constant_score": { "filter": { "match_all": {} }, "boost": 0.5 } });
    let answer = aggregate(&cluster, "measured", query, json!({ "it": scored })).await;
    assert_eq!(answer["it"]["value"], 600 * 5);
    let begun = measure(json!({ "combine_script": "return 'new'", "reduce_script": "return states" }));
    let gaps = json!({ "field": "count", "interval": 10, "extended_bounds": { "min": 0, "max": 60 } });
    let aggs = json!({
        "it": begun, "gaps": { "histogram": gaps, "aggs": { "it": begun } },
        "tags": { "terms": { "field": "tag", "min_doc_count": 0, "size": 1 }, "aggs": { "it": begun } },
    });
    let answer = aggregate(&cluster, "measured", json!({ "term": { "tag": "nowhere" } }), aggs).await;
    assert_eq!(answer["it"]["value"], json!(["new"]));
    assert_eq!(answer["tags"]["buckets"][0]["it"]["value"], json!(["new"]));
    assert_eq!(answer["gaps"]["buckets"][6]["it"]["value"], json!([null]));

    let search = async |more: Value| {
        let body = json!({ "size": 0, "aggs": { "it": measure(more) } });
        cluster.search("measured", body).await
    };
    for (wrong, kind) in [
        (json!({ "reduce_script": "return states +" }), "script_exception"),
        (json!({ "map_script": "state.sum += doc.nothing.value" }), "script_exception"),
        (json!({ "combine_script": "state.me = state; return state" }), "illegal_argument_exception"),
        (json!({ "map_script": { "source": "1", "params": { "by": 1 } } }), "illegal_argument_exception"),
        (json!({ "map_script": "state.sum = new long[100000000].length" }), "script_exception"),
    ] {
        let Error::Problem(problem) = search(wrong.clone()).await.unwrap_err() else { panic!("{wrong}") };
        assert_eq!(problem.cause.unwrap().kind, kind, "{wrong}");
    }
}

/// A document that says it stands for three is in buckets as if it were
/// there three times. Hits and numbers have it once.
#[tokio::test(flavor = "multi_thread")]
async fn documents_can_stand_for_several() {
    let docs: Vec<(Value, usize)> = (0..600usize)
        .map(|n| {
            let mut doc = json!({
                "tag": format!("t{}", n % 7), "count": n % 23, "flag": n % 3 == 0, "ip": format!("10.0.{}.1", n % 5),
                "day": 1_600_000_000_000u64 + n as u64 * 7_000_000,
            });
            if n % 11 == 0 {
                doc["tag"] = json!(["t1", "t8"]);
            } else if n % 13 == 0 {
                doc.as_object_mut().unwrap().remove("tag");
            }
            // Only later documents say anything.
            (doc, if n < 200 { 1 } else { n % 4 + 1 })
        })
        .collect();
    let cluster = TestCluster::new();
    for name in ["counted", "repeated"] {
        cluster.create_index(config(name)).await;
        for some in docs.chunks(150) {
            let docs: Vec<Value> = some
                .iter()
                .flat_map(|(doc, times)| {
                    let mut counted = doc.clone();
                    match (name, times) {
                        (_, 1) => {}
                        ("counted", times) => counted["_doc_count"] = json!(times),
                        _ => return vec![doc.clone(); *times],
                    }
                    vec![counted]
                })
                .collect();
            cluster.ingest_docs(name, &docs).await.unwrap();
        }
    }
    let tags = json!({ "field": "tag", "size": 100 });
    let inner = json!({
        "tags": { "terms": tags }, "flags": { "filter": { "term": { "flag": true } } },
        "double": { "bucket_script": { "buckets_path": { "n": "_count" }, "script": "params.n * 2" } },
    });
    let aggs = json!({
        "tags": { "terms": { "field": "tag", "size": 3 } },
        "counts": { "terms": { "field": "count", "size": 50, "missing": 5, "order": { "flags": "asc" } }, "aggs": inner },
        "steps": { "histogram": { "field": "count", "interval": 4 }, "aggs": inner },
        "days": { "date_histogram": { "field": "day", "calendar_interval": "day" }, "aggs": inner },
        "ranges": { "range": { "field": "count", "ranges": [{ "to": 9 }, { "from": 3 }] }, "aggs": inner },
        "nets": { "ip_prefix": { "field": "ip", "prefix_length": 23 }, "aggs": inner },
        "filters": { "filters": { "filters": [{ "term": { "tag": "t3" } }], "other_bucket": true }, "aggs": inner },
        "cells": { "adjacency_matrix": { "filters": { "a": { "term": { "tag": "t1" } }, "b": { "term": { "tag": "t8" } } } } },
        "without": { "missing": { "field": "tag" }, "aggs": { "tags": { "terms": tags } } },
        "all": { "global": {}, "aggs": { "tags": { "terms": tags } } },
        "pairs": { "multi_terms": { "terms": [{ "field": "tag" }, { "field": "flag" }], "size": 100 }, "aggs": inner },
        "page": { "composite": { "size": 5, "sources": [{ "tag": { "terms": { "field": "tag" } } }] }, "aggs": inner },
        "rare": { "rare_terms": { "field": "tag", "max_doc_count": 90 }, "aggs": { "tags": { "terms": tags } } },
        "auto": { "auto_date_histogram": { "field": "day", "buckets": 9 }, "aggs": { "tags": { "terms": tags } } },
        "close": { "variable_width_histogram": { "field": "count", "buckets": 4 }, "aggs": inner },
    });
    for query in [json!({ "match_all": {} }), json!({ "range": { "count": { "gte": 7 } } })] {
        let counted = aggregate(&cluster, "counted", query.clone(), aggs.clone()).await;
        let repeated = aggregate(&cluster, "repeated", query.clone(), aggs.clone()).await;
        assert_same(&counted, &repeated, &query.to_string());
    }
    // The dictionary would have the answer to this, had each document one say.
    let alone = json!({ "tags": { "terms": { "field": "tag" } } });
    let all = json!({ "match_all": {} });
    let counted = aggregate(&cluster, "counted", all.clone(), alone.clone()).await;
    assert_same(&counted, &aggregate(&cluster, "repeated", all, alone).await, "alone");

    let body = json!({ "size": 1, "sort": { "day": "desc" }, "fields": ["_doc_count"], "aggs": {
        "days": { "value_count": { "field": "day" } }, "top": { "top_hits": { "size": 1 } },
        "some": { "sampler": { "shard_size": 1000 }, "aggs": { "all": { "filter": { "match_all": {} } } } },
        "notable": { "significant_terms": { "field": "tag", "percentage": {} } },
    } });
    let found = cluster.search("counted", body).await.unwrap();
    let (stood_for, aggs) = (docs.iter().map(|(_, times)| times).sum::<usize>(), found.aggregations.unwrap());
    assert_eq!((found.total, &found.hits[0].fields["_doc_count"]), (600, &json!([4])));
    assert_eq!((&aggs["days"]["value"], &aggs["top"]["hits"]["total"]["value"]), (&json!(600), &json!(600)));
    assert_eq!(
        (&aggs["some"]["doc_count"], &aggs["some"]["all"]["doc_count"]),
        (&json!(600), &json!(stood_for))
    );
    assert_eq!((&aggs["notable"]["doc_count"], &aggs["notable"]["bg_count"]), (&json!(600), &json!(600)));
}

#[tokio::test(flavor = "multi_thread")]
async fn bounds_and_pages_heed_offsets_and_segments_without_dates() {
    let cluster = TestCluster::new();
    cluster.create_index(config("dated")).await;
    let docs = [
        vec![
            json!({ "day": "2020-01-01T00:30:00Z", "count": 0 }),
            json!({ "day": "2020-01-03T12:00:00Z", "count": 7 }),
        ],
        vec![json!({ "count": 20 })],
        // As far apart as moments can be.
        vec![json!({ "exact": "2020-01-01", "note": "far", "day": 9_223_372_036_854_775_807_i64 })],
        vec![json!({ "note": "far", "day": -9_223_372_036_000_000_000_i64 })],
    ];
    for docs in docs {
        cluster.ingest_docs("dated", &docs).await.unwrap();
    }
    let near = json!({ "bool": { "must_not": { "exists": { "field": "note" } } } });
    let counts = async |query: &Value, agg: Value| {
        let found =
            aggregate(&cluster, "dated", query.clone(), json!({ "all": agg })).await["all"]["buckets"].take();
        let one = |bucket: &Value| (bucket["key"].clone(), bucket["doc_count"].as_u64().unwrap());
        found.as_array().unwrap().iter().map(one).collect::<Vec<_>>()
    };

    // The offset moves the buckets that are to be there, but not the limits
    // outside of which there are none.
    let day = |n: i64| json!((18_262 + n) * 86_400_000 + 3_600_000);
    let days = |bounds: &str, min: &str, max: &str| {
        let how = json!({ "field": "day", "calendar_interval": "day", "offset": "1h", bounds: { "min": min, "max": max } });
        json!({ "date_histogram": how })
    };
    let extended = counts(&near, days("extended_bounds", "2020-01-01", "2020-01-04T00:30:00Z")).await;
    let expected = [(-1, 1), (0, 0), (1, 0), (2, 1), (3, 0)].map(|(n, count)| (day(n), count));
    assert_eq!(extended, expected);
    assert_eq!(counts(&near, days("hard_bounds", "2020-01-01", "2020-01-04")).await, [(day(2), 1)]);
    let numbers = json!({ "field": "count", "interval": 5, "offset": 1, "min_doc_count": 1, "hard_bounds": { "min": -4, "max": 6 } });
    let numbers = counts(&near, json!({ "histogram": numbers })).await;
    assert_eq!(numbers, [(json!(-4.0), 1), (json!(6.0), 1)]);

    // Pages go on in segments that have no date at all.
    for (interval, after, left) in
        [("1d", 0, 2), ("1d", 1_577_836_800_000_i64, 1), ("1M", 0, 1), ("1y", 1_577_836_800_000, 0)]
    {
        let source = json!({ "date_histogram": { "field": "day", "calendar_interval": interval } });
        let page = json!({ "composite": { "sources": [{ "day": source }], "after": { "day": after } } });
        assert_eq!(counts(&near, page).await.len(), left, "{interval} after {after}");
    }

    let far = json!({ "match": { "note": "far" } });
    for how in [
        json!({ "calendar_interval": "1d" }),
        json!({ "calendar_interval": "1y" }),
        json!({ "fixed_interval": "1000d" }),
    ] {
        let mut histogram = json!({ "field": "day", "min_doc_count": 1 });
        histogram.as_object_mut().unwrap().extend(how.as_object().unwrap().clone());
        let found = counts(&far, json!({ "date_histogram": histogram })).await;
        assert_eq!(found.len(), 2, "{how}");
        assert!(found[0].0.as_i64() < Some(-9_000_000_000_000_000_000), "{how}");
        assert!(found[1].0.as_i64() > Some(9_000_000_000_000_000_000), "{how}");
    }
}

/// Lines of the documents of several splits and two indexes, against the
/// points put in order by hand.
#[tokio::test(flavor = "multi_thread")]
async fn points_make_lines() {
    let cluster = TestCluster::new();
    let fields = json!({
        "at": { "type": "geo_point" }, "n": { "type": "long" }, "way": { "type": "keyword" },
    });
    let mut documents: Vec<(i64, u32, [f64; 2])> = Vec::new();
    for (index, batches) in [("one", 3), ("two", 1)] {
        let config = json!({ "name": index, "format": 3, "mapping": { "properties": fields } });
        cluster.create_index(serde_json::from_value(config).unwrap()).await;
        for batch in 0..batches {
            let mut docs = Vec::new();
            for i in 0..60 {
                let number = documents.len() as i64 * 77 % 241 - 100;
                let place = [f64::from(i) + 0.125_403, f64::from(batch) - 0.5 + number as f64 / 1000.0];
                let way = i % 3;
                documents.push((number, way, place));
                docs.push(json!({ "at": place, "n": number, "way": way.to_string() }));
            }
            // Neither has a place on a line.
            docs.push(json!({ "n": 1, "way": "0" }));
            docs.push(json!({ "at": [1, 2], "way": "0" }));
            cluster.ingest_docs(index, &docs).await.unwrap();
        }
    }
    let rounded = |place: [f64; 2]| place.map(|degrees| (degrees * 1e6).round() / 1e6);
    for (order, size) in [("asc", 10_000), ("DESC", 7), ("asc", 1)] {
        let line = json!({ "geo_line": {
            "point": { "field": "at" }, "sort": { "field": "n" },
            "sort_order": order, "size": size, "include_sort": true,
        } });
        let ways =
            json!({ "terms": { "field": "way", "order": { "_key": "asc" } }, "aggs": { "line": line } });
        let answer =
            aggregate(&cluster, "one,two", json!({ "match_all": {} }), json!({ "ways": ways })).await;
        for (way, bucket) in answer["ways"]["buckets"].as_array().unwrap().iter().enumerate() {
            let mut wanted: Vec<_> = documents.iter().filter(|(_, of, _)| *of == way as u32).collect();
            wanted.sort_by_key(|(number, ..)| if order == "asc" { *number } else { -number });
            let complete = wanted.len() <= size;
            wanted.truncate(size);
            let line = &bucket["line"];
            let shown = &line["geometry"]["coordinates"];
            if size == 1 {
                assert_eq!(
                    (&line["geometry"]["type"], shown),
                    (&json!("Point"), &json!(rounded(wanted[0].2)))
                );
            } else {
                let places: Vec<_> = wanted.iter().map(|(.., place)| rounded(*place)).collect();
                assert_eq!((&line["geometry"]["type"], shown), (&json!("LineString"), &json!(places)));
            }
            let numbers: Vec<_> = wanted.iter().map(|(number, ..)| *number as f64).collect();
            assert_eq!(line["properties"], json!({ "complete": complete, "sort_values": numbers }));
            assert_eq!(line["type"], "Feature");
        }
    }

    let many = json!({ "at": [[1, 2], [3, 4]], "n": 1, "way": "9" });
    cluster.ingest_docs("two", &[many]).await.unwrap();
    let of = |options: Value| json!({ "size": 0, "aggs": { "line": { "geo_line": options } } });
    let (at, n) = (json!({ "field": "at" }), json!({ "field": "n" }));
    for (options, reason) in [
        (json!({ "point": at, "sort": n }), "Encountered more than one geo_point value"),
        (json!({ "point": at }), "Required one of fields [sort]"),
        (json!({ "sort": n }), "point"),
        (json!({ "point": at, "sort": n, "size": 10_001 }), "[size] of [geo_line]"),
        (json!({ "point": at, "sort": n, "size": 0 }), "[size] of [geo_line]"),
        (json!({ "point": at, "sort": n, "sort_order": "up" }), "[sort_order]"),
        (json!({ "point": n, "sort": n }), "geo_line"),
        (json!({ "point": at, "sort": { "field": "way" } }), "geo_line"),
        (json!({ "point": at, "sort": n, "simplify": true }), "simplify"),
    ] {
        let error = format!("{:?}", cluster.search("two", of(options.clone())).await.err());
        assert!(error.contains(reason) && error.contains("status: 400"), "{options}: {error}");
    }
}

/// Six documents in three splits, as (group, integer, long, short).
async fn numbered(cluster: &TestCluster) {
    let fields = json!({
        "g": { "type": "keyword" }, "i": { "type": "integer" }, "l": { "type": "long" }, "s": { "type": "short" },
    });
    let config = json!({ "name": "numbered", "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value(config).unwrap()).await;
    let docs = [
        json!({ "g": "x", "i": 1, "l": 1 }),
        json!({ "g": "y", "i": 2, "l": 1 }),
        json!({ "g": "x", "i": 3, "l": 70_000 }),
        json!({ "g": "y", "i": 4, "l": 5_000_000_000u64 }),
        json!({ "g": "x", "i": 5 }),
        json!({ "g": "y", "i": 6, "s": 1 }),
    ];
    for docs in docs.chunks(2) {
        cluster.ingest_docs("numbered", docs).await.unwrap();
    }
}

async fn fails(cluster: &TestCluster, index: &str, aggs: Value, reason: &str) {
    let error = cluster.search(index, json!({ "size": 0, "aggs": aggs })).await.err();
    let error = format!("{error:?}");
    assert!(error.contains(reason) && error.contains("status: 400"), "{aggs}: {error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn numbers_are_put_into_bitmaps() {
    let cluster = TestCluster::new();
    numbered(&cluster).await;
    let of = |options: Value| json!({ "b": { "roaring_bitmap": options } });
    let of_field = |field: &str| json!({ "field": field });
    let aggs = json!({
        "i": { "roaring_bitmap": of_field("i") },
        "l": { "roaring_bitmap": of_field("l") },
        "none": { "roaring_bitmap": of_field("nowhere") },
        "other": { "filter": { "term": { "i": 5 } }, "aggs": of(json!({ "field": "l", "missing": 7.9 })) },
        "x": { "filter": { "term": { "g": "x" } }, "aggs": of(of_field("i")) },
    });
    let answer = aggregate(&cluster, "numbered", json!({ "match_all": {} }), aggs).await;
    // One run of six, three numbers in three containers of two halves, and
    // three numbers in a list.
    assert_eq!(answer["i"]["value"], "OzAAAAEAAAUAAQABAAUA");
    let far = "AgAAAAAAAAAAAAAAOjAAAAIAAAAAAAAAAQAAABgAAAAaAAAAAQBwEQEAAAA6MAAAAQAAAAUqAAAQAAAAAPI=";
    assert_eq!(answer["l"]["value"], far);
    assert_eq!(answer["none"]["value"], Value::Null);
    // Just the seven.
    assert_eq!(answer["other"]["b"]["value"], "AQAAAAAAAAAAAAAAOjAAAAEAAAAAAAAAEAAAAAcA");
    assert_eq!(answer["x"]["b"]["value"], "OjAAAAEAAAAAAAIAEAAAAAEAAwAFAA==");

    cluster.ingest_docs("numbered", &[json!({ "l": -1, "g": "z" })]).await.unwrap();
    let terms = json!({ "g": { "terms": { "field": "g" }, "aggs": of(of_field("i")) } });
    for (aggs, reason) in [
        (terms, "cannot be nested inside an aggregation that collects more than a single bucket"),
        (of(of_field("l")), "only supports non-negative values, but field produced [-1]"),
        (of(of_field("s")), "is not supported on field [s] of type [short]"),
        (of(of_field("g")), "Field [g] of type [keyword] is not supported"),
        (of(json!({ "field": "i", "missing": 3_000_000_000u64 })), "out-of-range value [3000000000]"),
        (of(json!({ "script": "1" })), "Required one of fields [field]"),
    ] {
        fails(&cluster, "numbered", aggs, reason).await;
    }
}

/// Points of the documents of three splits, some of which have none and
/// some several, against what is counted by hand.
#[tokio::test(flavor = "multi_thread")]
async fn points_are_in_cells_and_at_distances() {
    let cluster = TestCluster::new();
    let fields = json!({ "at": { "type": "geo_point" }, "n": { "type": "long" } });
    let config = json!({ "name": "points", "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value(config).unwrap()).await;

    let mut seed = 11u64;
    let mut random = |below: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % below
    };
    let mut documents: Vec<Vec<Point>> = Vec::new();
    for _ in 0..3 {
        let mut batch = Vec::new();
        for n in 0..100 {
            let count = [0, 1, 1, 1, 3][random(5) as usize];
            // Many are close to each other.
            let point = |random: &mut dyn FnMut(u64) -> u64| {
                let spread = [180, 20][random(2) as usize];
                let (lat, lon) = (random(spread) as f64 - spread as f64 / 2.0, random(2 * spread) as f64);
                Point::of_held(Point::new(lat, lon - spread as f64).held())
            };
            let points: Vec<Point> = (0..count).map(|_| point(&mut random)).collect();
            let shown: Vec<Value> = points.iter().map(|point| json!([point.lon, point.lat])).collect();
            batch.push(json!({ "at": shown, "n": n }));
            documents.push(points);
        }
        cluster.ingest_docs("points", &batch).await.unwrap();
    }
    let all: Vec<Point> = documents.iter().flatten().copied().collect();

    let origin = Point::new(3.0, 4.0);
    let ranges = json!([{ "to": 900 }, { "from": 900, "to": 5000 }, { "from": 5000 }]);
    let aggs = json!({
        "tiles": {
            "geotile_grid": { "field": "at", "precision": 4 },
            "aggs": { "sum": { "sum": { "field": "n" } } },
        },
        "hashes": { "geohash_grid": { "field": "at", "precision": 2, "size": 5 } },
        "far": { "geo_distance": { "field": "at", "origin": "3,4", "unit": "km", "ranges": ranges } },
        "middle": { "geo_centroid": { "field": "at" } },
        "box": { "geo_bounds": { "field": "at", "wrap_longitude": false } },
    });
    let answer = aggregate(&cluster, "points", json!({ "match_all": {} }), aggs).await;

    // Documents by cell, with the sum of `n`.
    let mut tiles: BTreeMap<(u32, u32), (u64, f64)> = BTreeMap::new();
    let mut hashes: BTreeMap<String, u64> = BTreeMap::new();
    for (i, points) in documents.iter().enumerate() {
        for tile in points.iter().map(|point| tile_of(*point, 4)).collect::<BTreeSet<_>>() {
            let tile = tiles.entry(tile).or_default();
            *tile = (tile.0 + 1, tile.1 + (i % 100) as f64);
        }
        for hash in points.iter().map(|point| geohash(*point, 2)).collect::<BTreeSet<_>>() {
            *hashes.entry(hash).or_default() += 1;
        }
    }
    let buckets = |answer: &Value| answer["buckets"].as_array().unwrap().clone();
    let mut wanted: Vec<_> = tiles.iter().map(|(tile, held)| (*tile, *held)).collect();
    wanted.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(b.0.cmp(&a.0)));
    let wanted: Vec<Value> = wanted
        .iter()
        .map(|((x, y), (count, sum))| {
            json!({ "key": format!("4/{x}/{y}"), "doc_count": count, "sum": { "value": sum } })
        })
        .collect();
    assert_eq!(buckets(&answer["tiles"]), wanted);
    let mut wanted: Vec<_> = hashes.into_iter().collect();
    wanted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let wanted: Vec<Value> =
        wanted[..5].iter().map(|(key, count)| json!({ "key": key, "doc_count": count })).collect();
    assert_eq!(buckets(&answer["hashes"]), wanted);

    let ends = [(0.0, 900.0), (900.0, 5000.0), (5000.0, f64::INFINITY)];
    for (bucket, (from, to)) in buckets(&answer["far"]).iter().zip(ends) {
        let is_in = |point: &Point| {
            let far = haversine(origin.lat, origin.lon, point.lat, point.lon) / 1000.0;
            from <= far && far < to
        };
        let count = documents.iter().filter(|points| points.iter().any(is_in)).count();
        assert_eq!(bucket["doc_count"], count, "{bucket}");
    }

    let middle = &answer["middle"];
    assert_eq!(middle["count"], all.len());
    let close = |shown: &Value, number: f64| assert!((shown.as_f64().unwrap() - number).abs() < 1e-9);
    close(&middle["location"]["lat"], all.iter().map(|point| point.lat).sum::<f64>() / all.len() as f64);
    close(&middle["location"]["lon"], all.iter().map(|point| point.lon).sum::<f64>() / all.len() as f64);
    let (first, last) = (&answer["box"]["bounds"]["top_left"], &answer["box"]["bounds"]["bottom_right"]);
    close(&first["lat"], all.iter().map(|point| point.lat).fold(f64::MIN, f64::max));
    close(&first["lon"], all.iter().map(|point| point.lon).fold(f64::MAX, f64::min));
    close(&last["lat"], all.iter().map(|point| point.lat).fold(f64::MAX, f64::min));
    close(&last["lon"], all.iter().map(|point| point.lon).fold(f64::MIN, f64::max));

    // Page by page, either way round, and the documents without a point.
    for order in ["asc", "desc"] {
        let mut wanted: Vec<Value> =
            tiles.iter().map(|((x, y), (count, _))| json!([format!("4/{x}/{y}"), count])).collect();
        if order == "desc" {
            wanted.reverse();
        }
        let without = documents.iter().filter(|points| points.is_empty()).count();
        wanted.insert(if order == "asc" { 0 } else { wanted.len() }, json!([null, without]));
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let options = json!({ "field": "at", "precision": 4, "order": order, "missing_bucket": true });
            let mut page = json!({ "size": 7, "sources": [{ "tile": { "geotile_grid": options } }] });
            if let Some(after) = after {
                page["after"] = after;
            }
            let aggs = json!({ "pages": { "composite": page } });
            let answer = aggregate(&cluster, "points", json!({ "match_all": {} }), aggs).await;
            let page = &answer["pages"];
            seen.extend(
                buckets(page).iter().map(|bucket| json!([bucket["key"]["tile"], bucket["doc_count"]])),
            );
            match page.get("after_key") {
                Some(key) => after = Some(key.clone()),
                None => break,
            }
        }
        assert_eq!(seen, wanted, "{order}");
    }
}

/// Tiles in bounds, where one part of the index has nothing in them and there
/// are too many tiles for a number each.
#[tokio::test(flavor = "multi_thread")]
async fn pages_go_on_where_no_point_is_in_bounds() {
    let cluster = TestCluster::new();
    let fields = json!({ "p": { "type": "geo_point" }, "q": { "type": "geo_point" } });
    let config = json!({ "name": "places", "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value(config).unwrap()).await;
    for (p, q) in [([20, 20], [20, 20]), ([20, 20], [-20, 20]), ([29, 12], [11, 28])] {
        cluster.ingest_docs("places", &[json!({ "p": p, "q": q })]).await.unwrap();
    }
    let bounds = json!({ "top": 30, "left": 10, "bottom": 10, "right": 30 });
    let source = |field: &str, order: &str, missing: bool| {
        let options = json!({
            "field": field, "precision": 17, "bounds": bounds, "order": order, "missing_bucket": missing
        });
        json!({ field: { "geotile_grid": options } })
    };
    let (near, west, east) = ("17/72817/58101", "17/69540/54909", "17/76094/61134");
    let both = |p: &str, q: Value| json!([p, q]);
    for (order, missing, wanted) in [
        ("asc", false, vec![both(near, json!(near)), both(east, json!(west))]),
        ("desc", false, vec![both(east, json!(west)), both(near, json!(near))]),
        ("asc", true, vec![both(near, json!(null)), both(near, json!(near)), both(east, json!(west))]),
        ("desc", true, vec![both(east, json!(west)), both(near, json!(near)), both(near, json!(null))]),
    ] {
        let mut page =
            json!({ "size": 1, "sources": [source("p", order, missing), source("q", order, missing)] });
        let mut seen = Vec::new();
        loop {
            let aggs = json!({ "pages": { "composite": page } });
            let answer = aggregate(&cluster, "places", json!({ "match_all": {} }), aggs).await;
            let keys = answer["pages"]["buckets"].as_array().unwrap().iter().map(|bucket| &bucket["key"]);
            seen.extend(keys.map(|key| json!([key["p"], key["q"]])));
            match answer["pages"].get("after_key") {
                Some(key) => page["after"] = key.clone(),
                None => break,
            }
        }
        assert_eq!(seen, wanted, "{order} {missing}");
    }
}

/// Unsigned numbers have a format of their own, whatever is asked for. The
/// answers are those of Elasticsearch 9.6.
#[tokio::test(flavor = "multi_thread")]
async fn unsigned_numbers_take_no_format() {
    let cluster = TestCluster::new();
    let fields = json!({ "u": { "type": "unsigned_long" }, "k": { "type": "keyword" } });
    let config = json!({ "name": "u", "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value(config).unwrap()).await;
    let docs = [json!({ "u": 5, "k": "a" }), json!({ "u": u64::MAX, "k": "b" })];
    cluster.ingest_docs("u", &docs).await.unwrap();
    let ask = async |options: Value| {
        let given = |more: Value| {
            let mut all = options.as_object().unwrap().clone();
            all.extend(more.as_object().unwrap().clone());
            Value::Object(all)
        };
        let aggs = json!({
            "terms": { "terms": given(json!({})) },
            "computed": { "terms": given(json!({ "script": "_value" })) },
            "max": { "max": given(json!({})) },
            "stats": { "stats": given(json!({})) },
            "range": { "range": given(json!({ "ranges": [{ "to": 6 }] })) },
            "steps": { "histogram": given(json!({ "interval": 1e19 })) },
            "both": { "multi_terms": { "terms": [options, { "field": "k" }] } },
        });
        aggregate(&cluster, "u", json!({ "match_all": {} }), aggs).await
    };
    let plain = ask(json!({ "field": "u" })).await;
    assert_eq!(plain, ask(json!({ "field": "u", "format": "0.0" })).await);
    let most = 1.844_674_407_370_955_2e19;
    let bucket = |of: &str, at: usize| plain[of]["buckets"][at].clone();
    assert_eq!(bucket("terms", 1), json!({ "key": u64::MAX, "doc_count": 1 }));
    let computed = json!({ "key": most, "key_as_string": "1.8446744073709552E19", "doc_count": 1 });
    assert_eq!(bucket("computed", 1), computed);
    assert_eq!(plain["max"], json!({ "value": most, "value_as_string": "1.8446744073709552E19" }));
    assert_eq!(plain["stats"]["max_as_string"], json!(most));
    assert_eq!(bucket("range", 0), json!({ "key": "*-6.0", "to": 6.0, "to_as_string": 6.0, "doc_count": 1 }));
    assert_eq!(bucket("steps", 1)["key_as_string"], "1.0E19");
    assert_eq!(bucket("both", 1)["key"], json!([u64::MAX.to_string(), "b"]));
}

/// What cannot be computed is said to be no number.
#[tokio::test(flavor = "multi_thread")]
async fn one_document_varies_in_nothing() {
    let cluster = TestCluster::new();
    cluster.create_index(config("one")).await;
    cluster.ingest_docs("one", &[json!({ "count": 3 })]).await.unwrap();
    let aggs = json!({ "m": { "matrix_stats": { "fields": ["count"] } } });
    let answer = aggregate(&cluster, "one", json!({ "match_all": {} }), aggs).await;
    let wanted = json!({
        "name": "count", "count": 1, "mean": 3.0, "variance": "NaN", "skewness": "NaN", "kurtosis": "NaN",
        "covariance": { "count": "NaN" }, "correlation": { "count": 1.0 },
    });
    assert_eq!(answer["m"]["fields"][0], wanted);
}
