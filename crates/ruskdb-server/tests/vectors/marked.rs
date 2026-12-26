//! Sources that are stored without the text of their vectors, next to those
//! of an index that knows nothing of vectors. Nobody may see a difference.

use std::sync::Mutex;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::Api;

/// The fields of vectors as vectors, or as something nobody looks at.
fn index(has_vectors: bool, settings: &Value, source: &Value) -> Value {
    let with = |mut field: Value, options: Value| {
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        field
    };
    let vector = |options: Value| match has_vectors {
        true => with(json!({ "type": "dense_vector" }), options),
        false => json!({ "type": "object", "enabled": false }),
    };
    // Those whose text other fields take have to be words at least.
    let shared = |to: Value| match has_vectors {
        true => with(json!({ "type": "dense_vector", "dims": 2 }), to),
        false => with(json!({ "type": "keyword" }), to),
    };
    json!({ "settings": settings, "mappings": { "_source": source, "dynamic": false, "properties": {
        "off": { "type": "object", "enabled": false },
        "c": shared(json!({ "copy_to": "seen" })),
        "s": shared(json!({ "fields": { "x": { "type": "text" } } })),
        "seen": { "type": "text" },
        "k": { "type": "integer" },
        "t": { "type": "text" },
        "v": vector(json!({ "dims": 3, "similarity": "l2_norm" })),
        "o": { "properties": { "w": vector(json!({ "dims": 2 })), "b": vector(json!({
            "dims": 2, "element_type": "byte" })) } },
        "bits": vector(json!({ "dims": 16, "element_type": "bit" })),
        "half": vector(json!({ "dims": 2, "element_type": "bfloat16" })),
        "n": { "type": "nested", "properties": {
            "t": { "type": "keyword" },
            "c": vector(json!({ "dims": 2 })),
            "m": { "type": "nested", "properties": {
                "k": { "type": "integer" }, "d": vector(json!({ "dims": 1, "similarity": "l2_norm" })) } },
        } },
    } } })
}

/// No object has only vectors: what is left of one without them depends on
/// whether its index knows of vectors.
const DOCUMENTS: &[&str] = &[
    // As usual libraries write them.
    r#"{"k":0,"t":"red fox","v":[0.10000000149011612,9.999999747378752e-06,-1.0],"o":{"w":[0.1,0.25],"b":[1,-2]},"n":[{"t":"a","c":[0.5,0.25]},{"t":"b"},{"t":"c","c":[1.5,0.1]}],"left":"out"}"#,
    r#"{"k":1,"v":[0.10000000149011612, 0.5, 1e-07],"t":"red hen","o.w":[1.5E-4,0.5],"n":{"c":[0.1, 0.2],"m":[{"k":1,"d":[0.5]},{"k":2},{"d":[7.5]}]}}"#,
    r#"{"k":2,"v":[0.000095,0.5,1e-9],"half":[0.5,0.25],"bits":[-1,16],"off":{"v":[0.5]},"n":[{"m":{"d":[1.25],"k":7}},{"c":[3.5,4.5],"m":[{"d":[2.5],"k":3}]}],"x":{"v":[0.5,0.5,0.5]}}"#,
];

/// As nobody writes them, or as somebody does by hand.
const ODD: &[&str] = &[
    r#" { "k" : 3 , "t":"blue fox", "v" : [ 0.10, 1e-1, 1 ] ,"o" : { "w":[1.0,2.50], "b":[1.0,2] },
        "n":[{"c":[0.5,0.250]},{"c":[0.5,0.25],"t":"x"}, {"c":null}] } "#,
    r#"{"k":4,"\u0076":[1,0,-7],"o":[{"w":null},{"w":[0,1]}],"bits":[-1, 16],"n":[],"half":[0.1,0.2]}"#,
    r#"{"k":5,"v":"PczMzT8AAAA/gAAA","o":{"w":"PwAAAD+AAAA=","b":"01fe"},"half":[1,2],"bits":"ff10","c":"PwAAAD+AAAA=","s":"PwAAAD+AAAA=","n":{"t":["a","c"]}}"#,
    r#"{"k":6,"v":[0.1234567891234,1e-1,-0.0],"n":[{"c":[-0.0,0.5]},{"m":[{"d":[0.10]},{"d":[0.1]}]}]}"#,
    r#"{"k":7,"v":null,"n":null}"#,
    r#"{"k":8}"#,
];

