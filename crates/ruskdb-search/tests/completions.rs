//! Texts that begin the way somebody has typed.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use ruskdb_common::IndexConfig;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

/// An index with these fields and its documents by split.
async fn index(fields: Value, splits: &[Vec<Value>]) -> TestCluster {
    let cluster = TestCluster::new();
    let analysis = json!({
        "filter": { "few": { "type": "stop", "stopwords": ["the"] } },
        "analyzer": { "few": { "tokenizer": "standard", "filter": ["lowercase", "few"] } },
    });
    let config =
        json!({ "name": "i", "format": 3, "mapping": { "properties": fields }, "analysis": analysis });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    for split in splits {
        let results = cluster.ingest_docs("i", split).await.unwrap();
        assert!(results.iter().all(|result| result.error.is_none()), "{results:?}");
    }
    cluster
}

/// What is suggested, each as `text id score contexts`.
async fn suggested(cluster: &TestCluster, section: Value) -> Result<Vec<String>, String> {
    let body = json!({ "suggest": { "s": section }, "_source": false });
    let response = cluster.search("i", body).await.map_err(|error| format!("{error:?}"))?;
    if let Some(failure) = response.failures.first() {
        return Err(format!("{failure:?}"));
    }
    let suggest = response.suggest.unwrap();
    let options = suggest["s"][0]["options"].as_array().unwrap();
    let show = |option: &Value| {
        let (text, id) = (option["text"].as_str().unwrap(), option["_id"].as_str().unwrap());
        let contexts = option.get("contexts").map(|contexts| format!(" {contexts}")).unwrap_or_default();
        format!("{text} {id} {}{contexts}", option["_score"])
    };
    Ok(options.iter().map(show).collect())
}

/// The score, the text, where the document is, and its id.
type Shown = (Reverse<u32>, String, (usize, usize), String);

