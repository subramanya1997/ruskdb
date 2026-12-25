//! Vectors of nested objects.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{Api, DIMS, Dice, assert_scores, hits};

#[derive(Clone)]
struct Object {
    vector: Option<Vec<f32>>,
    kind: &'static str,
    inside: Vec<Object>,
}

#[derive(Clone)]
struct Doc {
    n: u64,
    objects: Vec<Object>,
}

impl Object {
    fn of(dice: &mut Dice, depth: u32) -> Self {
        let has_one = !dice.next().is_multiple_of(5);
        let kind = ["p", "q", "r"][dice.next() as usize % 3];
        let some = if depth > 0 { dice.next() % 4 } else { 0 };
        let inside = (0..some).map(|_| Self::of(dice, depth - 1)).collect();
        Self { vector: has_one.then(|| dice.vector()), kind, inside }
    }

    fn source(&self) -> Value {
        let mut source = json!({ "kind": self.kind });
        if let Some(vector) = &self.vector {
            source["v"] = json!(vector);
        }
        if !self.inside.is_empty() {
            source["b"] = self.inside.iter().map(Self::source).collect();
        }
        source
    }
}

impl Doc {
    fn of(dice: &mut Dice) -> Self {
        let (n, some) = (dice.next() % 10, dice.next() % 4);
        Self { n, objects: (0..some).map(|_| Object::of(dice, 1)).collect() }
    }

    fn source(&self) -> Value {
        let objects: Value = self.objects.iter().map(Object::source).collect();
        json!({ "n": self.n, "a": objects })
    }
}

/// What a filter lets through, and what it says about a document, an object in
/// it and one in that, if vectors of such are looked for.
type Filter = (Value, fn(&Doc, &Object, Option<&Object>) -> bool);

fn filters(deep: bool) -> Vec<Filter> {
    let mut filters: Vec<Filter> = vec![
        (json!([]), |_, _, _| true),
        (json!({ "term": { "a.kind": "p" } }), |_, object, _| object.kind == "p"),
        (json!({ "range": { "n": { "gte": 4 } } }), |doc, _, _| doc.n >= 4),
        (json!([{ "range": { "n": { "gte": 4 } } }, { "term": { "a.kind": "q" } }]), |doc, object, _| {
            doc.n >= 4 && object.kind == "q"
        }),
        (
            json!({ "bool": {
                "must_not": { "term": { "a.kind": "p" } },
                "should": [{ "range": { "n": { "lt": 3 } } }, { "term": { "a.kind": "r" } }],
                "minimum_should_match": 1,
            } }),
            |doc, object, _| object.kind == "r" || (doc.n < 3 && object.kind != "p"),
        ),
        (json!({ "nested": { "path": "a", "query": { "term": { "a.kind": "q" } } } }), |doc, _, _| {
            doc.objects.iter().any(|object| object.kind == "q")
        }),
        (json!({ "query_string": { "query": "a.kind:(p OR q) AND NOT n:[0 TO 5]" } }), |doc, object, _| {
            object.kind != "r" && doc.n > 5
        }),
        (json!({ "multi_match": { "query": "r", "fields": ["a.kind", "none"] } }), |_, object, _| {
            object.kind == "r"
        }),
    ];
    if deep {
        filters.push((json!({ "term": { "a.b.kind": "p" } }), |_, _, inner| {
            inner.is_some_and(|inner| inner.kind == "p")
        }));
        filters.push((
            json!([{ "term": { "a.b.kind": "p" } }, { "term": { "a.kind": "q" } }, { "exists": { "field": "n" } }]),
            |_, object, inner| object.kind == "q" && inner.is_some_and(|inner| inner.kind == "p"),
        ));
    } else {
        // What is further in is not looked at.
        filters.push((json!({ "exists": { "field": "a.b.kind" } }), |_, _, _| false));
    }
    filters
}

/// Something with a vector: its document, the object of `a` that it is or is
/// in, and how near it is.
type Near = (String, usize, f64);

fn all(world: &BTreeMap<String, Doc>, query: &[f32], deep: bool, filter: &Filter) -> Vec<Near> {
    let score = |vector: &Vec<f32>| {
        let distance: f32 = vector.iter().zip(query).map(|(a, b)| (a - b) * (a - b)).sum();
        f64::from(1.0 / (1.0 + distance))
    };
    let mut found = Vec::new();
    for (id, doc) in world {
        for (at, object) in doc.objects.iter().enumerate() {
            let own = std::iter::once((object, None)).filter(|_| !deep);
            let inside = object.inside.iter().filter(|_| deep).map(|inner| (inner, Some(inner)));
            for (holder, inner) in own.chain(inside) {
                if let Some(vector) = holder.vector.as_ref().filter(|_| filter.1(doc, object, inner)) {
                    found.push((id.clone(), at, score(vector)));
                }
            }
        }
    }
    found.sort_by(|a, b| b.2.total_cmp(&a.2));
    found
}

