//! Vectors, through the REST API.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request};
use ruskdb_server::{Node, NodeConfig, api};
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "vectors/counts.rs"]
mod counts;
#[path = "vectors/features.rs"]
mod features;
#[path = "vectors/in_objects.rs"]
mod in_objects;
#[path = "vectors/left_out.rs"]
mod left_out;
#[path = "vectors/lookups.rs"]
mod lookups;
#[path = "vectors/marked.rs"]
mod marked;
#[path = "vectors/modes.rs"]
mod modes;
#[path = "vectors/older.rs"]
mod older;
#[path = "vectors/retrievers.rs"]
mod retrievers;
#[path = "vectors/totals.rs"]
mod totals;
#[path = "vectors/values.rs"]
mod values;

const DIMS: usize = 6;

struct Api {
    router: Router,
    _scratch: tempfile::TempDir,
}

impl Api {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::new("memory://");
        config.ingest.data_dir = scratch.path().into();
        config.ingest.commit_interval = Duration::from_millis(5);
        config.ingest.writer_threads = 1;
        config.ingest.writer_memory_bytes = 32 << 20;
        config.search.manifest_staleness = Duration::ZERO;
        Self { router: api::router(Node::open(config).unwrap()), _scratch: scratch }
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let method: Method = method.parse().unwrap();
        let body = match body {
            Value::Null => String::new(),
            Value::String(lines) => lines,
            body => body.to_string(),
        };
        let request = Request::builder().method(method).uri(path).body(Body::from(body)).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {answer}");
        answer
    }

    /// Writes these documents of a world as one split.
    async fn write(&self, index: &str, documents: &[(String, Doc)]) {
        let line = |(id, doc): &(String, Doc)| {
            let mut source = json!({ "n": doc.n });
            if let Some(vector) = &doc.vector {
                source["v"] = json!(vector);
            }
            format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n")
        };
        let lines: String = documents.iter().map(line).collect();
        let answer = self.ok("POST", &format!("/{index}/_bulk"), Value::String(lines)).await;
        assert_eq!(answer["errors"], false, "{answer}");
    }

    async fn found(&self, path: &str, body: &Value) -> Vec<(String, f64)> {
        let answer = self.ok("POST", &format!("{path}/_search"), body.clone()).await;
        hits(&answer)
    }
}

fn hits(answer: &Value) -> Vec<(String, f64)> {
    let hits = answer["hits"]["hits"].as_array().unwrap().iter();
    hits.map(|hit| (hit["_id"].as_str().unwrap().to_string(), hit["_score"].as_f64().unwrap_or(0.0)))
        .collect()
}

#[derive(Clone)]
struct Doc {
    vector: Option<Vec<f32>>,
    n: u32,
}

/// Numbers that look random and are always the same.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn vector(&mut self) -> Vec<f32> {
        (0..DIMS).map(|_| (self.next() % 2001) as f32 / 1000.0 - 1.0).collect()
    }

    fn doc(&mut self) -> Doc {
        let has_one = !self.next().is_multiple_of(7);
        Doc { vector: has_one.then(|| self.vector()), n: (self.next() % 10) as u32 }
    }
}

/// The nearest of what an index should hold, found the plain way.
fn nearest(
    world: &BTreeMap<String, Doc>,
    query: &[f32],
    k: usize,
    counts: impl Fn(&Doc) -> bool,
) -> Vec<f64> {
    let score = |vector: &Vec<f32>| {
        let distance: f32 = vector.iter().zip(query).map(|(a, b)| (a - b) * (a - b)).sum();
        f64::from(1.0 / (1.0 + distance))
    };
    let docs = world.values().filter(|doc| counts(doc));
    let mut scores: Vec<f64> = docs.filter_map(|doc| doc.vector.as_ref().map(score)).collect();
    scores.sort_by(|a, b| b.total_cmp(a));
    scores.truncate(k);
    scores
}

