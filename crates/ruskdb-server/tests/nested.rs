//! Nested objects in searches. The answers written out here are those of
//! Elasticsearch 9.6.

mod common;
#[path = "nested/levels.rs"]
mod levels;
#[path = "nested/names.rs"]
mod names;
#[path = "nested/shown.rs"]
mod shown;

use std::collections::BTreeMap;

use common::Api;
use serde_json::{Value, json};

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % limit
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len() as u64) as usize]
    }
}

fn fields() -> Value {
    json!({
        "k": { "type": "keyword" }, "n": { "type": "long" },
        "items": { "type": "nested", "properties": {
            "k": { "type": "keyword" }, "n": { "type": "long" },
            "parts": { "type": "nested", "properties": {
                "k": { "type": "keyword" }, "n": { "type": "long" },
            } },
        } },
        "paid": { "type": "nested", "properties": { "k": { "type": "keyword" }, "n": { "type": "long" } } },
    })
}

/// The nested objects by path, from what is around them.
const BELOW: [(&str, &[&str]); 4] = [
    ("", &["items", "paid", "items.parts"]),
    ("items", &["items.parts"]),
    ("items.parts", &[]),
    ("paid", &[]),
];

fn object(random: &mut Random, path: &str) -> Value {
    let mut object = json!({});
    if random.below(5) > 0 {
        object["k"] = random.pick(&["a", "b", "c"]).into();
    }
    if random.below(5) > 0 {
        object["n"] = random.below(10).into();
    }
    let inside: &[&str] = match path {
        "" => &["items", "paid"],
        "items" => &["parts"],
        _ => &[],
    };
    for name in inside {
        let path = if path.is_empty() { name.to_string() } else { format!("{path}.{name}") };
        let objects: Vec<Value> = (0..random.below(4)).map(|_| object_of(random, &path)).collect();
        match objects.len() {
            0 => {}
            1 => object[*name] = objects[0].clone(),
            _ => object[*name] = objects.into(),
        }
    }
    object
}

fn object_of(random: &mut Random, path: &str) -> Value {
    object(random, path)
}

fn objects<'a>(object: &'a Value, path: &str) -> Vec<&'a Value> {
    let mut found = vec![object];
    for name in path.split('.') {
        found = found
            .into_iter()
            .flat_map(|object| match &object[name] {
                Value::Array(items) => items.iter().collect(),
                Value::Null => Vec::new(),
                one => vec![one],
            })
            .collect();
    }
    found
}

fn query(random: &mut Random, path: &str, depth: u32) -> Value {
    let field = |name: &str| if path.is_empty() { name.to_string() } else { format!("{path}.{name}") };
    let below = BELOW.iter().find(|(of, _)| *of == path).unwrap().1;
    match random.below(if depth == 0 { 3 } else { 8 }) {
        0 => json!({ "constant_score": {
            "filter": { "term": { field("k"): random.pick(&["a", "b", "c"]) } }, "boost": 1 + random.below(4),
        } }),
        1 => json!({ "range": { field("n"): { "gte": random.below(10) } } }),
        2 => json!({ "exists": { "field": field("n") } }),
        3..=5 if !below.is_empty() => {
            let path = random.pick(below);
            json!({ "nested": {
                "path": path, "query": query(random, path, depth - 1),
                "score_mode": random.pick(&["avg", "max", "min", "sum", "none"]),
            } })
        }
        _ => {
            let mut clauses = json!({});
            for kind in ["must", "should", "filter", "must_not"] {
                if random.below(2) == 0 {
                    // For others, debug builds of tantivy trip over its own
                    // assertions, nested or not.
                    let depth = if kind == "must_not" { 0 } else { depth - 1 };
                    clauses[kind] = (0..=random.below(2)).map(|_| query(random, path, depth)).collect();
                }
            }
            json!({ "bool": clauses })
        }
    }
}

/// The score of an object, which is at `path`, if it matches.
fn score(query: &Value, path: &str, object: &Value) -> Option<f64> {
    let (kind, body) = query.as_object().unwrap().iter().next().unwrap();
    let own = |field: &str| &object[field.rsplit('.').next().unwrap()];
    match kind.as_str() {
        "constant_score" => {
            let (field, word) = body["filter"]["term"].as_object().unwrap().iter().next().unwrap();
            (own(field) == word).then(|| body["boost"].as_f64().unwrap())
        }
        "range" => {
            let (field, range) = body.as_object().unwrap().iter().next().unwrap();
            (own(field).as_u64()? >= range["gte"].as_u64().unwrap()).then_some(1.0)
        }
        "exists" => (!own(body["field"].as_str().unwrap()).is_null()).then_some(1.0),
        "nested" => {
            let inner = body["path"].as_str().unwrap();
            let from_here = if path.is_empty() { inner } else { &inner[path.len() + 1..] };
            let scores: Vec<f64> =
                objects(object, from_here).iter().filter_map(|o| score(&body["query"], inner, o)).collect();
            let sum: f64 = scores.iter().sum();
            let first = *scores.first()?;
            Some(match body["score_mode"].as_str().unwrap() {
                "avg" => sum / scores.len() as f64,
                "max" => scores.iter().copied().fold(first, f64::max),
                "min" => scores.iter().copied().fold(first, f64::min),
                "sum" => sum,
                _ => 0.0,
            })
        }
        _ => {
            let all = |kind: &str| -> Vec<Option<f64>> {
                let clauses = body[kind].as_array().into_iter().flatten();
                clauses.map(|query| score(query, path, object)).collect()
            };
            if all("must_not").iter().any(Option::is_some) || all("filter").iter().any(Option::is_none) {
                return None;
            }
            let must: Option<Vec<f64>> = all("must").into_iter().collect();
            let should: Vec<f64> = all("should").into_iter().flatten().collect();
            let optional = !body["must"].is_null() || !body["filter"].is_null() || body["should"].is_null();
            if should.is_empty() && !optional {
                return None;
            }
            // Without any clause it is the same as `match_all`.
            let base = if body.as_object().unwrap().is_empty() { 1.0 } else { 0.0 };
            Some(base + must?.iter().sum::<f64>() + should.iter().sum::<f64>())
        }
    }
}

