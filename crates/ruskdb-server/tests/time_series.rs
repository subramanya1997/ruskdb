//! Indexes for measurements over time, whose documents are known by their
//! dimensions and their time. The ids and answers are those of Elasticsearch
//! 9.6.

mod common;

use common::Api;
use serde_json::{Value, json};

/// Series, as ids and errors name them.
const A0: &str = "KKU0xKBqOG7-6rXkZB2jBDtcQrd9EY0DSz6k6qZZPMOEj6lfUJT4aeY";
const A1: &str = "KKU0xKBqOG7-6rXkZB2jBDutm41vEY0DS4PQNBbhxLJ91kBKqhtfs2M";
const B1: &str = "KKU0xKBqOG7-6rXkZB2jBDutm41v9Oz4EMdufv63LxJDiapTTQBu1XU";
const FIRST: &str = "KKU0xKBqOG7-6rXkZB2jBDtcQrd9EY0DSz6k6qZZPMOEj6lfUJT4aeZ___5zO4i6_3jXOJw";

fn settings() -> Value {
    json!({
        "mode": "time_series", "routing_path": "host",
        "time_series": { "start_time": "2024-01-01T00:00:00Z", "end_time": "2024-01-02T00:00:00Z" },
    })
}

fn document(host: &str, cpu: u8, time: &str, load: f64) -> Value {
    json!({ "@timestamp": format!("2024-01-01T{time}:00Z"), "host": host, "cpu": cpu, "load": load })
}

async fn filled() -> Api {
    let api = Api::new();
    let properties = json!({
        "host": { "type": "keyword", "time_series_dimension": true },
        "cpu": { "type": "integer", "time_series_dimension": true },
        "load": { "type": "double", "time_series_metric": "gauge" },
    });
    api.ok("PUT", "/m", json!({ "settings": settings(), "mappings": { "properties": properties } })).await;
    for (host, cpu, time, load) in
        [("a", 0, "10:00", 1.0), ("a", 0, "10:05", 2.0), ("b", 1, "10:00", 3.5), ("a", 1, "10:00", 4.0)]
    {
        api.ok("POST", "/m/_doc?refresh", document(host, cpu, time, load)).await;
    }
    api
}

/// Dimensions can be made by scripts, and then say as much about a document as
/// others. Nothing can take their place.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_make_dimensions() {
    let api = filled().await;
    let properties = json!({
        "host": { "type": "keyword", "time_series_dimension": true },
        "cpu": { "type": "long", "time_series_dimension": true, "script": "emit(params._source.core)" },
        "load": { "type": "double", "time_series_metric": "gauge" },
    });
    let mapping = json!({ "settings": settings(), "mappings": { "properties": properties } });
    api.ok("PUT", "/s", mapping.clone()).await;
    let document = json!({ "@timestamp": "2024-01-01T10:00:00Z", "host": "a", "core": 0 });
    let first = api.ok("POST", "/s/_doc?refresh", document.clone()).await;
    assert_eq!(first["_id"], FIRST);
    let mut other = document.clone();
    other["core"] = json!(1);
    assert_eq!(api.ok("POST", "/s/_doc?refresh", other).await["result"], "created");

    let hiding = async |name: &str| {
        let kind = json!({ "type": "keyword" });
        let search = json!({ "runtime_mappings": { name: kind } });
        let mapping = json!({ "runtime": { name: kind } });
        (
            refused(&api, "POST", "/s/_search", search).await.1,
            refused(&api, "PUT", "/s/_mapping", mapping).await.1,
        )
    };
    let shadow = |name, what| format!("Field [{name}] attempted to shadow a time_series_{what}");
    assert_eq!(hiding("cpu").await, (shadow("cpu", "dimension"), shadow("cpu", "dimension")));
    assert_eq!(hiding("load").await, (shadow("load", "metric"), shadow("load", "metric")));
    let of_path = "runtime fields may not match [routing_path] but [host] matched".to_string();
    assert_eq!(hiding("host").await, (of_path, shadow("host", "dimension")));

    let mut routed = mapping;
    routed["settings"]["routing_path"] = json!(["host", "cpu"]);
    let (_, reason) = refused(&api, "PUT", "/t", routed).await;
    assert!(reason.ends_with("without the [script] parameter. [cpu] has a [script] parameter."), "{reason}");
}