struct Twins<'a> {
    api: &'a Api,
    /// What requests say to get the vectors.
    asking: &'a str,
    differences: Mutex<Vec<String>>,
}

/// An answer without what depends on the time and the size of files.
fn comparable(answer: &str) -> String {
    let (answer, end) = answer.find(",\"_ruskdb\":").map_or((answer, ""), |end| (&answer[..end], "}"));
    let Some((start, rest)) = answer.split_once("\"took\":") else { return format!("{answer}{end}") };
    format!("{start}\"took\":0{}{end}", rest.trim_start_matches(|digit: char| digit.is_ascii_digit()))
}

impl Twins<'_> {
    /// The answers of both to the same request, which has `@` for the index.
    async fn both(&self, method: &str, path: &str, body: &str) -> [String; 2] {
        let mut answers = [String::new(), String::new()];
        for (answer, name) in answers.iter_mut().zip(["one", "two"]) {
            let (path, body) = (path.replace('@', name), body.replace('@', name));
            let request =
                Request::builder().method(method).uri(&path).body(Body::from(body.clone())).unwrap();
            let response = self.api.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            if !status.is_success() {
                let what = format!("{method} {path} {body}: {status} {text}");
                self.differences.lock().unwrap().push(what);
            }
            *answer = comparable(&text.replace(name, "@"));
        }
        answers
    }

    async fn same(&self, method: &str, path: &str, body: Value) -> String {
        let body = if body.is_null() { String::new() } else { body.to_string() };
        let [one, two] = self.both(method, path, &body).await;
        let same = one.bytes().zip(two.bytes()).take_while(|(one, two)| one == two).count();
        if one != two {
            let around =
                |text: &str| -> String { text.chars().skip(same.saturating_sub(80)).take(200).collect() };
            let what = format!(
                "{method} {path} {body}
  one: {}
  two: {}",
                around(&one),
                around(&two)
            );
            self.differences.lock().unwrap().push(what);
        }
        one
    }

    /// Reads all there is in every way.
    async fn compare(&self, index: &str) -> String {
        let asking = self.asking;
        let all =
            self.same("POST", &format!("/{index}/_search?size=50&{asking}"), json!({ "sort": "k" })).await;
        let hits: Value = serde_json::from_str(&all).unwrap();
        let hits = hits["hits"]["hits"].as_array().unwrap();
        let ids: Vec<&str> = hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect();
        for id in &ids {
            for path in ["_doc", "_source"] {
                self.same("GET", &format!("/{index}/{path}/{id}?{asking}"), Value::Null).await;
            }
            for some in
                ["_source_includes=o*,n.c", "_source_excludes=v,n.m.d,half", "_source=n.t", "_source=v"]
            {
                self.same("GET", &format!("/{index}/_doc/{id}?{some}&{asking}"), Value::Null).await;
            }
        }
        self.same("POST", &format!("/{index}/_mget?{asking}"), json!({ "ids": ids })).await;
        let list = |field: &str| {
            format!(
                "def v = params._source.{field}; if (v instanceof List) {{ for (def x : v) {{ emit(x.doubleValue()) }} }}"
            )
        };
        let nested = |query: Value, shown: Value| json!({ "query": { "nested": { "path": "n", "query": query, "inner_hits": shown } } });
        let whole = json!({ "size": 9, "_source": { "exclude_vectors": false } });
        let within =
            json!({ "nested": { "path": "n.m", "query": { "match_all": {} }, "inner_hits": whole } });
        for mut search in [
            json!({ "_source": ["v", "n.t"] }),
            json!({ "_source": { "excludes": ["n.c", "v"] } }),
            json!({ "_source": "o.w" }),
            json!({ "_source": false, "fields": ["t", "k", "n.t"] }),
            json!({ "query": { "match": { "t": "red" } }, "highlight": { "fields": { "t": {} } } }),
            json!({ "_source": false, "fields": ["seen", "s.x"] }),
            json!({ "_source": false, "query": { "multi_match": { "query": "PwAAAD", "fields": ["seen", "s.x"] } },
                "highlight": { "fields": { "seen": {}, "s.x": {} } } }),
            json!({ "script_fields": {
                "s": { "script": "params._source.v" }, "all": { "script": "params._source.toString()" } } }),
            json!({ "fields": ["r"], "aggs": { "r": { "stats": { "field": "r" } } }, "runtime_mappings": {
                "r": { "type": "double", "script": list("v") } } }),
            // Fields of this request in the place of those of the index.
            json!({ "_source": false, "fields": ["v", "o.w"], "aggs": { "v": { "terms": { "field": "v" } } },
                "runtime_mappings": { "v": { "type": "keyword" }, "o.w": { "type": "double" } } }),
            json!({ "aggs": { "k": { "terms": { "field": "k" }, "aggs": {
                "top": { "top_hits": { "_source": ["v", "n"] } } } } } }),
            json!({ "query": { "match": { "t": "red" } }, "aggs": { "words": { "significant_text": {
                "field": "t", "min_doc_count": 1, "source_fields": ["t", "o.w", "v"] } } } }),
            nested(json!({ "match_all": {} }), whole.clone()),
            nested(json!({ "match_all": {} }), json!({ "_source": ["n.c"], "size": 9 })),
            nested(json!({ "term": { "n.t": "a" } }), json!({ "_source": { "excludes": "n.c" } })),
            nested(
                json!({ "match_all": {} }),
                json!({ "script_fields": {
                "s": { "script": "params._source.toString()" } } }),
            ),
            nested(within.clone(), whole),
            nested(within, json!({ "_source": false, "fields": ["n.t"] })),
        ] {
            search["sort"] = json!("k");
            self.same("POST", &format!("/{index}/_search?{asking}"), search).await;
        }
        all
    }
}