fn assert_scores(found: &[(String, f64)], wanted: &[f64], what: &str) {
    let scores: Vec<f64> = found.iter().map(|(_, score)| *score).collect();
    let same = scores.len() == wanted.len() && scores.iter().zip(wanted).all(|(a, b)| (a - b).abs() < 1e-5);
    assert!(same, "{what}: {scores:?} instead of {wanted:?}");
}

fn mapping(options: &str) -> Value {
    json!({ "mappings": { "properties": {
        "v": { "type": "dense_vector", "dims": DIMS, "similarity": "l2_norm", "index_options": { "type": options } },
        "n": { "type": "integer" },
    } } })
}

/// Whatever has been written, replaced, deleted and merged, a search finds
/// what a look at every document finds.
#[tokio::test(flavor = "multi_thread")]
async fn the_nearest_are_found_through_every_change() {
    let api = Api::new();
    let mut dice = Dice(7);
    let alias = json!({ "actions": [{ "add": {
        "index": "*", "alias": "low", "filter": { "range": { "n": { "lt": 5 } } }
    } }] });
    let mut worlds: Vec<BTreeMap<String, Doc>> = vec![BTreeMap::new(); 2];
    for (index, options) in [("graph", "hnsw"), ("flat", "flat")] {
        api.ok("PUT", &format!("/{index}"), mapping(options)).await;
    }
    api.ok("POST", "/_aliases", alias).await;

    for step in 0..6 {
        for (index, world) in ["graph", "flat"].into_iter().zip(&mut worlds) {
            match step {
                // New ones, and some that replace others.
                0..4 => {
                    let documents: Vec<(String, Doc)> =
                        (0..40).map(|i| (format!("{index}-{}", step * 25 + i), dice.doc())).collect();
                    api.write(index, &documents).await;
                    world.extend(documents);
                }
                4 => {
                    let gone: Vec<String> = world.keys().step_by(3).cloned().collect();
                    let lines: String =
                        gone.iter().map(|id| format!("{}\n", json!({ "delete": { "_id": id } }))).collect();
                    api.ok("POST", &format!("/{index}/_bulk"), Value::String(lines)).await;
                    gone.iter().for_each(|id| {
                        world.remove(id);
                    });
                }
                _ => {
                    api.ok("POST", &format!("/{index}/_forcemerge?max_num_segments=1"), Value::Null).await;
                }
            }
        }
        let query = dice.vector();
        let both: BTreeMap<String, Doc> =
            worlds.iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (path, world) in [("/graph", &worlds[0]), ("/flat", &worlds[1]), ("/graph,flat", &both)] {
            let what = |search: &str| format!("step {step}, {path}, {search}");
            let section = json!({ "field": "v", "query_vector": query, "k": 7, "num_candidates": 50 });
            let found = api.found(path, &json!({ "knn": section })).await;
            assert_scores(&found, &nearest(world, &query, 7, |_| true), &what("section"));

            let mut filtered = section.clone();
            filtered["filter"] = json!({ "range": { "n": { "gte": 8 } } });
            let found = api.found(path, &json!({ "knn": filtered })).await;
            assert_scores(&found, &nearest(world, &query, 7, |doc| doc.n >= 8), &what("filter"));

            let clause = json!({ "size": 7, "query": { "knn": section } });
            let found = api.found(path, &clause).await;
            assert_scores(&found, &nearest(world, &query, 7, |_| true), &what("clause"));

            let exact =
                json!({ "size": 7, "query": { "dense_vector": { "field": "v", "query_vector": query } } });
            let found = api.found(path, &exact).await;
            assert_scores(&found, &nearest(world, &query, 7, |_| true), &what("exact clause"));
        }
        let section = json!({ "field": "v", "query_vector": query, "k": 5, "num_candidates": 50 });
        let found = api.found("/low", &json!({ "knn": section })).await;
        assert_scores(&found, &nearest(&both, &query, 5, |doc| doc.n < 5), &format!("step {step}, alias"));
    }
}