/// Expected is what Elasticsearch 9.6 answers.
#[tokio::test(flavor = "multi_thread")]
async fn texts_are_suggested_as_elasticsearch_does() {
    let fields = json!({
        "f": { "type": "completion" },
        "joined": { "type": "completion", "preserve_separators": false },
        "few": { "type": "completion", "analyzer": "few" },
        "close": { "type": "completion", "analyzer": "few", "preserve_position_increments": false },
        "t": { "type": "text" },
    });
    let docs = [
        json!({ "_id": "0", "f": "The Beatles", "few": "The Beatles", "close": "The Beatles" }),
        json!({ "_id": "1", "f": { "input": ["beat", "Beat it"], "weight": 3 } }),
        json!({ "_id": "2", "f": [{ "input": "beatbox", "weight": 3 }] }),
        json!({ "_id": "3", "f": [{ "input": "beat", "weight": 7 }, { "input": "beatles", "weight": 9 }] }),
        json!({ "_id": "4", "f": { "input": "Beat", "weight": 3 } }),
        json!({ "_id": "5", "f": { "input": "foo fighters", "weight": 2 }, "joined": "foo fighters" }),
        json!({ "_id": "6", "f": "foofighters", "joined": "foofighters" }),
        json!({ "_id": "8", "f": { "input": "zero", "weight": 0 } }),
        json!({ "_id": "11", "f": { "input": "müller", "weight": 5 } }),
    ];
    // In one split, and each in its own.
    let whole = index(fields.clone(), &[docs.to_vec()]).await;
    let parts = index(fields, &docs.map(|doc| vec![doc])).await;
    let completion = |field: &str, text: &str, options: Value| {
        let mut completion = json!({ "field": field });
        completion.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "prefix": text, "completion": completion })
    };
    let f = |text: &str, options: Value| completion("f", text, options);
    let regex = |pattern: &str| json!({ "regex": pattern, "completion": { "field": "f" } });
    for (section, expected) in [
        (f("Beat", json!({})), "beatles 3 9.0, Beat 4 3.0, beat 1 3.0, beatbox 2 3.0"),
        (f("beat ", json!({ "size": 1 })), "beatles 3 9.0"),
        (f("beat i", json!({})), "Beat it 1 3.0"),
        (f("the  b", json!({})), "The Beatles 0 1.0"),
        (f("foof", json!({})), "foofighters 6 1.0"),
        (f("ze", json!({})), "zero 8 0.0"),
        (f("mu", json!({})), ""),
        (f(" ", json!({})), ""),
        (
            f("b", json!({ "analyzer": "keyword", "skip_duplicates": true })),
            "beatles 3 9.0, Beat 4 3.0, Beat it 1 3.0, beatbox 2 3.0",
        ),
        (completion("joined", "foo f", json!({})), "foo fighters 5 1.0, foofighters 6 1.0"),
        (completion("few", "the b", json!({})), "The Beatles 0 1.0"),
        (completion("few", "b", json!({})), ""),
        (completion("close", "b", json!({})), "The Beatles 0 1.0"),
        (json!({ "text": "m", "completion": { "field": "f" } }), "müller 11 5.0"),
        (json!({ "text": "z", "prefix": "m", "completion": { "field": "f" } }), "müller 11 5.0"),
        (json!({ "text": "m", "regex": "b.*", "completion": { "field": "f" } }), "müller 11 5.0"),
        (regex("b.*x"), "beatbox 2 3.0"),
        (regex("Beat"), ""),
        (regex(""), ""),
        (regex("[bf]o*"), "beatles 3 9.0, Beat 4 3.0, beat 1 3.0, beatbox 2 3.0, foo fighters 5 2.0"),
        (f("beta", json!({ "fuzzy": true, "size": 2 })), "beatles 3 18.0, Beat 4 6.0"),
        (f("beta", json!({ "fuzzy": false })), ""),
        (f("baet", json!({ "fuzzy": {}, "size": 1 })), "beatles 3 9.0"),
        (f("baet", json!({ "fuzzy": { "transpositions": false } })), ""),
        (f("bea", json!({ "fuzzy": { "fuzziness": 0 }, "size": 1 })), "beatles 3 27.0"),
        (f("bea", json!({ "fuzzy": { "fuzziness": 2 }, "size": 1 })), "beatles 3 9.0"),
        (f("beta", json!({ "fuzzy": { "min_length": 5 } })), ""),
        (f("beta", json!({ "fuzzy": { "prefix_length": 3 } })), ""),
        (f("mülx", json!({ "fuzzy": {} })), "müller 11 20.0"),
        (f("mull", json!({ "fuzzy": {} })), ""),
        (f("mull", json!({ "fuzzy": { "unicode_aware": true } })), "müller 11 5.0"),
    ] {
        for cluster in [&whole, &parts] {
            assert_eq!(suggested(cluster, section.clone()).await.unwrap().join(", "), expected, "{section}");
        }
    }
    for (section, why) in [
        (f("b", json!({ "size": 0 })), "size must be positive"),
        (f("b", json!({ "size": 10_001 })), "must be at most [10000]"),
        (f("b", json!({ "foo": 1 })), "[completion] unknown field [foo]"),
        (f("b", json!({ "field": "zz" })), "no mapping found for field [zz]"),
        (f("b", json!({ "field": "t" })), "Field [t] is not a completion suggest field"),
        (f("b", json!({ "field": "" })), "the required field option [field] is missing"),
        (f("b", json!({ "analyzer": "nope" })), "analyzer [nope] doesn't exists"),
        (f("b", json!({ "contexts": {} })), "suggester [f] doesn't expect any context"),
        (f("b", json!({ "fuzzy": 3 })), "[completion] fuzzy doesn't support values of type: VALUE_NUMBER"),
        (f("b", json!({ "fuzzy": { "fuzziness": 3 } })), "Valid edit distances are [0, 1, 2] but was [3]"),
        (f("b", json!({ "fuzzy": { "x": 3 } })), "[fuzzy] unknown field [x]"),
        (f("b", json!({ "regex": { "flags": "X" } })), "Unknown regexp flag [X]"),
        (regex("("), "unexpected end-of-string"),
        (json!({ "regex": "b", "completion": { "field": "f", "fuzzy": {} } }), "can not use 'fuzzy' options"),
        (json!({ "completion": { "field": "f" } }), "The required text option is missing"),
    ] {
        let error = suggested(&whole, section.clone()).await.unwrap_err();
        assert!(error.contains(why), "{section}: {error}");
    }

    // The documents come as those of hits do.
    let body = json!({
        "suggest": { "text": "ze", "s": { "completion": { "field": "f" } } },
        "_source": ["f.weight"], "version": true, "size": 0,
    });
    let response = parts.search("i", body).await.unwrap();
    let expected = json!([{ "text": "ze", "offset": 0, "length": 2, "options": [{
        "text": "zero", "_index": "i", "_id": "8", "_version": 1, "_score": 0.0,
        "_source": { "f": { "weight": 0 } },
    }] }]);
    assert_eq!(response.suggest.unwrap()["s"], expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn contexts_narrow_down_and_count() {
    let fields = json!({
        "f": { "type": "completion", "contexts": [
            { "name": "c", "type": "category" }, { "name": "g", "type": "geo", "precision": 4, "path": "at" },
        ] },
        "at": { "type": "geo_point" },
    });
    let docs = [
        json!({ "_id": "1", "f": { "input": "beat", "weight": 3, "contexts": { "c": ["x", "xy"] } } }),
        json!({ "_id": "2", "f": { "input": ["beet", "boot"], "weight": 2, "contexts": { "c": "y" } } }),
        json!({ "_id": "3", "f": { "input": "beat", "weight": 5, "contexts": { "c": "xyz" } },
                "at": { "lat": 43.66, "lon": -79.38 } }),
        // The next cell, and one of which only the first letters are known.
        json!({ "_id": "4", "f": "al", "at": [{ "lat": 43.9, "lon": -79.38 }, { "lat": 10, "lon": 10 }] }),
        json!({ "_id": "5", "f": { "input": "am", "contexts": { "g": "dpz" } } }),
        json!({ "_id": "6", "f": "an", "at": { "lat": -10, "lon": -10 } }),
    ];
    let cluster = index(fields, &[docs[..2].to_vec(), docs[2..].to_vec()]).await;
    let ask = |text: &str, contexts: Value, options: Value| {
        let mut completion = json!({ "field": "f", "contexts": contexts });
        completion.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "prefix": text, "completion": completion })
    };
    let toronto = json!({ "lat": 43.66, "lon": -79.38 });
    let near = |options: Value| {
        let mut place = json!({ "context": toronto });
        place.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ "g": place })
    };
    for (section, expected) in [
        (ask("beat", json!({ "c": "x" }), json!({})), r#"beat 1 3.0 {"c":["x"]}"#),
        (
            ask("beat", json!({ "c": { "context": "x", "boost": 10 } }), json!({ "fuzzy": {} })),
            r#"beat 1 39.0 {"c":["x"]}"#,
        ),
        (
            ask("beat", json!({ "c": { "context": "x", "prefix": true } }), json!({})),
            r#"beat 3 5.0 {"c":["xyz"]}, beat 1 3.0 {"c":["x","xy"]}"#,
        ),
        // The longest that a value begins with says how much it counts.
        (
            ask(
                "beat",
                json!({ "c": [
            { "context": "xy", "boost": 2 }, { "context": "x", "prefix": true, "boost": 7 },
        ] }),
                json!({}),
            ),
            r#"beat 1 21.0 {"c":["x","xy"]}, beat 3 10.0 {"c":["xyz"]}"#,
        ),
        (
            ask("beat", json!({ "c": ["x", "y"] }), json!({ "fuzzy": {} })),
            r#"beat 1 12.0 {"c":["x"]}, beet 2 6.0 {"c":["y"]}"#,
        ),
        (
            ask("be", json!({ "c": "xyz", "g": { "context": toronto, "boost": 3 } }), json!({})),
            r#"beat 3 15.0 {"c":["xyz"],"g":["dpz8"]}"#,
        ),
        (ask("a", json!({ "c": "q" }), json!({})), ""),
        (ask("a", json!({ "g": toronto }), json!({})), r#"al 4 1.0 {"g":["dpz9"]}"#),
        (ask("a", json!({ "g": "dpz8" }), json!({})), r#"al 4 1.0 {"g":["dpz9"]}"#),
        (ask("a", json!({ "g": "dpz" }), json!({})), ""),
        (ask("a", near(json!({ "neighbours": 4 })), json!({})), ""),
        (
            ask("a", near(json!({ "neighbours": [1, 2, 3] })), json!({})),
            r#"al 4 1.0 {"g":["dpz9"]}, am 5 1.0 {"g":["dpz"]}, an 6 1.0 {"g":["7y0z"]}"#,
        ),
        (
            ask("a", near(json!({ "precision": 2, "boost": 5 })), json!({})),
            r#"al 4 5.0 {"g":["dpz9"]}, am 5 5.0 {"g":["dpz"]}"#,
        ),
        (
            ask(
                "a",
                json!({ "g": [toronto, { "context": { "lat": 10, "lon": 10 }, "boost": 9 }] }),
                json!({}),
            ),
            r#"al 4 9.0 {"g":["dpz9","s1z0"]}"#,
        ),
    ] {
        assert_eq!(suggested(&cluster, section.clone()).await.unwrap().join(", "), expected, "{section}");
    }
    for (contexts, why) in [
        (json!({}), "Missing mandatory contexts in context query"),
        (json!({ "c": [] }), "Missing mandatory contexts in context query"),
        (json!({ "d": "x" }), "Unknown context name [d], must be one of [c, g]"),
        (json!({ "c": null }), "category context must be an object, string, number or boolean"),
        (
            json!({ "c": { "context": "x", "boost": 0 } }),
            "category context must be a string, number or boolean",
        ),
        (json!({ "c": { "boost": 2 } }), "category must not be null"),
        (json!({ "g": 3 }), "geo context must be an object or string"),
        (json!({ "g": "DPZ8" }), "unsupported symbol [D] in geohash [DPZ8]"),
        (json!({ "g": { "lat": 3 } }), "geoPoint must not be null"),
        (near(json!({ "precision": 13 })), "precision must be between 1 and 12"),
        (near(json!({ "boost": 0 })), "boost must be greater than 0"),
        (near(json!({ "foo": 1 })), "[geo] unknown field [foo]"),
    ] {
        let error = suggested(&cluster, ask("a", contexts.clone(), json!({}))).await.unwrap_err();
        assert!(error.contains(why), "{contexts}: {error}");
    }
}

/// A text of a document, or what one that is wanted counts.
#[derive(Debug, Clone)]
struct Text {
    text: String,
    weight: u32,
    contexts: BTreeSet<&'static str>,
}

/// Edits from one row to another. Swapping two neighbours is one.
fn edits(a: &[u8], b: &[u8]) -> usize {
    let mut table = vec![vec![0; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            table[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                let same = table[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
                let mut least = same.min(table[i - 1][j] + 1).min(table[i][j - 1] + 1);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    least = least.min(table[i - 2][j - 2] + 1);
                }
                least
            };
        }
    }
    table[a.len()][b.len()]
}

/// Holds what is found against going through all texts of all documents, for
/// random ones with many of the same weight, in several splits, some of them
/// replaced.
#[tokio::test(flavor = "multi_thread")]
async fn the_heaviest_are_found_without_looking_at_all() {
    let mut random = StdRng::seed_from_u64(11);
    let word = |random: &mut StdRng, most: usize| -> String {
        let letters = b"aabbcd ";
        let length = random.random_range(1..=most);
        (0..length).map(|_| char::from(letters[random.random_range(0..letters.len())])).collect()
    };
    let fields = json!({
        "f": { "type": "completion" },
        "g": { "type": "completion", "contexts": [{ "name": "c", "type": "category" }] },
    });
    // By place: the split and the document in it.
    let mut kept: BTreeMap<(usize, usize), (String, Vec<Text>)> = BTreeMap::new();
    let mut splits = Vec::new();
    for split in 0..5 {
        let mut docs = Vec::new();
        for place in 0..300 {
            let id = if split == 4 { random.random_range(0..900) } else { split * 300 + place };
            if docs.iter().any(|doc: &Value| doc["_id"] == json!(id.to_string())) {
                continue;
            }
            kept.retain(|_, (known, _)| *known != id.to_string());
            let mut texts: Vec<Text> = Vec::new();
            for _ in 0..random.random_range(1..4) {
                let text = word(&mut random, 9);
                if text.trim().is_empty() || texts.iter().any(|known| known.text == text) {
                    continue;
                }
                let some = ["x", "xy", "y"].into_iter().filter(|_| random.random_bool(0.6)).collect();
                let weight = random.random_range(0..4) * random.random_range(0..3);
                texts.push(Text { text, weight, contexts: some });
            }
            let mut doc = json!({ "_id": id.to_string(), "f": [], "g": [] });
            for Text { text, weight, contexts } in &texts {
                let input = json!({ "input": text, "weight": weight });
                doc["f"].as_array_mut().unwrap().push(input.clone());
                if !contexts.is_empty() {
                    let mut input = input;
                    input["contexts"] = json!({ "c": contexts });
                    doc["g"].as_array_mut().unwrap().push(input);
                }
            }
            kept.insert((split, docs.len()), (id.to_string(), texts));
            docs.push(doc);
        }
        splits.push(docs);
    }
    let cluster = index(fields, &splits).await;
    let row = |text: &str| text.split_whitespace().collect::<Vec<_>>().join("\u{1f}");

    let mut full = 0;
    for _ in 0..300 {
        let typed = word(&mut random, 4);
        let size = random.random_range(1..60);
        let once = random.random_bool(0.4);
        let near = random.random_bool(0.4).then(|| (random.random_range(0..3), random.random_range(0..3)));
        let boosts: BTreeMap<&str, u32> = match random.random_bool(0.5) {
            true => ["x", "y"].map(|name| (name, random.random_range(1..4))).into(),
            false => BTreeMap::new(),
        };
        let begun = row(&typed);
        // How much more a row counts if it is wanted.
        let boost = |row: &str| -> Option<u32> {
            let (row, begun) = (row.as_bytes(), begun.as_bytes());
            let Some((most, fixed)) = near.filter(|_| begun.len() >= 3) else {
                let same = if near.is_some() { begun.len() as u32 } else { 0 };
                return (!begun.is_empty() && row.starts_with(begun)).then_some(same);
            };
            let same = |end: &usize| {
                let end = &row[..*end];
                match begun.len() <= fixed {
                    true => end == begun,
                    false => {
                        end.starts_with(&begun[..fixed]) && edits(&end[fixed..], &begun[fixed..]) <= most
                    }
                }
            };
            let end = (0..=row.len()).find(same)?;
            Some(row[..end].iter().zip(begun).take_while(|(a, b)| a == b).count() as u32)
        };
        let score = |weight: u32, boost: u32| match (weight, boost) {
            (weight, 0) => weight,
            (0, boost) => boost,
            _ => weight * boost,
        };
        let mut wanted = Vec::new();
        for (place, (id, texts)) in &kept {
            for Text { text, weight, contexts } in texts {
                let row = row(text);
                let Some(more) = boost(&row) else { continue };
                let mut add = |boost: u32, context: Option<&'static str>| {
                    let order = (Reverse(score(*weight, boost)), row.clone());
                    // Of the same in one split, those with the context that was
                    // asked for first come first.
                    let text = (text.clone(), place.0, context);
                    wanted.push((order, Reverse(*weight), text, *place, id));
                };
                match boosts.is_empty() {
                    true => add(more, None),
                    false => {
                        let some = contexts.iter().filter_map(|name| Some((*name, *boosts.get(name)?)));
                        some.for_each(|(name, boost)| add(more + boost, Some(name)));
                    }
                }
            }
        }
        wanted.sort();
        let mut expected: Vec<Shown> = Vec::new();
        let mut met: BTreeSet<&str> = BTreeSet::new();
        for ((score, _), _, (text, ..), place, id) in &wanted {
            let is_taken = once && !met.insert(text) || expected.iter().any(|known| known.2 == *place);
            if !is_taken && expected.len() < size {
                expected.push((*score, text.clone(), *place, id.to_string()));
            }
        }
        expected.sort();
        full += usize::from(expected.len() == size);

        let mut completion = json!({ "field": "f", "size": size, "skip_duplicates": once });
        if let Some((most, fixed)) = near {
            completion["fuzzy"] = json!({ "fuzziness": most, "prefix_length": fixed });
        }
        if !boosts.is_empty() {
            let all = boosts.iter().map(|(name, boost)| json!({ "context": name, "boost": boost }));
            completion["contexts"] = json!({ "c": all.collect::<Vec<_>>() });
            completion["field"] = json!("g");
        }
        let section = json!({ "prefix": typed, "completion": completion });
        let mut found = suggested(&cluster, section.clone()).await.unwrap();
        let shown = expected.iter().map(|(score, text, place, id)| {
            let has = wanted.iter().filter(|(_, _, _, known, _)| known == place);
            let contexts: BTreeSet<&str> = has.filter_map(|(_, _, (.., context), ..)| *context).collect();
            match boosts.is_empty() {
                true => format!("{text} {id} {}.0", score.0),
                false => format!("{text} {id} {}.0 {}", score.0, json!({ "c": contexts })),
            }
        });
        let mut shown: Vec<String> = shown.collect();
        if expected.len() == size && !boosts.is_empty() {
            // Contexts that count less may not have been seen.
            for list in [&mut found, &mut shown] {
                list.iter_mut().for_each(|one| one.truncate(one.find(" {").unwrap()));
            }
        }
        assert_eq!(found, shown, "{section}");
    }
    assert!(full > 50, "{full}");
}
