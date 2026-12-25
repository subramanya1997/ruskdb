//! Tokens with weights, and dates by their distance.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{Api, Dice, assert_scores, hits};

const TOKENS: usize = 24;
const DAY: i64 = 86_400_000;

/// The weights of a document, by the number of their token.
type Weights = Vec<(usize, f32)>;

struct World {
    api: Api,
    dice: Dice,
    documents: BTreeMap<String, Weights>,
}

impl World {
    async fn new() -> Self {
        let api = Api::new();
        let mapping = json!({ "mappings": { "properties": {
            "v": { "type": "sparse_vector" },
            "s": { "type": "rank_features" },
            "r": { "type": "rank_feature" },
            "less": { "type": "rank_feature", "positive_score_impact": false },
            "d": { "type": "date" }
        } } });
        api.ok("PUT", "/w", mapping).await;
        Self { api, dice: Dice(5), documents: BTreeMap::new() }
    }

    /// Some of the documents have nothing, and few have the later tokens.
    fn weights(&mut self) -> Weights {
        (0..TOKENS)
            .filter_map(|token| {
                let has_it = self.dice.next().is_multiple_of(token as u64 + 2);
                let weight = (self.dice.next() % 5000 + 1) as f32 / 700.0;
                has_it.then_some((token, weight))
            })
            .collect()
    }

    /// Writes so many documents as one split.
    async fn write(&mut self, ids: std::ops::Range<usize>) {
        let mut lines = String::new();
        for id in ids {
            let weights = self.weights();
            let tokens: Value = weights.iter().map(|(token, weight)| (name(*token), json!(weight))).collect();
            let mut source = json!({ "v": tokens, "s": tokens, "d": id as i64 * DAY });
            if let Some((_, first)) = weights.first() {
                source["r"] = json!(first);
                source["less"] = json!(first);
            }
            lines += &format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n");
            self.documents.insert(id.to_string(), weights);
        }
        let answer = self.api.ok("POST", "/w/_bulk?refresh=true", Value::String(lines)).await;
        assert_eq!(answer["errors"], false);
    }

    /// The best scores and how many documents have one.
    fn best(&self, size: usize, score: impl Fn(&Weights) -> Option<f64>) -> (Vec<f64>, usize) {
        let mut scores: Vec<f64> = self.documents.values().filter_map(score).collect();
        scores.sort_by(|a, b| b.total_cmp(a));
        let all = scores.len();
        scores.truncate(size);
        (scores, all)
    }

    async fn compare(&self, query: Value, score: impl Fn(&Weights) -> Option<f64>) {
        for size in [1, 10, 300] {
            let (wanted, all) = self.best(size, &score);
            // Without the total nobody has to look at all documents.
            for total in [json!(true), json!(false)] {
                let body =
                    json!({ "query": query, "size": size, "_source": false, "track_total_hits": total });
                let answer = self.api.ok("POST", "/w/_search", body).await;
                assert_scores(&hits(&answer), &wanted, &format!("{query}, {size} of {all}, total {total}"));
                if total == true {
                    assert_eq!(answer["hits"]["total"]["value"], all, "{query}");
                }
            }
        }
    }

    async fn compare_all(&self) {
        for asked in [
            vec![(0, 1.0)],
            vec![(TOKENS - 1, 2.0)],
            vec![(0, 0.2), (3, 1.5), (20, 3.0)],
            (0..TOKENS).map(|token| (token, 1.0 / (token + 1) as f64)).collect(),
        ] {
            let tokens: Value = asked.iter().map(|(token, factor)| (name(*token), json!(factor))).collect();
            let sum = |weights: &Weights| {
                let parts = weights.iter().filter_map(|(token, weight)| {
                    let (_, factor) = asked.iter().find(|(wanted, _)| wanted == token)?;
                    Some(factor * kept(*weight))
                });
                parts.fold(None, |sum: Option<f64>, part| Some(sum.unwrap_or(0.0) + part))
            };
            let sparse = json!({ "sparse_vector": { "field": "v", "query_vector": tokens } });
            self.compare(sparse.clone(), sum).await;
            self.compare(json!({ "weighted_tokens": { "s": { "tokens": tokens } } }), sum).await;
            let one = json!({ "exists": { "field": "r" } });
            self.compare(json!({ "bool": { "must": [sparse], "filter": [one] } }), sum).await;
        }
        let first = |weights: &Weights| weights.first().map(|(_, weight)| kept(*weight));
        let saturated = |pivot: f64| move |weights: &Weights| first(weights).map(|s| s / (s + pivot));
        let clause = |function: Value| {
            let mut clause = json!({ "rank_feature": { "field": "r" } });
            clause["rank_feature"].as_object_mut().unwrap().extend(function.as_object().unwrap().clone());
            clause
        };
        self.compare(clause(json!({ "saturation": { "pivot": 3 } })), saturated(3.0)).await;
        self.compare(clause(json!({ "linear": {} })), first).await;
        let log = |weights: &Weights| first(weights).map(|s| (2.0 + s).ln());
        self.compare(clause(json!({ "log": { "scaling_factor": 2 } })), log).await;
        self.compare(clause(json!({})), saturated(self.usual())).await;
        let less = json!({ "rank_feature": { "field": "less", "linear": {} } });
        let inverse = |weights: &Weights| weights.first().map(|(_, weight)| kept(1.0 / weight));
        self.compare(less, inverse).await;
    }