/// A section finds as many as it is asked for in all indexes together, a
/// clause in each; what a query finds is added.
#[tokio::test(flavor = "multi_thread")]
async fn sections_and_clauses_find_so_many() {
    let api = Api::new();
    for index in ["a", "b"] {
        api.ok("PUT", &format!("/{index}"), mapping("hnsw")).await;
        let doc = |n: u32| {
            let mut vector = vec![0.0; DIMS];
            vector[0] = n as f32;
            (format!("{index}{n}"), Doc { vector: Some(vector), n })
        };
        api.write(index, &(0..10).map(doc).collect::<Vec<_>>()).await;
    }
    let mut to = vec![0.0; DIMS];
    to[0] = 9.0;
    let knn = json!({ "field": "v", "query_vector": to, "k": 3, "num_candidates": 10 });
    let ids = |found: Vec<(String, f64)>| found.into_iter().map(|(id, _)| id).collect::<Vec<_>>();

    assert_eq!(ids(api.found("/a,b", &json!({ "knn": knn })).await), ["a9", "b9", "a8"]);
    let clause = json!({ "query": { "knn": knn } });
    assert_eq!(ids(api.found("/a,b", &clause).await), ["a9", "b9", "a8", "b8", "a7", "b7"]);

    let mut boosted = knn.clone();
    boosted["boost"] = json!(2.0);
    let both =
        json!({ "knn": [boosted, knn], "query": { "constant_score": { "filter": { "term": { "n": 9 } } } } });
    let found = api.found("/a", &both).await;
    // Twice and once for being near, and once for the query.
    assert_eq!(found[0], ("a9".into(), 4.0));
    assert_eq!(found.len(), 3);

    let mut near = knn.clone();
    near["similarity"] = json!(1.0);
    assert_eq!(ids(api.found("/a", &json!({ "knn": near })).await), ["a9", "a8"]);

    // A page of a scroll, or of what is deleted, is of the same three.
    let lookup = json!({ "field": "v", "k": 3, "num_candidates": 10,
        "query_vector_builder": { "lookup": { "index": "a", "id": "a9", "path": "v" } } });
    let first = api.ok("POST", "/a/_search?scroll=1m", json!({ "size": 2, "knn": lookup })).await;
    assert_eq!(ids(hits(&first)), ["a9", "a8"]);
    api.ok("DELETE", "/a/_doc/a9", Value::Null).await;
    let next = json!({ "scroll": "1m", "scroll_id": first["_scroll_id"] });
    assert_eq!(ids(hits(&api.ok("POST", "/_search/scroll", next).await)), ["a7"]);

    let deleted =
        api.ok("POST", "/b/_delete_by_query?scroll_size=2", json!({ "query": { "knn": knn } })).await;
    assert_eq!(deleted["deleted"], 3);
    assert_eq!(api.ok("GET", "/b/_count", Value::Null).await["count"], 7);

    // Neither more nor less is copied than a section finds.
    api.ok("PUT", "/copies", mapping("hnsw")).await;
    let copy = json!({ "source": { "index": "b", "size": 1, "knn": knn }, "dest": { "index": "copies" } });
    let copied = api.ok("POST", "/_reindex?refresh=true", copy).await;
    assert_eq!((&copied["total"], &copied["created"]), (&json!(3), &json!(3)));
    let mut copies = ids(api.found("/copies", &json!({})).await);
    copies.sort_unstable();
    assert_eq!(copies, ["b4", "b5", "b6"]);
    let deleted = json!({ "query": { "term": { "n": 0 } }, "knn": knn });
    let deleted = api.ok("POST", "/copies/_delete_by_query?refresh=true", deleted).await;
    assert_eq!(deleted["deleted"], 3);

    // An index that goes while its nearest are paged through fails alone.
    let first = api.ok("POST", "/b,a/_search?scroll=1m", json!({ "size": 1, "knn": knn })).await;
    assert_eq!(ids(hits(&first)), ["a8"]);
    api.ok("DELETE", "/b", Value::Null).await;
    let next = json!({ "scroll": "1m", "scroll_id": first["_scroll_id"] });
    let page = api.ok("POST", "/_search/scroll", next).await;
    assert_eq!((ids(hits(&page)), &page["_shards"]["failed"]), (vec!["a7".to_string()], &json!(1)));
}