/// Where an object is: the number of its document, then its place in each
/// list on the way to it.
type Place = Vec<usize>;

/// The objects at `path` in all documents, with where they are.
fn located<'a>(documents: &[&'a Value], path: &str) -> Vec<(Place, &'a Value)> {
    let mut found: Vec<(Place, &Value)> =
        documents.iter().enumerate().map(|(at, document)| (vec![at], *document)).collect();
    for name in path.split('.').filter(|name| !name.is_empty()) {
        let inside = |(place, object): (Place, &'a Value)| {
            let objects = objects(object, name).into_iter().enumerate();
            objects.map(|(at, object)| ([&place[..], &[at]].concat(), object)).collect::<Vec<_>>()
        };
        found = found.into_iter().flat_map(inside).collect();
    }
    found
}

fn depth_of(path: &str) -> usize {
    path.split('.').filter(|name| !name.is_empty()).count() + 1
}

/// Aggregations for what is at `path`, up to `depth` of them in each other.
fn aggregation(random: &mut Random, path: &str, depth: u32) -> Value {
    let field = |name: &str| if path.is_empty() { name.to_string() } else { format!("{path}.{name}") };
    let below = BELOW.iter().find(|(of, _)| *of == path).unwrap().1;
    let mut aggs = json!({ "sum": { "sum": { "field": field("n") } } });
    if depth == 0 {
        return aggs;
    }
    let (body, path) = match random.below(6) {
        0 | 1 if !below.is_empty() => {
            let path = random.pick(below);
            (json!({ "nested": { "path": path } }), path)
        }
        2 | 3 if !path.is_empty() => match (path, random.below(2)) {
            ("items.parts", 0) => (json!({ "reverse_nested": { "path": "items" } }), "items"),
            _ => (json!({ "reverse_nested": {} }), ""),
        },
        4 => (json!({ "filter": { "range": { field("n"): { "gte": random.below(8) } } } }), path),
        _ => (json!({ "terms": { "field": field("k"), "order": { "_key": "asc" } } }), path),
    };
    aggs["down"] = body;
    aggs["down"]["aggs"] = aggregation(random, path, depth - 1);
    aggs
}

/// What `aggs` have to say about the objects at `path` in `places`.
fn aggregated(aggs: &Value, documents: &[&Value], path: &str, places: &[Place]) -> Value {
    let own = |field: &str| field.rsplit('.').next().unwrap().to_string();
    let all = located(documents, path);
    let here: Vec<&(Place, &Value)> = all.iter().filter(|(place, _)| places.contains(place)).collect();
    let sum: f64 = here.iter().filter_map(|(_, object)| object["n"].as_f64()).sum();
    let mut answer = json!({ "sum": { "value": sum } });
    let down = &aggs["down"];
    if down.is_null() {
        return answer;
    }
    let bucket = |path: &str, places: &[Place]| {
        let mut bucket = aggregated(&down["aggs"], documents, path, places);
        bucket["doc_count"] = places.len().into();
        bucket
    };
    answer["down"] = if let Some(inner) = down["nested"]["path"].as_str() {
        let depth = depth_of(path);
        let inside = located(documents, inner).into_iter().map(|(place, _)| place);
        bucket(inner, &inside.filter(|place| places.contains(&place[..depth].to_vec())).collect::<Vec<_>>())
    } else if down["reverse_nested"].is_object() {
        let outer = down["reverse_nested"]["path"].as_str().unwrap_or("");
        let mut around: Vec<Place> = places.iter().map(|place| place[..depth_of(outer)].to_vec()).collect();
        around.sort();
        around.dedup();
        bucket(outer, &around)
    } else if let Some(range) = down["filter"]["range"].as_object() {
        let least = range.values().next().unwrap()["gte"].as_u64().unwrap();
        let count = |(_, object): &&&(Place, &Value)| object["n"].as_u64().is_some_and(|n| n >= least);
        bucket(path, &here.iter().filter(count).map(|(place, _)| place.clone()).collect::<Vec<_>>())
    } else {
        assert_eq!(own(down["terms"]["field"].as_str().unwrap()), "k");
        let mut words: BTreeMap<&str, Vec<Place>> = BTreeMap::new();
        for (place, object) in here.iter().filter_map(|(place, object)| Some((place, object["k"].as_str()?)))
        {
            words.entry(object).or_default().push(place.clone());
        }
        let buckets = words.iter().map(|(word, places)| {
            let mut bucket = bucket(path, places);
            bucket["key"] = (*word).into();
            bucket
        });
        json!({ "doc_count_error_upper_bound": 0, "sum_other_doc_count": 0, "buckets": buckets.collect::<Vec<_>>() })
    };
    answer
}

/// By a number of the objects at some path.
fn order(random: &mut Random) -> Value {
    let path = random.pick(&["items", "paid", "items.parts"]);
    let mut nested = json!({ "path": path });
    if random.below(2) == 0 {
        nested["filter"] = json!({ "range": { format!("{path}.n"): { "gte": random.below(8) } } });
    }
    if random.below(3) == 0 {
        nested["max_children"] = random.below(4).into();
    }
    let mode = random.pick(&["min", "max", "sum", "avg"]);
    json!({ format!("{path}.n"): {
        "order": random.pick(&["asc", "desc"]), "mode": mode, "nested": nested, "numeric_type": "double",
        "missing": -1,
    } })
}