/// The best of each group, so many of them, the best first.
fn best<K: PartialEq>(all: &[Near], k: usize, group: impl Fn(&Near) -> K) -> Vec<Near> {
    let mut found: Vec<Near> = Vec::new();
    for near in all {
        if found.len() < k && found.iter().all(|known| group(known) != group(near)) {
            found.push(near.clone());
        }
    }
    found
}

fn scores(found: &[Near]) -> Vec<f64> {
    found.iter().map(|(.., score)| *score).collect()
}

/// The sums for each document, the best first.
fn summed(found: &[Near]) -> Vec<f64> {
    let mut sums: BTreeMap<&str, f64> = BTreeMap::new();
    found.iter().for_each(|(id, _, score)| *sums.entry(id).or_default() += score);
    let mut sums: Vec<f64> = sums.into_values().collect();
    sums.sort_by(|a, b| b.total_cmp(a));
    sums
}

fn mapping(options: &str) -> Value {
    let vector = json!({ "type": "dense_vector", "dims": DIMS, "similarity": "l2_norm",
        "index_options": { "type": options } });
    json!({ "mappings": { "properties": {
        "n": { "type": "integer" },
        "a": { "type": "nested", "properties": {
            "v": vector,
            "kind": { "type": "keyword" },
            "b": { "type": "nested", "properties": { "v": vector, "kind": { "type": "keyword" } } },
        } },
    } } })
}

fn nested(path: &str, query: &Value, mode: &str) -> Value {
    json!({ "nested": { "path": path, "query": query, "score_mode": mode } })
}

/// Whatever has been written, replaced, deleted and merged, each document
/// counts by its nearest object, and all filters mean what they say.
#[tokio::test(flavor = "multi_thread")]
async fn documents_count_by_their_nearest_object() {
    let api = Api::new();
    let mut dice = Dice(11);
    for (index, options) in [("graph", "hnsw"), ("flat", "flat")] {
        api.ok("PUT", &format!("/{index}"), mapping(options)).await;
    }
    let alias = json!({ "actions": [{ "add": {
        "index": "*", "alias": "low", "filter": { "range": { "n": { "lt": 5 } } }
    } }] });
    api.ok("POST", "/_aliases", alias).await;
    let mut world: BTreeMap<String, Doc> = BTreeMap::new();
    for step in 0..5 {
        let mut lines = String::new();
        match step {
            0..3 => {
                for i in 0..30 {
                    let (id, doc) = (format!("{}", step * 20 + i), Doc::of(&mut dice));
                    lines += &format!("{}\n{}\n", json!({ "index": { "_id": id } }), doc.source());
                    world.insert(id, doc);
                }
            }
            3 => {
                for id in world.keys().step_by(3).cloned().collect::<Vec<_>>() {
                    lines += &format!("{}\n", json!({ "delete": { "_id": id } }));
                    world.remove(&id);
                }
                // The vectors stay when something else is changed.
                for (id, doc) in world.iter_mut().step_by(4) {
                    doc.n = 9 - doc.n;
                    let change = json!({ "doc": { "n": doc.n } });
                    lines += &format!("{}\n{change}\n", json!({ "update": { "_id": id } }));
                }
            }
            _ => {}
        }
        for index in ["graph", "flat"] {
            if lines.is_empty() {
                api.ok("POST", &format!("/{index}/_forcemerge?max_num_segments=1"), Value::Null).await;
                continue;
            }
            let answer =
                api.ok("POST", &format!("/{index}/_bulk?refresh=true"), Value::String(lines.clone())).await;
            assert_eq!(answer["errors"], false, "{answer}");
        }
        for deep in [false, true] {
            let query = dice.vector();
            let path = if deep { "a.b" } else { "a" };
            for filter in filters(deep) {
                let all = all(&world, &query, deep, &filter);
                let k = 1 + dice.next() as usize % 8;
                let knn = json!({ "field": format!("{path}.v"), "query_vector": query, "k": k,
                    "num_candidates": 50, "filter": filter.0 });
                for index in ["/graph", "/flat"] {
                    let what = |search: &str| format!("step {step}, {index}, {knn}, {search}");
                    let documents = best(&all, k, |(id, ..)| id.clone());

                    let mut section = knn.clone();
                    section["inner_hits"] = json!({ "size": 100, "_source": false });
                    let answer = api.ok("POST", &format!("{index}/_search"), json!({ "knn": section })).await;
                    assert_scores(&hits(&answer), &scores(&documents), &what("section"));
                    for hit in answer["hits"]["hits"].as_array().unwrap() {
                        let of_hit: Vec<Near> =
                            all.iter().filter(|(id, ..)| *id == hit["_id"]).cloned().collect();
                        assert_scores(&hits(&hit["inner_hits"][path]), &scores(&of_hit), &what("inner hits"));
                    }

                    // An index that compares all vectors anyway finds all.
                    let is_flat = index == "/flat";
                    let k = if is_flat { usize::MAX } else { k };
                    let clause = json!({ "knn": knn });
                    let body = json!({ "size": 100, "query": nested(path, &clause, "sum") });
                    let wanted = scores(&best(&all, k, |(id, ..)| id.clone()));
                    assert_scores(&api.found(index, &body).await, &wanted, &what("clause"));

                    // The same objects count in aggregations, and to sort by.
                    let own = json!({ "nested": { "path": path }, "aggs": { "near": { "filter": clause } } });
                    let by = json!({ "nested": { "path": path, "filter": clause } });
                    let sort = Value::Object([(format!("{path}.kind"), by)].into_iter().collect());
                    let body = json!({ "size": 100, "sort": [sort], "aggs": { "own": own } });
                    let answer = api.ok("POST", &format!("{index}/_search"), body).await;
                    assert_eq!(answer["aggregations"]["own"]["near"]["doc_count"], wanted.len());
                    let sorted = answer["hits"]["hits"].as_array().unwrap().iter();
                    let near = sorted.filter(|hit| !hit["sort"][0].is_null()).count();
                    assert_eq!(near, wanted.len(), "{}", what("sort"));

                    if deep {
                        let through = nested("a", &nested("a.b", &clause, "max"), "sum");
                        let body = json!({ "size": 100, "query": through });
                        let wanted = summed(&best(&all, k, |(id, at, _)| (id.clone(), *at)));
                        assert_scores(&api.found(index, &body).await, &wanted, &what("clause in a clause"));
                    }
                }
            }
            let low: BTreeMap<String, Doc> = world
                .iter()
                .filter(|(_, doc)| doc.n < 5)
                .map(|(id, doc)| (id.clone(), doc.clone()))
                .collect();
            let knn =
                json!({ "field": format!("{path}.v"), "query_vector": query, "k": 3, "num_candidates": 50 });
            let all = all(&low, &query, deep, &filters(deep)[0]);
            // Both indexes have the same.
            let twice: Vec<f64> = scores(&best(&all, 3, |(id, ..)| id.clone()))
                .into_iter()
                .flat_map(|s| [s, s])
                .take(3)
                .collect();
            assert_scores(&api.found("/low", &json!({ "knn": knn })).await, &twice, "alias");
        }
    }
}