/// A clause on a field without a graph finds every vector, unless better ones
/// are to be picked among the candidates that were compared by less.
#[tokio::test(flavor = "multi_thread")]
async fn flat_fields_are_found_as_a_whole() {
    let api = Api::new();
    for (kind, found_again) in [("flat", 5), ("int8_flat", 2), ("int4_flat", 2), ("hnsw", 2)] {
        let index = format!("/{kind}");
        api.ok("PUT", &index, mapping(kind)).await;
        let doc = |n: u32| (n.to_string(), Doc { vector: Some(vec![n as f32; DIMS]), n });
        api.write(kind, &(0..5).map(doc).collect::<Vec<_>>()).await;
        let mut knn = json!({ "field": "v", "query_vector": vec![0; DIMS], "k": 2, "num_candidates": 4 });
        let once = if kind == "hnsw" { 2 } else { 5 };
        assert_eq!(api.found(&index, &json!({ "query": { "knn": knn } })).await.len(), once, "{kind}");
        knn["rescore_vector"] = json!({ "oversample": 2 });
        assert_eq!(api.found(&index, &json!({ "query": { "knn": knn } })).await.len(), found_again, "{kind}");
        assert_eq!(api.found(&index, &json!({ "knn": knn })).await.len(), 2, "{kind}");
    }
}

/// A profile tells of each section how many vectors it has compared.
#[tokio::test(flavor = "multi_thread")]
async fn profiles_count_comparisons() {
    let api = Api::new();
    api.ok("PUT", "/a", mapping("hnsw")).await;
    for half in 0..2 {
        let doc = |n: u32| {
            let vector = (n % 5 != 4).then(|| vec![n as f32; DIMS]);
            (n.to_string(), Doc { vector, n })
        };
        api.write("a", &(half * 5..half * 5 + 5).map(doc).collect::<Vec<_>>()).await;
    }
    let section = |filter: Value| json!({ "field": "v", "query_vector": vec![0; DIMS], "k": 2, "num_candidates": 4, "filter": filter });
    let sections = [section(json!([])), section(json!({ "range": { "n": { "gte": 7 } } }))];
    let answer = api.ok("POST", "/a/_search", json!({ "profile": true, "knn": sections })).await;
    let shard = &answer["profile"]["shards"][0];
    let sections = shard["dfs"]["knn"].as_array().unwrap();
    let counts: Vec<&Value> = sections.iter().map(|section| &section["vector_operations_count"]).collect();
    // Of 0 to 3 and 5 to 8, and of 7 and 8.
    assert_eq!(counts, [8, 2]);
    for section in sections {
        let (query, collector) = (&section["query"][0], &section["collector"][0]);
        assert_eq!(query["breakdown"]["score_count"], section["vector_operations_count"]);
        assert!(query["time_in_nanos"].as_u64() > Some(0) && section["rewrite_time"].is_u64(), "{section}");
        assert_eq!(collector["reason"], "search_top_hits");
    }
    assert_eq!(shard["searches"].as_array().unwrap().len(), 1);

    let clause = json!({ "profile": true, "query": { "match_all": {} } });
    let answer = api.ok("POST", "/a/_search", clause).await;
    assert!(answer["profile"]["shards"][0].get("dfs").is_none());

    // A retriever is a section by another name, unless it has parts: how
    // those have found something is not told. What is deleted is passed over.
    api.ok("DELETE", "/a/_doc/1?refresh=true", Value::Null).await;
    let retriever = json!({ "knn": section(json!([])) });
    let pass = json!({ "query": { "rescore_query": { "match_all": {} } }, "window_size": 5 });
    let parts = json!({ "rescorer": { "retriever": retriever, "rescore": pass } });
    for (retriever, compared) in [(retriever, json!(7)), (parts, Value::Null)] {
        let answer = api.ok("POST", "/a/_search", json!({ "profile": true, "retriever": retriever })).await;
        assert_eq!(answer["hits"]["hits"][0]["_id"], "0");
        let dfs = &answer["profile"]["shards"][0]["dfs"];
        assert_eq!(dfs["knn"][0]["vector_operations_count"], compared);
    }
}