/// What a document is sorted by.
fn sorted_by(order: &Value, document: &Value) -> f64 {
    let options = order.as_object().unwrap().values().next().unwrap();
    let nested = &options["nested"];
    let filter = nested["filter"]["range"].as_object();
    let least = filter.map(|range| range.values().next().unwrap()["gte"].as_u64().unwrap());
    let most = nested["max_children"].as_u64().map_or(usize::MAX, |most| most as usize);
    let counted = objects(document, nested["path"].as_str().unwrap())
        .into_iter()
        .filter(|object| least.is_none_or(|least| object["n"].as_u64().is_some_and(|n| n >= least)));
    // An object without a value is none of the children.
    let values: Vec<f64> = counted.filter_map(|object| object["n"].as_f64()).take(most).collect();
    let sum: f64 = values.iter().sum();
    match options["mode"].as_str().unwrap() {
        _ if values.is_empty() => -1.0,
        "min" => values.iter().copied().fold(f64::MAX, f64::min),
        "max" => values.iter().copied().fold(f64::MIN, f64::max),
        "sum" => sum,
        _ => sum / values.len() as f64,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_find_what_trying_each_object_finds() {
    for seed in [3, 2026] {
        let mut random = Random(seed);
        let api = Api::new();
        api.ok("PUT", "/o", json!({ "mappings": { "properties": fields() } })).await;
        let mut documents = BTreeMap::new();
        for round in 0..5 {
            for _ in 0..12 {
                let id = random.below(50).to_string();
                if random.below(5) == 0 {
                    let path = format!("/o/_doc/{id}?refresh");
                    api.call("DELETE", &path, Value::Null).await;
                    documents.remove(&id);
                } else {
                    let document = object(&mut random, "");
                    api.ok("PUT", &format!("/o/_doc/{id}?refresh"), document.clone()).await;
                    documents.insert(id, document);
                }
            }
            if round == 3 {
                api.ok("POST", "/o/_forcemerge?max_num_segments=1", Value::Null).await;
            }
            for _ in 0..40 {
                let query = query(&mut random, "", 3);
                let wanted: BTreeMap<&str, f64> = documents
                    .iter()
                    .filter_map(|(id, document)| Some((id.as_str(), score(&query, "", document)?)))
                    .collect();
                let answer = api.ok("POST", "/o/_search", json!({ "query": query, "size": 100 })).await;
                let hits = answer["hits"]["hits"].as_array().unwrap();
                let found: BTreeMap<&str, f64> = hits
                    .iter()
                    .map(|hit| (hit["_id"].as_str().unwrap(), hit["_score"].as_f64().unwrap()))
                    .collect();
                assert!(found.keys().eq(wanted.keys()), "{query}: {found:?} for {wanted:?}");
                let close = found.values().zip(wanted.values()).all(|(a, b)| (a - b).abs() < 1e-4);
                assert!(close, "{query}: {found:?} for {wanted:?}");
                // As a filter as well, which goes another way.
                let count = api.ok("POST", "/o/_count", json!({ "query": query })).await;
                assert_eq!(count["count"], wanted.len(), "{query}");

                let (order, aggs) = (order(&mut random), aggregation(&mut random, "", 5));
                let body = json!({ "query": query, "size": 100, "sort": order, "aggs": aggs });
                let answer = api.ok("POST", "/o/_search", body).await;
                let hits = answer["hits"]["hits"].as_array().unwrap();
                let sorted: Vec<f64> = hits.iter().map(|hit| hit["sort"][0].as_f64().unwrap()).collect();
                let by_hand = |hit: &Value| sorted_by(&order, &documents[hit["_id"].as_str().unwrap()]);
                assert_eq!(sorted, hits.iter().map(by_hand).collect::<Vec<_>>(), "{order}");
                let descending = order.to_string().contains("desc");
                assert!(sorted.is_sorted_by(|a, b| if descending { a >= b } else { a <= b }), "{order}");
                let matching: Vec<&Value> = wanted.keys().map(|id| &documents[*id]).collect();
                let places: Vec<Place> = (0..matching.len()).map(|at| vec![at]).collect();
                assert_eq!(answer["aggregations"], aggregated(&aggs, &matching, "", &places), "{aggs}");
            }
        }
    }
}

async fn shop() -> Api {
    let api = Api::new();
    let properties = json!({
        "n": { "type": "long" },
        "items": { "type": "nested", "properties": {
            "q": { "type": "long" }, "t": { "type": "text" }, "kw": { "type": "keyword" },
            "parts": { "type": "nested", "properties": { "p": { "type": "keyword" }, "w": { "type": "long" } } },
            "o": { "properties": { "z": { "type": "nested", "properties": { "y": { "type": "keyword" } } } } },
        } },
    });
    api.ok("PUT", "/s", json!({ "mappings": { "properties": properties } })).await;
    for (id, document) in [
        json!({ "n": 1, "items": [
            { "q": 1, "t": "red fox", "kw": "a", "parts": [{ "p": "x", "w": 1 }, { "p": "y", "w": 2 }] },
            { "q": 2, "t": "red red dog", "kw": "b", "o": { "z": [{ "y": "1" }, { "y": "2" }] } },
            { "q": 3, "t": "blue fox", "kw": "c", "parts": { "p": "x", "w": 3 } },
        ] }),
        json!({ "n": 2, "items": { "q": 5, "t": "red", "kw": ["d", "e"] } }),
        json!({ "n": 3 }),
    ]
    .into_iter()
    .enumerate()
    {
        api.ok("PUT", &format!("/s/_doc/{id}?refresh"), document).await;
    }
    api
}

/// The hits of a section as places with something of each.
fn places(section: &Value, of: &str) -> Vec<Value> {
    fn place(nested: &Value) -> String {
        let here = format!("{}/{}", nested["field"].as_str().unwrap(), nested["offset"]);
        if nested["_nested"].is_null() { here } else { format!("{here} {}", place(&nested["_nested"])) }
    }
    let hits = section["hits"]["hits"].as_array().unwrap();
    hits.iter().map(|hit| json!([place(&hit["_nested"]), hit.pointer(of).unwrap_or(&Value::Null)])).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn hits_show_the_objects_that_matched() {
    let api = shop().await;
    let search = async |query: Value| {
        let body = json!({ "query": query, "sort": ["n"], "_source": false });
        api.ok("POST", "/s/_search", body).await["hits"]["hits"].as_array().unwrap().clone()
    };
    let red = |inner_hits: Value| json!({ "nested": { "path": "items", "query": { "match": { "items.t": "red" } }, "inner_hits": inner_hits } });
    let hits = search(red(json!({}))).await;
    assert_eq!(hits.len(), 2);
    let section = &hits[0]["inner_hits"]["items"];
    assert_eq!(section["hits"]["total"], json!({ "value": 2, "relation": "eq" }));
    assert_eq!(section["hits"]["max_score"], section["hits"]["hits"][0]["_score"]);
    assert_eq!(places(section, "/_source/q"), [json!(["items/1", 2]), json!(["items/0", 1])]);
    assert_eq!(section["hits"]["hits"][0]["_id"], "0");

    // By a field, from the second on, with what is asked for of each.
    let hits = search(red(json!({
        "name": "mine", "sort": [{ "items.q": "desc" }], "from": 1, "_source": ["items.kw"],
        "docvalue_fields": ["items.q"], "highlight": { "fields": { "items.t": {} } },
    })))
    .await;
    let section = &hits[0]["inner_hits"]["mine"];
    assert_eq!(section["hits"]["total"]["value"], 2);
    let hit = &section["hits"]["hits"][0];
    assert_eq!(hit["_nested"], json!({ "field": "items", "offset": 0 }));
    assert_eq!((&hit["_source"], &hit["sort"]), (&json!({ "kw": "a" }), &json!([1])));
    assert_eq!(hit["fields"], json!({ "items.q": [1] }));
    assert_eq!(hit["highlight"], json!({ "items.t": ["<em>red</em> fox"] }));
    assert_eq!(hits[1]["inner_hits"]["mine"]["hits"]["hits"], json!([]));

    // Objects in objects: by themselves, and in those around them.
    let x = |inner_hits: Value| {
        let mut nested = json!({ "path": "items.parts", "query": { "term": { "items.parts.p": "x" } } });
        nested["inner_hits"] = inner_hits;
        json!({ "nested": nested })
    };
    let hits = search(x(json!({}))).await;
    let found = places(&hits[0]["inner_hits"]["items.parts"], "/_source/w");
    assert_eq!(found, [json!(["items/0 parts/0", 1]), json!(["items/2 parts/0", 3])]);
    let around =
        json!({ "nested": { "path": "items", "query": x(json!({ "name": "p" })), "inner_hits": {} } });
    let hits = search(around).await;
    let items = &hits[0]["inner_hits"]["items"]["hits"]["hits"];
    let found = places(&items[1]["inner_hits"]["p"], "/_source/w");
    assert_eq!(found, [json!(["items/2 parts/0", 3])]);

    // Names belong to the objects, and what must not be there is not shown.
    let named = json!({ "nested": {
        "path": "items", "inner_hits": {},
        "query": { "bool": { "should": [
            { "term": { "items.kw": { "value": "a", "_name": "first" } } },
            { "range": { "items.q": { "gte": 3, "_name": "many" } } },
        ] } },
    } });
    let hits = search(named).await;
    assert!(hits[0]["matched_queries"].is_null());
    let mut found = places(&hits[0]["inner_hits"]["items"], "/matched_queries");
    found.sort_by_key(Value::to_string);
    assert_eq!(found, [json!(["items/0", ["first"]]), json!(["items/2", ["many"]])]);
    let hits = search(json!({ "bool": { "must_not": red(json!({})) } })).await;
    assert_eq!((hits.len(), &hits[0]["inner_hits"]), (1, &Value::Null));
}

#[tokio::test(flavor = "multi_thread")]
async fn retrievers_show_the_objects_that_matched() {
    let api = shop().await;
    let red = json!({ "nested": {
        "path": "items",
        "query": { "match": { "items.t": { "query": "red", "_name": "word" } } },
        "inner_hits": { "_source": false, "highlight": { "fields": { "items.t": {} } } },
    } });
    let shown = async |body: Value| {
        let answer = api.ok("POST", "/s/_search", body).await;
        let hits = answer["hits"]["hits"].as_array().unwrap().clone();
        hits.iter().map(|hit| (hit["_id"].clone(), hit["inner_hits"].clone())).collect::<Vec<_>>()
    };
    let expected = shown(json!({ "query": red })).await;
    let marked = "/items/hits/hits/0/highlight/items.t/0";
    let marked: Vec<_> = expected.iter().map(|(_, sections)| sections.pointer(marked).unwrap()).collect();
    assert_eq!(marked, ["<em>red</em>", "<em>red</em> <em>red</em> dog"]);
    let standard = json!({ "standard": { "query": red } });
    let again = json!({ "window_size": 5, "query": { "rescore_query": { "match_all": {} } } });
    let rescored = json!({ "rescorer": { "retriever": standard, "rescore": again } });
    for retriever in [&standard, &rescored] {
        assert_eq!(shown(json!({ "retriever": retriever })).await, expected, "{retriever}");
    }
    let everything = json!({ "standard": { "query": { "match_all": {} }, "_name": "all" } });
    let merged = json!({ "rrf": { "retrievers": [standard, everything] } });
    let (with, without): (Vec<_>, Vec<_>) = shown(json!({ "retriever": merged }))
        .await
        .into_iter()
        .partition(|(_, sections)| sections["items"]["hits"]["hits"] != json!([]));
    assert!(with.len() == 2 && with.iter().all(|hit| expected.contains(hit)), "{with:?}");
    assert!(!without.is_empty());
    let twice = json!({ "retriever": { "rrf": { "retrievers": [standard, standard] } } });
    let (status, answer) = api.call("POST", "/s/_search", twice).await;
    assert!(status == 400 && answer.to_string().contains("already contains an entry"), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_show_the_version_of_their_document() {
    let api = shop().await;
    let document = json!({ "n": 2, "items": { "q": 5, "parts": { "p": "x", "w": 7 } } });
    let written = api.ok("PUT", "/s/_doc/1?refresh", document).await;
    let (version, seq_no) = (&written["_version"], &written["_seq_no"]);
    assert_eq!(version, 2);
    let asked = json!({ "version": true, "docvalue_fields": ["_seq_no"], "fields": ["_version", "_id"] });
    let check = |hit: &Value| {
        let fields = json!({ "_seq_no": [seq_no], "_version": [version], "_id": ["1"] });
        assert_eq!((&hit["_version"], &hit["fields"]), (version, &fields), "{hit}");
        assert!(hit["_seq_no"].is_null(), "{hit}");
    };
    let x = json!({ "nested": {
        "path": "items.parts", "query": { "term": { "items.parts.p": "x" } }, "inner_hits": asked,
    } });
    let both = json!({ "nested": { "path": "items", "query": x, "inner_hits": asked } });
    let mut top = asked.clone();
    top["_source"] = false.into();
    // The version of the hit itself is not asked for, only that of what is
    // in it.
    let body = json!({
        "query": { "bool": { "must": both, "filter": { "term": { "n": 2 } } } },
        "aggs": { "items": { "nested": { "path": "items" }, "aggs": { "top": { "top_hits": top } } } },
    });
    let answer = api.ok("POST", "/s/_search", body).await;
    let hit = &answer["hits"]["hits"][0];
    assert!(hit["_version"].is_null(), "{hit}");
    let object = &hit["inner_hits"]["items"]["hits"]["hits"][0];
    check(object);
    check(&object["inner_hits"]["items.parts"]["hits"]["hits"][0]);
    check(&answer["aggregations"]["items"]["top"]["hits"]["hits"][0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_asked_is_refused() {
    let api = shop().await;
    let all = || json!({ "match_all": {} });
    for (nested, status, reason) in [
        (json!({ "path": "items" }), 400, "[nested] requires 'query' field"),
        (json!({ "query": all() }), 400, "[nested] requires 'path' field"),
        (
            json!({ "path": "items", "query": all(), "score_mode": "most" }),
            400,
            "No score mode for child query [most] found",
        ),
        (json!({ "path": "n", "query": all() }), 400, "[nested] failed to find nested object under path [n]"),
        (
            json!({ "path": "items", "query": all(), "inner_hits": { "size": 101 } }),
            400,
            "Inner result window is too large",
        ),
        (
            json!({ "path": "items", "query": all(), "inner_hits": { "seq_no_primary_term": true } }),
            400,
            "sequence numbers",
        ),
        (
            json!({ "path": "items", "query": all(), "wrong": 1 }),
            400,
            "[nested] query does not support [wrong]",
        ),
    ] {
        let (found, answer) = api.call("POST", "/s/_search", json!({ "query": { "nested": nested } })).await;
        assert_eq!(found, status, "{nested}: {answer}");
        assert!(answer.to_string().contains(reason), "{nested}: {answer}");
    }
    let twice = json!({ "nested": { "path": "items", "query": all(), "inner_hits": {} } });
    for body in [
        json!({ "query": { "bool": { "must": [twice, twice] } } }),
        json!({ "query": twice, "post_filter": twice }),
    ] {
        let (status, answer) = api.call("POST", "/s/_search", body).await;
        assert_eq!(status, 400, "{answer}");
        assert!(answer.to_string().contains("already contains an entry for key [items]"), "{answer}");
    }
    let unmapped = json!({ "nested": { "path": "none", "query": all(), "ignore_unmapped": true } });
    let answer = api.ok("POST", "/s/_search", json!({ "query": unmapped })).await;
    assert_eq!(answer["hits"]["total"]["value"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_have_the_id_of_their_document() {
    let api = shop().await;
    let count = async |query: Value| {
        let nested = |query: &Value| json!({ "nested": { "path": "items", "query": query } });
        let body = json!({ "size": 0, "query": nested(&query), "aggs": { "items": {
            "nested": { "path": "items" }, "aggs": { "all": { "filter": query } },
        } } });
        let answer = api.ok("POST", "/s/_search", body).await;
        (
            answer["hits"]["total"]["value"].clone(),
            answer["aggregations"]["items"]["all"]["doc_count"].clone(),
        )
    };
    for query in [
        json!({ "ids": { "values": ["0", "2", "none"] } }),
        json!({ "term": { "_id": "0" } }),
        json!({ "terms": { "_id": ["0", "2"] } }),
        json!({ "match": { "_id": "0" } }),
        json!({ "query_string": { "query": "_id:0" } }),
        json!({ "simple_query_string": { "query": "0", "fields": ["_id"] } }),
        json!({ "multi_match": { "query": "0", "fields": ["_id"] } }),
        json!({ "multi_match": { "query": "0", "fields": ["_id"], "type": "phrase" } }),
        json!({ "bool": { "must_not": { "ids": { "values": ["1"] } } } }),
        json!({ "nested": { "path": "items.parts", "query": { "ids": { "values": ["0"] } } } }),
    ] {
        let objects = if query["nested"].is_null() { 3 } else { 2 };
        assert_eq!(count(query.clone()).await, (json!(1), json!(objects)), "{query}");
    }
    assert_eq!(count(json!({ "ids": { "values": ["none"] } })).await, (json!(0), json!(0)));
}

#[tokio::test(flavor = "multi_thread")]
async fn aggregations_and_sorting_by_objects() {
    let api = shop().await;
    let ask = async |body: Value| api.call("POST", "/s/_search", body).await;
    let items =
        |aggs: Value| json!({ "size": 0, "aggs": { "i": { "nested": { "path": "items" }, "aggs": aggs } } });

    // Objects as hits, with their place, and what is around them.
    let hits = json!({ "top_hits": { "size": 1, "sort": [{ "items.q": "desc" }], "_source": ["items.q"] } });
    let words = json!({ "terms": { "field": "items.kw" }, "aggs": {
        "h": hits, "back": { "reverse_nested": {}, "aggs": { "n": { "max": { "field": "n" } } } },
    } });
    let (_, answer) = ask(items(json!({ "w": words }))).await;
    let inside = &answer["aggregations"]["i"];
    assert_eq!(inside["doc_count"], 4);
    let last = &inside["w"]["buckets"][4];
    assert_eq!((&last["key"], &last["back"]["n"]["value"]), (&json!("e"), &json!(2.0)), "{answer}");
    let hit = &last["h"]["hits"]["hits"][0];
    assert_eq!((&hit["_id"], &hit["_nested"]), (&json!("1"), &json!({ "field": "items", "offset": 0 })));
    assert_eq!((&hit["_source"], &hit["sort"]), (&json!({ "q": 5 }), &json!([5])));

    let page = json!({ "composite": {
        "size": 2, "sources": [{ "q": { "terms": { "field": "items.q" } } }], "after": { "q": 1 },
    } });
    let (_, answer) = ask(items(json!({ "c": page }))).await;
    let page = &answer["aggregations"]["i"]["c"];
    assert_eq!(page["after_key"], json!({ "q": 3 }), "{answer}");
    assert_eq!(page["buckets"][0], json!({ "key": { "q": 2 }, "doc_count": 1 }));

    // What is in objects that do not count does not count either.
    let nested = json!({
        "path": "items", "filter": { "range": { "items.q": { "gte": 2 } } }, "nested": { "path": "items.parts" },
    });
    let (_, answer) = ask(json!({ "sort": [{ "items.parts.w": { "nested": nested } }] })).await;
    let sorted: Vec<&Value> =
        answer["hits"]["hits"].as_array().unwrap().iter().map(|hit| &hit["sort"][0]).collect();
    assert_eq!(sorted, [&json!(3), &json!(i64::MAX), &json!(i64::MAX)], "{answer}");

    // They are weighed against all documents, not against all objects.
    let red = json!({ "filter": { "match": { "items.t": "red" } }, "aggs": {
        "s": { "significant_terms": { "field": "items.kw", "min_doc_count": 1 } },
    } });
    let (_, answer) = ask(items(json!({ "red": red }))).await;
    let red = &answer["aggregations"]["i"]["red"]["s"];
    assert_eq!((&red["doc_count"], &red["bg_count"]), (&json!(3), &json!(3)), "{answer}");

    let back = |path: &str| items(json!({ "r": { "reverse_nested": { "path": path } } }));
    let sort = |by: Value| json!({ "sort": [{ "items.q": by }] });
    for (body, reason) in [
        (back("items.parts"), "is not a parent of the current nested scope [items]"),
        (
            json!({ "aggs": { "r": { "reverse_nested": {} } } }),
            "can only be used inside a [nested] aggregation",
        ),
        (json!({ "aggs": { "i": { "nested": {} } } }), "Missing [path] field for nested aggregation [i]"),
        (items(json!({ "s": { "significant_text": { "field": "items.t" } } })), "is not supported yet"),
        (
            sort(json!("asc")),
            "it is mandatory to set the [nested] context on the nested sort field: [items.q].",
        ),
        (sort(json!({ "nested": { "path": "none" } })), "failed to find nested object under path [none]"),
        (sort(json!({ "nested": { "path": "items", "wrong": 1 } })), "unknown field name [wrong]"),
        (sort(json!({ "nested": { "path": "items" }, "mode": "median" })), "Unsupported sort mode: MEDIAN"),
    ] {
        let (status, answer) = ask(body.clone()).await;
        assert_eq!(status, 400, "{body}: {answer}");
        assert!(answer.to_string().contains(reason), "{body}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_stand_for_several_but_objects_do_not() {
    let api = shop().await;
    let document =
        json!({ "n": 7, "_doc_count": 5, "items": [{ "kw": "many", "q": 1 }, { "kw": "many", "q": 2 }] });
    assert_eq!(api.call("PUT", "/s/_doc/many?refresh=true", document).await.0, 201);
    let back = json!({ "reverse_nested": {}, "aggs": {
        "n": { "terms": { "field": "n" } }, "sum": { "sum": { "field": "n" } },
    } });
    let body = json!({
        "size": 0, "query": { "ids": { "values": ["many"] } },
        "aggs": { "n": { "terms": { "field": "n" }, "aggs": {
            "i": { "nested": { "path": "items" }, "aggs": {
                "w": { "terms": { "field": "items.kw" }, "aggs": { "back": back } },
            } },
        } } },
    });
    let (_, answer) = api.call("POST", "/s/_search", body).await;
    let outer = &answer["aggregations"]["n"]["buckets"][0];
    let word = &outer["i"]["w"]["buckets"][0];
    let counts = [outer, &outer["i"], word, &word["back"], &word["back"]["n"]["buckets"][0]];
    assert_eq!(counts.map(|bucket| bucket["doc_count"].as_u64()), [5, 2, 2, 5, 5].map(Some), "{answer}");
    assert_eq!(word["back"]["sum"]["value"], 7.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_fields_that_objects_have_are_filled() {
    let api = shop().await;
    let told = async || {
        let path = "/s/_field_caps?fields=*&filters=-metadata&include_empty_fields=false";
        let (_, answer) = api.call("GET", path, Value::Null).await;
        answer["fields"].as_object().unwrap().keys().cloned().collect::<Vec<_>>().join(" ")
    };
    let more = json!({ "properties": {
        "none": { "type": "nested", "properties": { "x": { "type": "long" } } },
        "items": { "type": "nested", "properties": { "new": { "type": "long" } } },
    } });
    api.ok("PUT", "/s/_mapping", more).await;
    let filled = "items items.kw items.o items.o.z items.o.z.y items.parts items.parts.p items.parts.w items.q \
                  items.t n";
    assert_eq!(told().await, filled);
    api.ok("PUT", "/s/_doc/new?refresh", json!({ "none": { "x": 1 } })).await;
    assert_eq!(told().await, format!("{filled} none none.x"));

    let (_, usage) = api.call("GET", "/s/_disk_usage", Value::Null).await;
    let sizes =
        |name: &str| usage["fields"].as_array().unwrap().iter().find(|row| row["field"] == name).cloned();
    let (of_text, of_number) = (sizes("items.t").unwrap(), sizes("items.parts.w").unwrap());
    assert!(of_text["postings"].as_u64() > Some(0) && of_number["columns"].as_u64() > Some(0), "{usage}");
}

#[tokio::test(flavor = "multi_thread")]
async fn hits_show_words_of_their_objects() {
    let api = shop().await;
    let marked = async |query: Value, fields: Value| {
        let body = json!({ "query": query, "sort": ["n"], "highlight": { "fields": fields } });
        let answer = api.ok("POST", "/s/_search", body).await;
        let hits = answer["hits"]["hits"].as_array().unwrap();
        hits.iter().map(|hit| hit["highlight"].clone()).collect::<Vec<_>>()
    };
    let inside = |query: Value| json!({ "nested": { "path": "items", "query": query } });
    let phrase = json!({ "match_phrase": { "items.t": "red fox" } });
    let both = json!({ "bool": { "must": [phrase, { "term": { "items.kw": "a" } }] } });

    // Nobody knows which object a word is in, so each counts by itself.
    let found = marked(inside(both.clone()), json!({ "*": {} })).await;
    let red_fox = json!(["<em>red</em> <em>fox</em>"]);
    assert_eq!(found, [json!({ "items.kw": ["<em>a</em>"], "items.t": red_fox })]);
    let deeper =
        json!({ "nested": { "path": "items.parts", "query": { "term": { "items.parts.p": "x" } } } });
    let found = marked(inside(deeper), json!({ "items.parts.p": {} })).await;
    assert_eq!(found, [json!({ "items.parts.p": ["<em>x</em>", "<em>x</em>"] })]);
    let everywhere = json!({ "items.t": { "require_field_match": false } });
    let found = marked(inside(json!({ "term": { "items.kw": "red" } })), everywhere.clone()).await;
    assert!(found.is_empty());
    let any = json!({ "bool": { "should": [
        inside(json!({ "term": { "items.kw": "blue" } })), { "match_all": {} },
    ] } });
    let found = marked(any, everywhere).await;
    assert_eq!(found, [json!({ "items.t": ["<em>blue</em> fox"] }), Value::Null, Value::Null]);

    // A query for the fragments alone need not say what objects it is about.
    let own = |query: &Value| json!({ "items.t": { "highlight_query": query } });
    let found = marked(json!({ "match_all": {} }), own(&phrase)).await;
    assert_eq!(found, [json!({ "items.t": ["<em>red fox</em>"] }), Value::Null, Value::Null]);
    let found = marked(json!({ "match_all": {} }), own(&both)).await;
    assert_eq!(found, [Value::Null, Value::Null, Value::Null]);
}

/// What is the same for a document and for the only object in it has to count
/// the same, and so have points that are spread over objects.
#[tokio::test(flavor = "multi_thread")]
async fn features_and_distances_count_as_in_documents() {
    let api = Api::new();
    let fields = json!({
        "s": { "type": "sparse_vector" }, "f": { "type": "rank_feature" }, "g": { "type": "geo_point" },
    });
    let mut properties = fields.clone();
    properties["o"] = json!({ "type": "nested", "properties": fields });
    properties["n"] = json!({ "type": "long" });
    api.ok("PUT", "/f", json!({ "mappings": { "properties": properties } })).await;
    let mut random = Random(11);
    for n in 0..24 {
        let mut tokens = json!({ "common": 1.5 });
        for _ in 0..random.below(4) {
            tokens[format!("t{}", random.below(9))] = json!(random.below(16) as f64 / 4.0 + 0.25);
        }
        let points: Vec<Value> = (0..3)
            .map(|_| json!([random.below(300) as f64 - 150.0, random.below(120) as f64 - 60.0]))
            .collect();
        let object = json!({ "s": tokens, "f": random.below(80) as f64 / 4.0 + 0.25, "g": points[..2] });
        let mut document = object.clone();
        document["n"] = n.into();
        document["g"] = json!(points);
        document["o"] = json!([object, { "g": points[2] }]);
        api.ok("PUT", &format!("/f/_doc/{n}{}", if n % 8 == 7 { "?refresh" } else { "" }), document).await;
    }
    let found = async |body: Value| {
        let answer = api.ok("POST", "/f/_search", body).await;
        let hits = answer["hits"]["hits"].as_array().unwrap();
        hits.iter().map(|hit| json!([hit["_id"], hit["sort"]])).collect::<Vec<_>>()
    };
    let sparse = |field: &str| {
        json!({ "sparse_vector": {
            "field": field, "query_vector": { "common": 0.1, "t1": 1.0, "t2": 2.0, "t3": 0.5 }, "prune": true,
            "pruning_config": { "tokens_freq_ratio_threshold": 2, "tokens_weight_threshold": 0.3 },
        } })
    };
    let feature = |field: &str| json!({ "rank_feature": { "field": field } });
    let near =
        |field: &str| json!({ "distance_feature": { "field": field, "origin": [10, 10], "pivot": "900km" } });
    let queries = [(sparse("s"), sparse("o.s")), (feature("f"), feature("o.f")), (near("g"), near("o.g"))];
    for (own, of_object) in queries {
        let ranked = |query: &Value| json!({ "size": 24, "query": query, "sort": ["_score", "n"] });
        let expected = found(ranked(&own)).await;
        assert!(!expected.is_empty());
        let nested = json!({ "nested": { "path": "o", "query": of_object, "score_mode": "max" } });
        assert_eq!(found(ranked(&nested)).await, expected, "{own}");
    }
    // Fields of others have no values here, but are not unknown.
    assert!(found(json!({ "query": near("o.g") })).await.is_empty());
    let body = json!({ "query": { "nested": { "path": "o", "query": near("n") } } });
    let (status, answer) = api.call("POST", "/f/_search", body).await;
    assert!(status == 400 && answer.to_string().contains("Illegal data type of [long]"), "{answer}");
    for (order, mode) in [("asc", "min"), ("desc", "max"), ("asc", "avg")] {
        let by = |field: &str, nested: Value| {
            let mut sort = json!({ field: [10, 10], "order": order, "mode": mode, "unit": "km" });
            if !nested.is_null() {
                sort["nested"] = nested;
            }
            json!({ "size": 24, "sort": [{ "_geo_distance": sort }, "n"] })
        };
        let (expected, answer) = (by("g", Value::Null), by("o.g", json!({ "path": "o" })));
        assert_eq!(found(answer).await, found(expected).await, "{order} {mode}");
    }

    let all = |field: &str| {
        let up = json!({ "up": { "reverse_nested": {} } });
        json!({
            "box": { "geo_bounds": { "field": field } }, "centre": { "geo_centroid": { "field": field } },
            "cells": { "geohash_grid": { "field": field, "precision": 1 }, "aggs": up },
        })
    };
    let mut own = all("g");
    own["cells"].as_object_mut().unwrap().remove("aggs");
    let aggs = json!({ "own": { "filter": { "match_all": {} }, "aggs": own },
        "o": { "nested": { "path": "o" }, "aggs": all("o.g") } });
    let aggs = api.ok("POST", "/f/_search", json!({ "size": 0, "aggs": aggs })).await["aggregations"].take();
    assert_eq!(aggs["o"]["box"], aggs["own"]["box"]);
    assert_eq!(aggs["o"]["centre"], aggs["own"]["centre"]);
    let cells = |aggs: &Value, count: &str| {
        let buckets = aggs["cells"]["buckets"].as_array().unwrap().iter();
        buckets
            .map(|cell| (cell["key"].to_string(), cell.pointer(count).unwrap().as_u64()))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(cells(&aggs["o"], "/up/doc_count"), cells(&aggs["own"], "/doc_count"));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_told_of_indexes_and_searches_covers_objects() {
    let api = shop().await;
    let fields = async |more: &str| {
        let answer =
            api.ok("GET", &format!("/s/_field_caps?fields=*&filters=-metadata{more}"), Value::Null).await;
        answer["fields"].as_object().unwrap().keys().cloned().collect::<Vec<_>>().join(" ")
    };
    let new = json!({ "properties": { "items": { "type": "nested", "properties": { "none": { "type": "date" } } } } });
    api.ok("PUT", "/s/_mapping", new).await;
    let all = "items items.kw items.none items.o items.o.z items.o.z.y items.parts items.parts.p items.parts.w \
               items.q items.t n";
    assert_eq!(fields("").await, all);
    assert_eq!(fields("&include_empty_fields=false").await, all.replace("items.none ", ""));
    assert_eq!(fields(",-nested").await, "n");

    let usage = api.ok("POST", "/s/_disk_usage?run_expensive_tasks=true", Value::Null).await["s"].take();
    let takes = |field: &str, kind: &str| usage["fields"][field][kind].as_u64().unwrap() > 0;
    assert!(takes("items.q", "points_in_bytes") && takes("items.q", "doc_values_in_bytes"));
    assert!(takes("items.t", "norms_in_bytes") && takes("items.parts.p", "total_in_bytes"));

    let inner = json!({ "k": { "terms": { "field": "items.kw" } } });
    let aggs = json!({ "i": { "nested": { "path": "items" }, "aggs": inner } });
    let answer = api.ok("POST", "/s/_search", json!({ "size": 0, "profile": true, "aggs": aggs })).await;
    let shown = &answer["profile"]["shards"][0]["aggregations"][0];
    let seen = |agg: &Value| (agg["type"].clone(), agg["breakdown"]["collect_count"].clone());
    assert_eq!(seen(shown), (json!("NestedAggregator"), json!(3)));
    assert_eq!(seen(&shown["children"][0]), (json!("GlobalOrdinalsStringTermsAggregator"), json!(4)));
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_see_one_object_after_the_other() {
    let api = shop().await;
    let color = "def items = params._source.items; \
                 if (items instanceof Map && items.t != null) { emit(items.t.splitOnToken(' ')[0]) }";
    let runtime = json!({
        "items.twice": { "type": "long",
            "script": "if (doc['items.q'].size() > 0) { emit(2 * doc['items.q'].value) }" },
        "items.color": { "type": "keyword", "script": color },
        "items.parts.w": { "type": "keyword" },
        // Neither knows the values of the other.
        "seen": { "type": "long", "script": "emit(doc['n'].size() + 10 * doc['items.q'].size())" },
    });
    let search = async |mut body: Value| {
        body["runtime_mappings"] = runtime.clone();
        body["_source"] = false.into();
        api.ok("POST", "/s/_search", body).await
    };
    let nested = |path: &str, query: Value, hits: Value| json!({ "query": { "nested": { "path": path, "query": query, "inner_hits": hits } }, "sort": ["n"] });
    let fields = json!({ "fields": ["items.twice", "items.color", "seen"] });
    let found = search(nested("items", json!({ "range": { "items.twice": { "gte": 4 } } }), fields)).await;
    let first = &found["hits"]["hits"][0]["inner_hits"]["items"];
    let shown =
        |twice: u32, color: &str| json!({ "items": [{ "twice": [twice], "color": [color] }], "seen": [10] });
    assert_eq!(
        places(first, "/fields"),
        [json!(["items/1", shown(4, "red")]), json!(["items/2", shown(6, "blue")])]
    );
    let by_twice = json!({ "sort": [{ "items.twice": "desc" }] });
    let found = search(nested("items", json!({ "term": { "items.color": "red" } }), by_twice)).await;
    let first = &found["hits"]["hits"][0]["inner_hits"]["items"];
    assert_eq!(places(first, "/sort/0"), [json!(["items/1", 4]), json!(["items/0", 2])]);
    let fields = json!({ "fields": ["items.parts.w"] });
    let query = json!({ "term": { "items.parts.w": "3" } });
    let found = search(nested("items.parts", query, fields)).await;
    let first = &found["hits"]["hits"][0]["inner_hits"]["items.parts"];
    assert_eq!(
        first.pointer("/hits/hits/0/fields"),
        Some(&json!({ "items": [{ "parts": [{ "w": ["3"] }] }] }))
    );

    let red = json!({ "path": "items", "filter": { "term": { "items.color": "red" } } });
    let sort = json!([{ "items.twice": { "order": "desc", "mode": "min", "nested": red } }]);
    let found = search(json!({ "sort": sort })).await;
    let sorted: Vec<&Value> =
        found["hits"]["hits"].as_array().unwrap().iter().map(|hit| &hit["sort"][0]).collect();
    assert_eq!(sorted, [&json!(10), &json!(2), &json!(i64::MIN)]);
    let found = search(json!({ "query": { "exists": { "field": "items.twice" } } })).await;
    assert_eq!(found["hits"]["total"]["value"], 0);

    let inside = json!({
        "twice": { "sum": { "field": "items.twice" } },
        "color": { "terms": { "field": "items.color" } },
        "most": { "max": { "script": "doc['items.q'].value + doc['n'].size()" } },
    });
    let aggs = json!({ "items": { "nested": { "path": "items" }, "aggs": inside } });
    let found = search(json!({ "size": 0, "query": { "term": { "n": 1 } }, "aggs": aggs })).await;
    let items = &found["aggregations"]["items"];
    assert_eq!((&items["twice"]["value"], &items["most"]["value"]), (&json!(12.0), &json!(3.0)));
    let colors = json!([{ "key": "red", "doc_count": 2 }, { "key": "blue", "doc_count": 1 }]);
    assert_eq!(items["color"]["buckets"], colors);
}