    /// What the weights of `r` are like, as long as all documents count that
    /// were ever written.
    fn usual(&self) -> f64 {
        let first = self.documents.values().filter_map(|weights| weights.first());
        let ranks: Vec<u64> = first.map(|(_, weight)| u64::from(weight.to_bits() >> 15)).collect();
        let mean = ranks.iter().sum::<u64>() as f32 / ranks.len() as f32;
        f64::from(f32::from_bits((mean as u32) << 15))
    }
}

fn name(token: usize) -> String {
    // One of them is not even a word.
    if token == 3 { String::new() } else { format!("token {token}") }
}

/// What is left of a weight in the index.
fn kept(weight: f32) -> f64 {
    f64::from(f32::from_bits(weight.to_bits() >> 15 << 15))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_best_features_are_found_through_every_change() {
    let mut world = World::new().await;
    world.write(0..9000).await;
    world.write(9000..9100).await;
    world.compare_all().await;

    // What is deleted leaves its weights behind until a merge.
    let gone = (0..9100).filter(|id| id % 5 == 1).map(|id| id.to_string());
    let gone: Vec<String> = gone.collect();
    let lines: String = gone.iter().map(|id| format!("{{\"delete\":{{\"_id\":\"{id}\"}}}}\n")).collect();
    world.api.ok("POST", "/w/_bulk?refresh=true", Value::String(lines)).await;
    gone.iter().for_each(|id| drop(world.documents.remove(id)));
    let query = json!({ "sparse_vector": { "field": "v", "query_vector": { "token 1": 1, "token 9": 2 } } });
    let sum = |weights: &Weights| {
        let part = |wanted: usize| weights.iter().find(|(token, _)| *token == wanted).map(|(_, w)| kept(*w));
        (part(1).is_some() || part(9).is_some())
            .then(|| part(1).unwrap_or(0.0) + 2.0 * part(9).unwrap_or(0.0))
    };
    world.compare(query, sum).await;

    world.write(9100..9200).await;
    world.api.ok("POST", "/w/_forcemerge?max_num_segments=1", Value::Null).await;
    world.compare_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn frequent_tokens_are_left_out_on_request() {
    let mut world = World::new().await;
    world.write(0..300).await;
    // A token that everybody has, against 23 that few or some have.
    let lines: String = (0..300)
        .map(|id| format!("{{\"index\":{{\"_id\":\"x{id}\"}}}}\n{{\"v\":{{\"all\":1}}}}\n"))
        .collect();
    world.api.ok("POST", "/w/_bulk?refresh=true", Value::String(lines)).await;
    let ask = |options: Value| {
        let mut clause = json!({ "field": "v", "query_vector": { "all": 0.1, "token 20": 1 } });
        clause.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "query": { "sparse_vector": clause }, "size": 0, "track_total_hits": true })
    };
    let total = async |options: Value| {
        let answer = world.api.ok("POST", "/w/_search", ask(options)).await;
        answer["hits"]["total"]["value"].as_u64().unwrap()
    };
    let config = json!({ "tokens_freq_ratio_threshold": 2, "tokens_weight_threshold": 0.4 });
    let everything = total(json!({ "prune": false })).await;
    let some = total(json!({ "prune": true, "pruning_config": config })).await;
    assert!(everything > 300 && some > 0 && some < 100, "{everything} {some}");
}