/// Vectors are left out of sources unless somebody asks for them, and never
/// when documents are written again.
#[tokio::test(flavor = "multi_thread")]
async fn sources_keep_their_vectors_to_themselves() {
    let api = Api::new();
    api.ok("PUT", "/from", mapping("hnsw")).await;
    let source = json!({ "n": 1, "v": [1, 0, 2, 0, 0, 0.5] });
    api.ok("PUT", "/from/_doc/1", source).await;
    let whole = json!({ "n": 1, "v": [1.0, 0.0, 2.0, 0.0, 0.0, 0.5] });

    let read = async |path: &str| api.ok("GET", path, Value::Null).await["_source"].clone();
    assert_eq!(read("/from/_doc/1").await, json!({ "n": 1 }));
    assert_eq!(read("/from/_doc/1?_source_exclude_vectors=false").await, whole);
    let hit = api.ok("POST", "/from/_search", json!({ "_source": ["v"], "fields": ["v"] })).await;
    let hit = &hit["hits"]["hits"][0];
    assert_eq!((&hit["_source"]["v"], &hit["fields"]["v"]), (&whole["v"], &whole["v"]));
    let forced = api.ok("GET", "/from/_search?force_synthetic_source=true", Value::Null).await;
    assert_eq!(forced["hits"]["hits"][0]["_source"], whole);
    assert_eq!(read("/from/_doc/1?force_synthetic_source=true").await, json!({ "n": 1 }));

    api.ok("POST", "/from/_update/1", json!({ "doc": { "n": 2 } })).await;
    api.ok("POST", "/from/_update_by_query", json!({ "query": { "match_all": {} } })).await;
    let copy = json!({ "source": { "index": "from" }, "dest": { "index": "to" } });
    api.ok("POST", "/_reindex", copy).await;
    let changed = json!({ "n": 2, "v": whole["v"] });
    assert_eq!(read("/from/_doc/1?_source_exclude_vectors=false").await, changed);
    assert_eq!(read("/to/_doc/1").await, changed);
    // The numbers were whole by chance.
    let copied = api.ok("GET", "/to/_mapping", Value::Null).await;
    assert_eq!(copied["to"]["mappings"]["properties"]["v"]["type"], "float");
}