/// The status and the reason of an error.
async fn refused(api: &Api, method: &str, path: &str, body: Value) -> (u16, String) {
    let (status, answer) = api.call(method, path, body).await;
    let error = &answer["error"];
    let error = error["failed_shards"].get(0).map_or(error, |shard| &shard["reason"]);
    let reason = error["reason"].as_str().unwrap_or_else(|| panic!("{path}: {answer}"));
    (status, reason.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_known_by_their_dimensions_and_time() {
    let api = filled().await;
    let body = json!({
        "sort": ["_tsid", "@timestamp"], "docvalue_fields": ["_tsid", "_ts_routing_hash"], "_source": false,
    });
    let answer = api.ok("POST", "/m/_search", body).await;
    let hits = answer["hits"]["hits"].as_array().unwrap();
    let found: Vec<_> = hits
        .iter()
        .map(|hit| {
            let of = |field: &str| hit["fields"][field][0].as_str().unwrap();
            assert_eq!(hit["sort"][0], hit["fields"]["_tsid"][0]);
            (of("_tsid"), of("_ts_routing_hash"), hit["_id"].as_str().unwrap())
        })
        .collect();
    // As text. What the ids stand for has the two of them the other way round.
    let id = |series: &str, end: &str| format!("{}{end}", &series[..series.len() - 1]);
    let expected = [
        (A0, "nDjXeA", FIRST.to_string()),
        (A0, "nDjXeA", id(A0, "Z___5zO4QnH3jXOJw")),
        (B1, "LS8s0Q", id(B1, "V___5zO4i6_9EsLy0")),
        (A1, "nDjXeA", id(A1, "N___5zO4i6_3jXOJw")),
    ];
    assert_eq!(found, expected.each_ref().map(|(series, hash, id)| (*series, *hash, id.as_str())));

    let same = document("a", 0, "10:00", 9.0);
    let known = format!(
        "[{FIRST}][{A0}@2024-01-01T10:00:00.000Z]: version conflict, document already exists (current version [1])"
    );
    for path in ["/m/_doc", "/m/_doc?op_type=create"] {
        assert_eq!(refused(&api, "POST", path, same.clone()).await, (409, known.clone()), "{path}");
    }
    // With its id, a document takes the place of the one there is.
    let answer = api.ok("PUT", &format!("/m/_doc/{FIRST}"), same.clone()).await;
    assert_eq!((&answer["result"], &answer["_version"]), (&json!("updated"), &json!(2)));
    assert_eq!(api.get(&format!("/m/_doc/{FIRST}")).await["_source"], same);
    let answer = api.ok("DELETE", &format!("/m/_doc/{FIRST}"), Value::Null).await;
    assert_eq!(answer["result"], "deleted");
    assert_eq!(api.ok("POST", "/m/_doc", same).await["_id"], FIRST);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_makes_no_sense_for_series_is_refused() {
    let api = filled().await;
    let good = document("a", 0, "10:00", 1.0);
    let without = |field: &str| {
        let mut document = good.clone();
        document.as_object_mut().unwrap().remove(field);
        document
    };
    let at = |time: &str| {
        let mut document = good.clone();
        document["@timestamp"] = time.into();
        document
    };
    let mode = |what: &str| format!("{what} the destination index [m] is in time_series mode");
    let not_routed = mode("specifying routing is not supported because");
    let not_searched = mode("searching with a specified routing is not supported because");
    for (method, path, body, status, reason) in [
        ("POST", "/m/_doc?routing=x", good.clone(), 400, not_routed),
        ("POST", "/m/_search?routing=x", json!({}), 400, not_searched.clone()),
        ("POST", "/m/_delete_by_query?routing=x", json!({ "query": { "match_all": {} } }), 400, not_searched),
        (
            "POST",
            "/m/_doc",
            without("host"),
            400,
            "Error extracting routing: source didn't contain any routing fields".into(),
        ),
        ("GET", "/m/_doc/abc", Value::Null, 404, "invalid id [abc] for index [m] in time_series mode".into()),
        ("POST", "/m/_update/abc", json!({ "doc": {} }), 400, mode("update is not supported because")),
        (
            "PUT",
            "/m/_settings",
            json!({ "index.time_series.end_time": "2024-01-01T12:00:00Z" }),
            400,
            "index.time_series.end_time must be larger than current value [1704153600000] but was \
             [2024-01-01T12:00:00Z]"
                .into(),
        ),
        (
            "PUT",
            "/m/_mapping",
            json!({ "properties": { "host": { "type": "keyword" } } }),
            400,
            "Mapper for [host] conflicts with existing mapper:\n\tCannot update parameter [time_series_dimension] \
             from [true] to [false]"
                .into(),
        ),
        (
            "PUT",
            "/m/_mapping",
            json!({ "properties": { "load": { "type": "double" } } }),
            400,
            "Mapper for [load] conflicts with existing mapper:\n\tCannot update parameter [time_series_metric] \
             from [gauge] to [null]"
                .into(),
        ),
        (
            "POST",
            "/m/_search",
            json!({ "query": { "term": { "_tsid": "x" } } }),
            400,
            "failed to create query: [_tsid] is not searchable".into(),
        ),
    ] {
        assert_eq!(refused(&api, method, path, body).await, (status, reason), "{method} {path}");
    }
    for (document, id, why) in [
        (without("@timestamp"), "", "data stream timestamp field [@timestamp] is missing".to_string()),
        (
            at("2024-01-02T00:00:00Z"),
            "",
            "time series index @timestamp value [2024-01-02T00:00:00Z] must be smaller than 2024-01-02T00:00:00Z"
                .into(),
        ),
        (
            at("2023-12-31T23:59:59.999Z"),
            "",
            "time series index @timestamp value [2023-12-31T23:59:59.999Z] must be larger than \
             2024-01-01T00:00:00Z"
                .into(),
        ),
        (
            good.clone(),
            "/abc",
            format!(
                "_id must be unset or set to [{FIRST}] but was [abc] because [m] is in time_series mode"
            ),
        ),
    ] {
        let (status, reason) = refused(&api, "POST", &format!("/m/_doc{id}"), document).await;
        assert_eq!(status, 400, "{reason}");
        assert!(reason.ends_with(&why), "{reason}");
    }
    // Later times are taken once the index is said to have them.
    api.ok("PUT", "/m/_settings", json!({ "index.time_series.end_time": "2024-01-03T00:00:00Z" })).await;
    api.ok("POST", "/m/_doc", at("2024-01-02T00:00:00Z")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn series_are_put_into_buckets() {
    let api = filled().await;
    let ask = async |aggs: Value| {
        api.ok("POST", "/m/_search", json!({ "size": 0, "aggs": aggs })).await["aggregations"].take()
    };
    let loads = json!({ "load": { "max": { "field": "load" } } });
    let answer = ask(json!({ "s": { "time_series": {}, "aggs": loads } })).await;
    let bucket = |host: &str, cpu: u8, count: u8, load: f64| json!({ "key": { "host": host, "cpu": cpu }, "doc_count": count, "load": { "value": load } });
    let all = json!({
        "{cpu=0, host=a}": bucket("a", 0, 2, 2.0), "{cpu=1, host=a}": bucket("a", 1, 1, 4.0),
        "{cpu=1, host=b}": bucket("b", 1, 1, 3.5),
    });
    assert_eq!(answer["s"]["buckets"], all);

    // The first two by their ids, inside of others.
    let few = json!({ "time_series": { "keyed": false, "size": 2 } });
    let hours =
        json!({ "date_histogram": { "field": "@timestamp", "fixed_interval": "5m" }, "aggs": { "s": few } });
    let answer = ask(json!({ "h": hours, "n": { "cardinality": { "field": "_tsid" } } })).await;
    let keys = |bucket: usize| {
        let series = answer["h"]["buckets"][bucket]["s"]["buckets"].as_array().unwrap();
        series.iter().map(|bucket| bucket["key"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(keys(0), [json!({ "host": "a", "cpu": 0 }), json!({ "host": "a", "cpu": 1 })]);
    assert_eq!(keys(1), [json!({ "host": "a", "cpu": 0 })]);
    assert_eq!(answer["n"]["value"], 3);

    // Other indexes have none.
    api.ok("PUT", "/plain/_doc/1?refresh", document("a", 0, "10:00", 1.0)).await;
    let answer = api
        .ok(
            "POST",
            "/plain,m/_search",
            json!({ "size": 0, "aggs": { "s": { "time_series": {}, "aggs": loads } } }),
        )
        .await;
    assert_eq!(answer["hits"]["total"]["value"], 5);
    assert_eq!(answer["aggregations"]["s"]["buckets"], all);

    let series = json!({ "s": { "time_series": {} } });
    for (kind, options, name) in [
        ("rare_terms", json!({ "field": "host" }), "x"),
        ("composite", json!({ "sources": [{ "h": { "terms": { "field": "host" } } }] }), "composite"),
    ] {
        for aggs in [
            json!({ "x": { kind: options, "aggs": series } }),
            json!({ "s": { "time_series": {}, "aggs": { "x": { kind: options } } } }),
        ] {
            let (status, reason) =
                refused(&api, "POST", "/m/_search", json!({ "size": 0, "aggs": aggs })).await;
            let why = format!("[{name}] aggregation is incompatible with time series execution mode");
            assert_eq!((status, reason), (400, why));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_get_the_ids_they_have_elsewhere() {
    let api = filled().await;
    let dimension = json!({ "type": "keyword", "time_series_dimension": true });
    let properties = json!({ "host": dimension, "note": dimension });
    let body = json!({ "settings": settings(), "mappings": { "properties": properties } });
    api.ok("PUT", "/n", body).await;
    let copy = json!({
        "source": { "index": "m" }, "dest": { "index": "n" }, "script": { "source": "ctx._source.note = 'n'" },
    });
    // Two become the same, as the processor is no dimension any more.
    let answer = api.ok("POST", "/_reindex?refresh", copy).await;
    assert_eq!((&answer["created"], &answer["updated"]), (&json!(3), &json!(1)), "{answer}");
    let answer = api.ok("POST", "/n/_search", json!({ "sort": ["_tsid", "@timestamp"] })).await;
    let hits = answer["hits"]["hits"].as_array().unwrap();
    let ids: Vec<_> = hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        [
            "KCF5Oye4t7bT-WSoTzVignIRjQNLBDzQsnRwR3wPss7VdSiVv0OPC39___5zO4i6_3jXOJw",
            "KCF5Oye4t7bT-WSoTzVignIRjQNLBDzQsnRwR3wPss7VdSiVv0OPC39___5zO4QnH3jXOJw",
            "KCF5Oye4t7bT-WSoTzVignL07PgQBDzQstuet0jgtWNIwLrOz9DX9n9___5zO4i6_9EsLy0",
        ]
    );

    // What was changed where it is keeps its id.
    let change = json!({ "script": { "source": "ctx._source.load = 0" } });
    let answer = api.ok("POST", "/m/_update_by_query?refresh", change).await;
    assert_eq!((&answer["updated"], &answer["failures"]), (&json!(4), &json!([])));
    assert_eq!(api.get(&format!("/m/_doc/{FIRST}")).await["_source"]["load"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_of_a_stream_go_where_their_time_is() {
    let api = Api::new();
    let template = |settings: Value| {
        let host = json!({ "type": "keyword", "time_series_dimension": true });
        json!({
            "index_patterns": ["s*"], "data_stream": {},
            "template": { "settings": settings, "mappings": { "properties": { "host": host } } },
        })
    };
    let path = "/_index_template/s";
    let without = json!({ "index_patterns": ["s*"], "data_stream": {}, "template": { "settings": { "mode": "time_series" } } });
    let (status, answer) = api.call("PUT", path, without).await;
    assert_eq!(status, 400);
    assert!(answer.to_string().contains("requires a non-empty [index.routing_path]"), "{answer}");

    // What the template leaves open is decided for it.
    api.ok("PUT", path, template(json!({ "mode": "time_series", "look_ahead_time": "1h" }))).await;
    api.ok("PUT", "/_data_stream/s", Value::Null).await;
    let stream = async || api.get("/_data_stream/s").await["data_streams"][0].take();
    let first = stream().await;
    assert_eq!(
        (&first["index_mode"], &first["indices"][0]["index_mode"]),
        (&json!("time_series"), &json!("time_series"))
    );
    let name = |stream: &Value, at: usize| stream["indices"][at]["index_name"].as_str().unwrap().to_string();
    let old = name(&first, 0);
    let settings = api.get(&format!("/{old}/_settings")).await;
    assert_eq!(settings[&old]["settings"]["index"]["routing_path"], json!(["host"]));

    let minute = 60_000;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let write = async |minutes: i64| {
        let document = json!({ "@timestamp": now + minutes * minute, "host": "a" });
        api.call("POST", "/s/_doc?refresh", document).await
    };
    for (minutes, fits) in [(0, true), (-119, true), (58, true), (-121, false), (62, false)] {
        let (status, answer) = write(minutes).await;
        assert_eq!(status, if fits { 201 } else { 400 }, "{minutes}: {answer}");
        if !fits {
            assert_eq!(answer["error"]["type"], "timestamp_error");
        }
    }
    let range = |stream: &Value| stream["time_series"]["temporal_ranges"].clone();
    assert_eq!(range(&stream().await), range(&first));

    // The end moves with the time, here because more is allowed from now on.
    api.ok("PUT", &format!("/{old}/_settings"), json!({ "look_ahead_time": "3h" })).await;
    assert_eq!(write(62).await.0, 201);
    let moved = stream().await;
    assert_eq!(range(&moved)[0]["start"], range(&first)[0]["start"]);
    assert!(range(&moved)[0]["end"].as_str() > range(&first)[0]["end"].as_str());

    // The next index begins where the last ends, and each takes its own.
    api.ok("POST", "/s/_rollover", Value::Null).await;
    let both = stream().await;
    assert_eq!(range(&both).as_array().unwrap().len(), 1);
    assert_eq!(range(&both)[0]["start"], range(&first)[0]["start"]);
    let new = name(&both, 1);
    let line = |minutes: i64| {
        format!("{{\"create\":{{}}}}\n{}\n", json!({ "@timestamp": now + minutes * minute, "host": "b" }))
    };
    let lines: String = [1, 200, 2, -500, 210].map(line).concat();
    let answer: Value = serde_json::from_str(&api.text("POST", "/s/_bulk?refresh", lines).await.1).unwrap();
    let items = answer["items"].as_array().unwrap();
    let went: Vec<&str> = items.iter().map(|item| item["create"]["_index"].as_str().unwrap()).collect();
    assert_eq!(went, [&*old, &new, &old, "s", &new], "{answer}");
    let found = api.get("/s/_count").await;
    assert_eq!(found["count"], 8);

    // Two indexes for the same time would hold some documents twice.
    let fixed = json!({ "start_time": "2024-01-01T00:00:00Z", "end_time": "2024-01-02T00:00:00Z" });
    api.ok("PUT", path, template(json!({ "mode": "time_series", "time_series": fixed }))).await;
    api.ok("POST", "/s/_rollover", Value::Null).await;
    let (status, reason) = refused(&api, "POST", "/s/_rollover", Value::Null).await;
    assert_eq!(status, 400);
    assert!(reason.contains("is overlapping with backing index"), "{reason}");
}

/// A series knows the order of its points, and a line that is too long keeps
/// its shape and not its beginning.
#[tokio::test(flavor = "multi_thread")]
async fn series_make_lines() {
    let api = Api::new();
    let properties = json!({
        "host": { "type": "keyword", "time_series_dimension": true },
        "at": { "type": "geo_point" }, "load": { "type": "double" },
    });
    api.ok("PUT", "/m", json!({ "settings": settings(), "mappings": { "properties": properties } })).await;
    // Along the equator, and one of them to the north after a while.
    for minute in 0..20 {
        for host in ["a", "b"] {
            let (north, east) = if host == "a" { ((minute - 5).max(0), minute.min(5)) } else { (0, minute) };
            let time = format!("2024-01-01T10:{minute:02}:00Z");
            let document = json!({ "@timestamp": time, "host": host, "at": [east, north], "load": 1 });
            api.ok("POST", "/m/_doc?refresh", document).await;
        }
    }
    let ask = |options: Value| {
        let mut line = json!({ "point": { "field": "at" } });
        line.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "size": 0, "aggs": { "of": { "time_series": {}, "aggs": { "line": { "geo_line": line } } } } })
    };
    let lines = async |options: Value| {
        let answer = api.ok("POST", "/m/_search", ask(options)).await;
        let buckets = answer["aggregations"]["of"]["buckets"].as_object().unwrap().clone();
        ["a", "b"].map(|host| buckets[&format!("{{host={host}}}")]["line"].clone())
    };
    let [a, b] = lines(json!({})).await;
    assert_eq!(a["geometry"]["coordinates"].as_array().unwrap().len(), 20);
    assert_eq!(
        (&a["geometry"]["coordinates"][8], &b["geometry"]["coordinates"][8]),
        (&json!([5.0, 3.0]), &json!([8.0, 0.0]))
    );
    assert_eq!(a["properties"], json!({ "complete": true }));

    let [a, b] = lines(json!({ "size": 3, "sort_order": "desc", "sort": { "field": "@timestamp" } })).await;
    assert_eq!(a["geometry"]["coordinates"], json!([[5.0, 14.0], [5.0, 0.0], [0.0, 0.0]]));
    assert_eq!(b["geometry"]["coordinates"].as_array().unwrap().len(), 3);
    assert_eq!(a["properties"], json!({ "complete": false }));

    let (_, reason) = refused(&api, "POST", "/m/_search", ask(json!({ "sort": { "field": "load" } }))).await;
    assert!(reason.contains("cannot be sorted by [load]"), "{reason}");
}