#[tokio::test(flavor = "multi_thread")]
async fn near_dates_count_more() {
    let mut world = World::new().await;
    world.write(0..500).await;
    world.write(500..700).await;
    let origin = 333 * DAY + DAY / 4;
    let query = json!({ "distance_feature": { "field": "d", "origin": origin, "pivot": "7d", "boost": 2 } });
    let mut wanted: Vec<f64> =
        (0..700).map(|id| 2.0 * 7.0 * DAY as f64 / (7 * DAY + (id * DAY - origin).abs()) as f64).collect();
    wanted.sort_by(|a, b| b.total_cmp(a));
    for size in [1, 20, 700] {
        let found = world.api.found("/w", &json!({ "query": query, "size": size })).await;
        assert_scores(&found, &wanted[..size], &format!("{size} by distance"));
    }
    let only = json!({ "bool": { "must": [query], "filter": [{ "term": { "_id": "12" } }] } });
    let found = world.api.found("/w", &json!({ "query": only })).await;
    let score = 14.0 * DAY as f64 / (7 * DAY + origin - 12 * DAY) as f64;
    assert_scores(&found, &[score], "one by distance");
}

/// Clauses that search several fields do not pass over these without a word.
#[tokio::test(flavor = "multi_thread")]
async fn clauses_over_many_fields_reach_features() {
    let api = Api::new();
    let mapping = json!({ "mappings": { "properties": {
        "d": { "type": "dense_vector", "dims": 2 }, "v": { "type": "sparse_vector" },
        "s": { "type": "rank_features" }, "r": { "type": "rank_feature" }, "t": { "type": "text" }
    } } });
    api.ok("PUT", "/q", mapping).await;
    let weights = json!({ "a": 1.5, "b": 2 });
    for (id, doc) in [
        ("1", json!({ "d": [1, 2], "v": weights, "s": weights, "r": 3, "t": "a b" })),
        ("2", json!({ "v": weights })),
        ("3", json!({ "d": [1, 2] })),
        ("4", json!({ "r": 2 })),
    ] {
        api.ok("PUT", &format!("/q/_doc/{id}?refresh=true"), doc).await;
    }
    let strings = |query: &str, fields: Value| json!({ "query": query, "fields": fields });
    for (query, expected) in [
        (json!({ "query_string": { "query": "v:a" } }), vec![("1", 1.5), ("2", 1.5)]),
        (json!({ "query_string": { "query": "s:b" } }), vec![("1", 2.0)]),
        (json!({ "query_string": { "query": "r:a d:a" } }), vec![]),
        (json!({ "query_string": { "query": "r:*" } }), vec![("1", 1.0), ("4", 1.0)]),
        (json!({ "query_string": { "query": "_exists_:d" } }), vec![("1", 1.0), ("3", 1.0)]),
        (json!({ "query_string": strings("a", json!(["v^2"])) }), vec![("1", 3.0), ("2", 3.0)]),
        (json!({ "simple_query_string": strings("a b", json!(["v"])) }), vec![("1", 3.5), ("2", 3.5)]),
        (json!({ "simple_query_string": strings("a b", json!(["s*", "v*"])) }), vec![("1", 7.0), ("2", 3.5)]),
        (json!({ "multi_match": strings("a", json!(["s", "v*"])) }), vec![("1", 1.5), ("2", 1.5)]),
        (json!({ "exists": { "field": "v*" } }), vec![("1", 1.0), ("2", 1.0)]),
        (json!({ "exists": { "field": "d*" } }), vec![("1", 1.0), ("3", 1.0)]),
        (json!({ "exists": { "field": "r*" } }), vec![("1", 1.0), ("4", 1.0)]),
        (
            json!({ "function_score": { "query": { "term": { "v": "a" } }, "weight": 2 } }),
            vec![("1", 3.0), ("2", 3.0)],
        ),
    ] {
        let mut found = api.found("/q", &json!({ "query": query })).await;
        found.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let expected: Vec<_> = expected.into_iter().map(|(id, score)| (id.to_string(), score)).collect();
        assert_eq!(found, expected, "{query}");
    }
    for refused in [
        json!({ "query_string": strings("a", json!(["r"])) }),
        json!({ "simple_query_string": strings("a", json!(["d", "t"])) }),
        json!({ "query_string": strings("a*", json!(["v"])) }),
        json!({ "exists": { "field": "s*" } }),
    ] {
        let (status, answer) = api.call("POST", "/q/_search", json!({ "query": refused })).await;
        assert_eq!(status, 400, "{refused}: {answer}");
    }
}