/// What a section says holds for the objects it shows as well, and its filter
/// may be about fields that the request brings along.
#[tokio::test(flavor = "multi_thread")]
async fn sections_weigh_the_objects_they_show() {
    let api = Api::new();
    for options in ["hnsw", "flat"] {
        let index = format!("/{options}");
        api.ok("PUT", &index, mapping(options)).await;
        let (near, far) = (vec![0.5; DIMS], vec![-0.5; DIMS]);
        for n in 1..4 {
            let document = json!({ "n": n, "a": [{ "v": near }, { "v": far }] });
            api.ok("PUT", &format!("{index}/_doc/{n}?refresh=true"), document).await;
        }
        let twice = json!({ "twice": { "type": "long", "script": "emit(doc['n'].value * 2)" } });
        for (n, boost) in [(1, 1.0), (2, 3.0)] {
            let section = json!({
                "field": "a.v", "query_vector": near, "k": 3, "num_candidates": 9, "boost": boost,
                "filter": { "term": { "twice": n * 2 } }, "inner_hits": {},
            });
            let body = json!({ "runtime_mappings": twice, "knn": section });
            let found = &api.ok("POST", &format!("{index}/_search"), body).await["hits"];
            assert_eq!(found["total"]["value"], 1, "{options} {n}");
            let hit = &found["hits"][0];
            assert_eq!(hit["_id"], n.to_string());
            assert_eq!(hit["_score"], boost);
            let shown = &hit["inner_hits"]["a"]["hits"];
            assert_eq!((&shown["total"]["value"], &shown["max_score"]), (&json!(2), &hit["_score"]));
        }
    }
}