/// Text is read as what it can stand for, which in a first document decides
/// how many dimensions there are.
#[tokio::test(flavor = "multi_thread")]
async fn vectors_may_be_written_as_text() {
    let api = Api::new();
    let fields = json!({ "b": { "type": "dense_vector", "element_type": "byte" }, "v": { "type": "dense_vector", "dims": 3 } });
    api.ok("PUT", "/t", json!({ "mappings": { "properties": fields } })).await;
    api.ok("PUT", "/t/_doc/1", json!({ "b": "0102", "v": "P4AAAEAAAABAQAAA" })).await;
    let mapped = api.ok("GET", "/t/_mapping", Value::Null).await;
    assert_eq!(mapped["t"]["mappings"]["properties"]["b"]["dims"], 3);
    let shown = api.ok("POST", "/t/_search", json!({ "fields": ["b", "v"] })).await;
    let shown = &shown["hits"]["hits"][0]["fields"];
    assert_eq!((&shown["b"], &shown["v"]), (&json!([-45, 93, 54]), &json!([1.0, 2.0, 3.0])));

    let near =
        |field: &str, to: &str| json!({ "query": { "knn": { "field": field, "query_vector": to, "k": 1 } } });
    for (field, to) in [("b", "d35d36"), ("b", "0102"), ("v", "010203"), ("v", "P4AAAEAAAABAQAAA")] {
        let found = api.found("/t", &near(field, to)).await;
        assert!(found.len() == 1 && (found[0].1 - 1.0).abs() < 1e-6, "{field} {to}: {found:?}");
    }
    let (status, answer) = api.call("POST", "/t/_search", near("v", "0102")).await;
    assert_eq!(status, 400);
    assert!(answer.to_string().contains("dimensions [2] than the expected [3]"), "{answer}");
}

/// An index may want to hear of fields it does not have.
#[tokio::test(flavor = "multi_thread")]
async fn unmapped_fields_are_empty_or_mistakes() {
    let api = Api::new();
    let strict = json!({ "settings": { "index.query.parse.allow_unmapped_fields": false },
        "mappings": { "properties": { "n": { "type": "integer" } } } });
    api.ok("PUT", "/strict", strict).await;
    api.ok("PUT", "/lenient", json!({})).await;
    for index in ["strict", "lenient"] {
        api.ok("PUT", &format!("/{index}/_doc/1"), json!({ "n": 1 })).await;
    }
    let knn = json!({ "field": "none", "query_vector": [1, 2], "k": 1, "num_candidates": 1 });
    for body in [
        json!({ "knn": knn }),
        json!({ "query": { "knn": knn } }),
        json!({ "query": { "term": { "none": { "term": "x" } } } }),
        json!({ "query": { "match": { "none": "x" } } }),
        json!({ "query": { "range": { "none": { "gte": 1 } } } }),
        json!({ "query": { "bool": { "should": [{ "prefix": { "none": "x" } }] } } }),
    ] {
        assert_eq!(api.found("/lenient", &body).await, [], "{body}");
        let (status, answer) = api.call("POST", "/strict/_search", body.clone()).await;
        let reason = &answer["error"]["root_cause"][0]["reason"];
        assert_eq!(
            (status, reason),
            (400, &json!("No field mapping can be found for the field with name [none]")),
            "{body}: {answer}"
        );
    }
    let there = json!({ "query": { "bool": { "must_not": [{ "exists": { "field": "none" } }] } } });
    assert_eq!(api.found("/strict", &there).await.len(), 1);
    let known = json!({ "query": { "term": { "n": { "term": 1 } } } });
    assert_eq!(api.found("/strict", &known).await.len(), 1);
}