async fn number_of_bytes(api: &Api, index: &str) -> u64 {
    let usage = api.ok("POST", &format!("/{index}/_disk_usage?run_expensive_tasks=true"), Value::Null).await;
    usage[index]["fields"]["_source"]["total_in_bytes"].as_u64().unwrap()
}

/// Whatever is asked for a document, however it was changed and wherever
/// merges and copies have brought it.
#[tokio::test(flavor = "multi_thread")]
async fn sources_come_back_to_the_letter() {
    let as_written = json!({ "mapping.exclude_source_vectors": false });
    let synthetic = json!({ "mapping.exclude_source_vectors": false, "mapping.source.mode": "synthetic" });
    for (settings, source, asking, odd) in [
        (as_written.clone(), json!({}), "", ODD),
        (json!({}), json!({}), "_source_exclude_vectors=false", &[]),
        (as_written, json!({ "excludes": ["left"] }), "", ODD),
        (synthetic, json!({}), "", &[]),
    ] {
        let api = Api::new();
        let twins = Twins { api: &api, asking, differences: Mutex::default() };
        for (name, has_vectors) in [("one", true), ("two", false)] {
            let mut template = index(has_vectors, &settings, &source);
            template["settings"]["number_of_shards"] = json!(2);
            for name in [name.to_string(), format!("{name}-copy")] {
                api.ok("PUT", &format!("/{name}"), template.clone()).await;
            }
            let stream = json!({ "index_patterns": [format!("{name}-stream")], "data_stream": {}, "template": template });
            api.ok("PUT", &format!("/_index_template/{name}"), stream).await;
        }
        let documents: Vec<&str> = DOCUMENTS.iter().chain(odd).copied().collect();
        let lines: Vec<String> = documents.iter().map(|text| text.replace('\n', " ")).collect();
        // In two splits, so that there is something to merge.
        let (first, second) = lines.split_at(2);
        for (from, lines) in [(0, first), (2, second)] {
            let lines = lines
                .iter()
                .zip(from..)
                .map(|(line, id)| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{line}\n"));
            let [one, two] = twins.both("POST", "/@/_bulk", &lines.collect::<String>()).await;
            assert!(one.contains("\"errors\":false") && two.contains("\"errors\":false"), "{one}");
        }
        let all = twins.compare("@").await;
        if source == json!({}) && !settings["mapping.source.mode"].is_string() {
            for line in &lines {
                assert!(all.contains(&format!("\"_source\":{}", line.trim())), "{line} in {all}");
            }
        }
        assert!(number_of_bytes(&api, "one").await < number_of_bytes(&api, "two").await);

        for (path, change) in [
            ("_update/0?_source=true", json!({ "doc": { "k": 10 } })),
            ("_update/1?_source=true", json!({ "script": "ctx._source.k += 10" })),
            ("_update/2", json!({ "script": "ctx._source.n[1].c = ctx._source.v.subList(0, 2)" })),
            (
                "_update/0",
                json!({ "doc": { "o": { "w": [0.75, 0.5] }, "n": [{ "c": [0.1, 0.3], "t": "d" }] } }),
            ),
            (
                "_update_by_query?refresh=true",
                json!({ "query": { "term": { "k": 11 } },
                "script": "ctx._source.t = 'now ' + ctx._source.v[0]" }),
            ),
        ] {
            twins.same("POST", &format!("/@/{path}"), change).await;
        }
        // One that is there, and one that comes with the same request.
        let line = documents[0].replace("\"k\":0", "\"k\":20");
        let steps = format!(
            "{{\"update\":{{\"_id\":\"2\"}}}}\n{{\"doc\":{{\"k\":12}}}}\n{{\"index\":{{\"_id\":\"new\"}}}}\n{line}\n\
             {{\"update\":{{\"_id\":\"new\"}}}}\n{{\"doc\":{{\"t\":\"red\"}}}}\n"
        );
        twins.both("POST", "/@/_bulk", &steps).await;
        twins.compare("@").await;

        let script = json!({ "source": { "index": "@" }, "dest": { "index": "@-copy" },
            "script": { "source": "ctx._source.t = 'copied'" } });
        let [one, two] = twins.both("POST", "/_reindex?refresh=true", &script.to_string()).await;
        assert!(one.contains("\"failures\":[]") && two.contains("\"failures\":[]"), "{one}\n{two}");
        twins.compare("@-copy").await;

        // Through a pipeline into a stream, which goes on to its next index.
        let steps = json!({ "processors": [{ "set": { "field": "@timestamp", "value": "2026-01-01" } },
            { "script": { "source": "ctx.first = ctx.v instanceof List ? ctx.v[0] : null" } }] });
        api.ok("PUT", "/_ingest/pipeline/dated", steps).await;
        for _ in 0..2 {
            let copy = json!({ "source": { "index": "@", "query": { "range": { "k": { "lt": 13 } } } },
                "dest": { "index": "@-stream", "op_type": "create", "pipeline": "dated" }, "conflicts": "proceed" });
            let [one, two] = twins.both("POST", "/_reindex?refresh=true", &copy.to_string()).await;
            assert!(one.contains("\"failures\":[]") && two.contains("\"failures\":[]"), "{one}\n{two}");
            twins.both("POST", "/@-stream/_rollover", "").await;
        }
        let all = json!({ "sort": ["_index", "k"], "_source": { "exclude_vectors": false } });
        let streamed = twins.same("POST", "/@-stream/_search?size=50", all).await;
        assert!(streamed.contains("000001") && streamed.contains("000002"), "{streamed}");

        twins.both("DELETE", "/@/_doc/1", "").await;
        twins.both("POST", "/@/_forcemerge?max_num_segments=1", "").await;
        let merged = twins.compare("@").await;
        let block = json!({ "settings": { "index.blocks.write": true } });
        twins.both("PUT", "/@/_settings", &block.to_string()).await;
        let hits = |all: &str| all[all.find("\"hits\":").unwrap()..].replace("@-again", "@");
        for (how, shards) in [("clone", 2), ("split", 4), ("shrink", 1)] {
            let settings = json!({ "settings": { "number_of_shards": shards } });
            twins.both("PUT", &format!("/@/_{how}/@-again"), &settings.to_string()).await;
            let copy = twins.compare("@-again").await;
            assert_eq!(hits(&copy), hits(&merged));
            twins.both("DELETE", "/@-again", "").await;
        }
        let differences = twins.differences.into_inner().unwrap();
        assert!(differences.is_empty(), "{settings} {source}: {}", differences.join("\n"));
    }
}