/// Vectors of objects are shown to those who ask, and are there for scripts.
#[tokio::test(flavor = "multi_thread")]
async fn objects_show_their_vectors_when_asked() {
    let api = Api::new();
    for (index, excludes) in [("whole", json!([])), ("part", json!(["a.v"]))] {
        let mut body = mapping("hnsw");
        body["mappings"]["_source"] = json!({ "excludes": excludes });
        let own = &mut body["mappings"]["properties"]["a"]["properties"];
        own["v"]["dims"] = json!(2);
        own["w"] = json!({ "type": "alias", "path": "a.v" });
        api.ok("PUT", &format!("/{index}"), body).await;
        let document =
            json!({ "n": 1, "a": [{ "v": [1, 0] }, { "kind": "q", "v": [3, 4] }, { "kind": "r" }] });
        api.ok("PUT", &format!("/{index}/_doc/1?refresh=true"), document).await;
        // The document is written again with all of its vectors.
        api.ok("POST", &format!("/{index}/_update/1?refresh=true"), json!({ "doc": { "n": 2 } })).await;

        let search = format!("/{index}/_search");
        let hit = async |body: Value| api.ok("POST", &search, body).await["hits"]["hits"][0].clone();
        assert_eq!(
            hit(json!({})).await["_source"],
            json!({ "n": 2, "a": [{}, { "kind": "q" }, { "kind": "r" }] })
        );
        let shown =
            json!({ "n": 2, "a": [{ "v": [1.0, 0.0] }, { "kind": "q", "v": [3.0, 4.0] }, { "kind": "r" }] });
        let with_vectors = json!({ "_source": { "exclude_vectors": false }, "fields": ["a.v"] });
        let whole = hit(with_vectors).await;
        assert_eq!(whole["_source"], shown);
        assert_eq!(whole["fields"], json!({ "a": [{ "v": [1.0, 0.0] }, { "v": [3.0, 4.0] }] }));
        let renamed = hit(json!({ "fields": ["a.w"] })).await;
        assert_eq!(renamed["fields"], json!({ "a": [{ "w": [1.0, 0.0] }, { "w": [3.0, 4.0] }] }));

        let far = json!({ "script_score": {
            "query": { "exists": { "field": "a.v" } },
            "script": { "source": "l2norm(params.to, 'a.v') + doc['a.v'].size()", "params": { "to": [0, 0] } },
        } });
        let mut query = nested("a", &far, "max");
        query["nested"]["inner_hits"] = json!({ "docvalue_fields": ["a.v"], "_source": ["a.v"] });
        let hit = hit(json!({ "query": query })).await;
        assert_eq!(hit["_score"], 6.0);
        let inner = &hit["inner_hits"]["a"]["hits"];
        assert_eq!(inner["total"]["value"], 2);
        assert_eq!(inner["hits"][0]["fields"], json!({ "a.v": [[3.0, 4.0]] }));
        assert_eq!(inner["hits"][0]["_source"], json!({ "v": [3.0, 4.0] }));
    }
}

/// What is not understood, or not done yet, is said and not passed over.
#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_done_with_objects_is_refused() {
    let api = Api::new();
    api.ok("PUT", "/i", mapping("hnsw")).await;
    let to = vec![0.5; DIMS];
    let knn = |more: Value| {
        let mut knn = json!({ "field": "a.v", "query_vector": to, "k": 1, "num_candidates": 5 });
        knn.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        knn
    };
    let odd = json!({ "function_score": { "query": { "bool": {} }, "min_score": 1 } });
    for (body, part) in [
        (json!({ "knn": knn(json!({ "inner_hits": [] })) }), "doesn't support values of type: START_ARRAY"),
        (
            json!({ "knn": knn(json!({ "inner_hits": { "odd": 1 } })) }),
            "[knn] failed to parse field [inner_hits]",
        ),
        (
            json!({ "knn": [knn(json!({ "inner_hits": {} })), knn(json!({ "inner_hits": {} }))] }),
            "already contains",
        ),
        (json!({ "knn": knn(json!({ "filter": odd })) }), "with [min_score] in the [filter]"),
        (json!({ "sort": ["a.v"] }), "it is mandatory to set the [nested] context"),
        (
            json!({ "query": nested("a", &json!({ "knn": knn(json!({ "inner_hits": {} })) }), "avg") }),
            "unknown field",
        ),
    ] {
        let (status, answer) = api.call("POST", "/i/_search", body.clone()).await;
        assert!(status == 400 && answer.to_string().contains(part), "{body}: {status} {answer}");
    }
    let mut included = mapping("hnsw");
    included["mappings"]["properties"]["a"]["include_in_root"] = json!(true);
    let (status, answer) = api.call("PUT", "/j", included).await;
    assert!(status == 400 && answer.to_string().contains("not supported yet"), "{answer}");
    // One vector is all that an object may have in a field.
    let two = json!({ "a": { "v": [to, to] } });
    assert_eq!(api.call("PUT", "/i/_doc/1", two).await.0, 400);
    // A field of the documents is not one of their objects, or the other way
    // round.
    api.ok("PUT", "/i/_doc/1?refresh=true", json!({ "a": { "v": to } })).await;
    let bare = json!({ "query": { "knn": knn(json!({})) } });
    assert_eq!(api.found("/i", &bare).await, []);
}