/// Scripts see the vectors of documents wherever they run, and choose among
/// which documents the nearest are looked for.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_and_vectors_go_together() {
    let api = Api::new();
    for index in ["a", "b"] {
        api.ok("PUT", &format!("/{index}"), mapping("hnsw")).await;
        // Several segments, one document without a vector in each.
        for part in 0..2 {
            let doc = |n: u32| {
                let vector = (!n.is_multiple_of(5)).then(|| {
                    let mut vector = vec![1.0; DIMS];
                    vector[0] = n as f32;
                    vector
                });
                (format!("{index}{n}"), Doc { vector, n })
            };
            api.write(index, &(part * 5..part * 5 + 5).map(doc).collect::<Vec<_>>()).await;
        }
    }
    let script = |source: &str| {
        let mut to = vec![0.0; DIMS];
        to[0] = 1.0;
        json!({ "source": source, "params": { "to": to } })
    };
    let ids = |found: Vec<(String, f64)>| found.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    let having = json!({ "exists": { "field": "v" } });

    let score = json!({ "query": having, "script": script("dotProduct(params.to, 'v')") });
    let found = api.found("/a,b", &json!({ "size": 3, "query": { "script_score": score } })).await;
    assert_eq!(found, [("a9".into(), 9.0), ("b9".into(), 9.0), ("a8".into(), 8.0)]);
    let shown = json!({
        "size": 1, "query": having,
        "sort": { "_script": { "type": "number", "script": "doc['v'].magnitude" } },
        "script_fields": { "first": { "script": "doc['v'].vectorValue[0]" } },
    });
    let hit = &api.ok("POST", "/a/_search", shown).await["hits"]["hits"][0];
    assert_eq!((&hit["_id"], &hit["fields"]["first"]), (&json!("a1"), &json!([1.0])));
    // Documents without a vector have to be asked about first.
    let careless = json!({ "query": { "script_score": {
        "query": { "match_all": {} }, "script": script("dotProduct(params.to, 'v')") } } });
    assert_eq!(api.call("POST", "/a/_search", careless).await.0, 400);

    let knn = |filter: Value| {
        let mut to = vec![1.0; DIMS];
        to[0] = 9.0;
        json!({ "field": "v", "query_vector": to, "k": 2, "num_candidates": 10, "filter": filter })
    };
    api.ok(
        "PUT",
        "/_scripts/even",
        json!({ "script": { "lang": "painless",
        "source": "doc['v'].size() > 0 && doc['v'].vectorValue[0] % 2 == params.rest" } }),
    )
    .await;
    let even = json!({ "script": { "script": { "id": "even", "params": { "rest": 0 } } } });
    assert_eq!(ids(api.found("/a", &json!({ "knn": knn(even.clone()) })).await), ["a8", "a6"]);
    assert_eq!(ids(api.found("/a", &json!({ "query": { "knn": knn(even) } })).await), ["a8", "a6"]);
    let broken = json!({ "script": { "script": "return doc['n'].value / 0 == 1" } });
    for search in [json!({ "knn": knn(broken.clone()) }), json!({ "query": { "knn": knn(broken) } })] {
        assert_eq!(api.call("POST", "/a/_search", search).await.0, 400);
    }
}

/// A filter that chooses its words chooses them among all splits, as a query
/// does.
#[tokio::test(flavor = "multi_thread")]
async fn filters_choose_their_words_among_all_splits() {
    let api = Api::new();
    let mut mapping = mapping("hnsw");
    mapping["mappings"]["properties"]["w"] = json!({ "type": "text" });
    api.ok("PUT", "/words", mapping).await;
    let vector = [0.5; DIMS];
    for (id, word) in ["cart", "care", "card", "cart"].into_iter().enumerate() {
        // Each is a split of its own.
        let doc = json!({ "v": vector, "w": format!("red {word}") });
        api.ok("PUT", &format!("/words/_doc/{id}?refresh=true"), doc).await;
    }
    let fuzzy = json!({ "fuzzy": { "w": { "value": "cars", "max_expansions": 1 } } });
    let prefix = json!({ "match_phrase_prefix": { "w": { "query": "red ca", "max_expansions": 1 } } });
    for (filter, wanted) in [
        // The most frequent of the words that are as near.
        (fuzzy.clone(), vec!["0", "3"]),
        (json!({ "bool": { "must_not": [fuzzy] } }), vec!["1", "2"]),
        // The first one of them all.
        (prefix, vec!["2"]),
    ] {
        let section = json!({ "field": "v", "query_vector": vector, "k": 4, "filter": filter });
        for body in
            [json!({ "query": filter }), json!({ "knn": section }), json!({ "query": { "knn": section } })]
        {
            let found = api.found("/words", &body).await;
            let mut ids: Vec<&str> = found.iter().map(|(id, _)| id.as_str()).collect();
            ids.sort_unstable();
            assert_eq!(ids, wanted, "{body}");
        }
    }
}
