use ruskdb_common::{CURRENT_FORMAT, IndexConfig, Mapping};
use serde_json::json;
use tantivy::schema::Value as _;
use tantivy::{Index, IndexWriter, TantivyDocument};

use super::*;
use crate::ScratchDirectory;

fn config(properties: Value) -> IndexConfig {
    let mapping = Mapping::from_request(&json!({ "properties": properties })).unwrap();
    let mut config = IndexConfig { name: "i".into(), mapping, format: CURRENT_FORMAT, ..Default::default() };
    config.settle();
    config
}

fn mapper(properties: Value) -> DocMapper {
    DocMapper::new(&config(properties)).unwrap()
}

/// What the terms of a document say, each as `context row weight text`.
fn told(mapper: &DocMapper, name: &str, doc: &Value) -> Result<Vec<String>, String> {
    let built = mapper.build("1", &doc.to_string(), doc).map_err(|error| error.to_string())?;
    let field = mapper.completion(name).unwrap();
    let has_contexts = !field.options.contexts.is_empty();
    let terms = built.doc.get_all(field.field).map(|value| {
        let Key { context, row, weight, text } = Key::read(value.as_bytes().unwrap(), has_contexts).unwrap();
        let context = context.map(|(place, value)| format!("{place}{} ", String::from_utf8_lossy(value)));
        let row = String::from_utf8_lossy(row).replace(BETWEEN, "_");
        format!("{}{row} {weight} {text}", context.unwrap_or_default())
    });
    let mut terms: Vec<String> = terms.collect();
    terms.sort();
    Ok(terms)
}

#[test]
fn documents_give_texts_with_weights() {
    let properties = json!({
        "f": { "type": "completion", "max_input_length": 9, "fields": {
            "k": { "type": "keyword" }, "c": { "type": "completion", "analyzer": "keyword" },
        } },
        "t": { "type": "text", "copy_to": "f" },
        "o": { "properties": { "f": { "type": "completion", "preserve_separators": false } } },
    });
    let mapper = mapper(properties);
    for (value, terms) in [
        (json!(null), vec![]),
        (json!([]), vec![]),
        (json!({ "weight": 3 }), vec![]),
        (json!(" "), vec![]),
        (json!("The Beat"), vec!["the_beat 1 The Beat"]),
        (json!(["b", { "input": ["a", "b"], "weight": "3" }]), vec!["a 3 a", "b 3 b"]),
        (json!([{ "input": "b", "weight": 7 }, "b"]), vec!["b 7 b"]),
        (json!(["b", { "input": "b", "weight": 7 }]), vec!["b 7 b"]),
        // Only the same once they are cut.
        (
            json!(["abcdefghi", { "input": "abcdefghk", "weight": 2 }, "abcdefghij"]),
            vec!["abcdefghi 1 abcdefghi", "abcdefghk 2 abcdefghk"],
        ),
        (json!("abcdefghijk"), vec!["abcdefghi 1 abcdefghi"]),
        // What takes two units is not torn apart.
        (json!("abcdefgh😀j"), vec!["abcdefgh 1 abcdefgh😀"]),
    ] {
        assert_eq!(told(&mapper, "f", &json!({ "f": value })).unwrap(), terms, "{value}");
    }
    let doc = json!({ "f": { "input": ["A b"], "weight": 5 }, "t": "Some text", "o.f": "a b" });
    assert_eq!(told(&mapper, "f", &doc).unwrap(), ["a_b 5 A b", "some_text 1 Some text"]);
    assert_eq!(told(&mapper, "f.c", &doc).unwrap(), ["A b 5 A b", "Some text 1 Some text"]);
    assert_eq!(told(&mapper, "o.f", &doc).unwrap(), ["ab 1 a b"]);
    let built = mapper.build("1", "", &doc).unwrap().doc;
    let words = |name: &str| -> Vec<String> {
        let values = built.get_all(mapper.schema().get_field(name).unwrap());
        values.map(|value| value.as_str().unwrap().to_string()).collect()
    };
    assert_eq!(words("f.k"), ["A b", "Some text"]);
    let names = words("_field_names");
    assert!(["f", "f.c", "o.f"].iter().all(|name| names.iter().any(|known| known == name)), "{names:?}");

    for (value, why) in [
        (json!(3), "failed to parse [f]: expected text or object, but got VALUE_NUMBER"),
        (json!(["a", null]), "failed to parse [null]: expected text or object, but got VALUE_NULL"),
        (json!([["a"]]), "failed to parse [null]: expected text or object, but got START_ARRAY"),
        (json!({ "input": 3 }), "input must be a string or array, but was [VALUE_NUMBER]"),
        (json!({ "input": ["a", true] }), "input array must have string values, but was [VALUE_BOOLEAN]"),
        (json!({ "weight": 3.0 }), "weight must be an integer, but was [3.0]"),
        (json!({ "weight": -1 }), "weight must be in the interval [0..2147483647], but was [-1]"),
        (json!({ "weight": null }), "weight must be a number or string, but was [VALUE_NULL]"),
        (json!({ "x": 1 }), "unknown field name [x], must be one of [input, weight, contexts]"),
        (json!({ "contexts": {} }), "contexts field is not supported for field: [f]"),
        (json!("a\u{1f}b"), "UTF-16 codepoint [0x1f] at position 1 is a reserved character"),
    ] {
        let error = told(&mapper, "f", &json!({ "f": value })).unwrap_err();
        assert!(error.contains(why), "{value}: {error}");
    }
}

#[test]
fn nested_objects_only_give_texts_to_the_document() {
    let lines = |field: Value| json!({ "type": "nested", "properties": { "name": field } });
    let suggested = json!({ "type": "completion" });
    let copied = lines(json!({ "type": "keyword", "copy_to": "f" }));
    let copying = mapper(json!({ "f": suggested, "lines": copied }));
    let doc = json!({ "f": "tea", "lines": [{ "name": "cup" }, { "name": ["mug", "tea"] }] });
    assert_eq!(told(&copying, "f", &doc).unwrap(), ["cup 1 cup", "mug 1 mug", "tea 1 tea"]);

    let error = DocMapper::new(&config(json!({ "lines": lines(suggested) }))).err().unwrap();
    assert!(error.to_string().contains("[lines.name]: type [completion] in nested objects"), "{error}");
}

#[test]
fn contexts_come_with_the_text_or_from_other_fields() {
    let properties = json!({
        "f": { "type": "completion", "contexts": [
            { "name": "kind", "type": "category", "path": "o.kind" },
            { "name": "place", "type": "geo", "precision": 4, "path": "at" },
        ] },
        "o": { "properties": { "kind": { "type": "keyword", "ignore_above": 5 } } },
        "at": { "type": "geo_point" },
    });
    let mapper = mapper(properties);
    let told = |doc: Value| told(&mapper, "f", &doc);
    for (contexts, terms) in [
        (json!({ "kind": "x" }), vec!["0x a 1 a"]),
        (json!({ "kind": ["x", 2, true, "x"] }), vec!["02 a 1 a", "0true a 1 a", "0x a 1 a"]),
        (json!({ "place": { "lat": 52.5, "lon": 13.4 } }), vec!["1u33d a 1 a"]),
        (
            json!({ "place": ["52.5,13.4", "u3", "dr5regw3"] }),
            vec!["1dr5r a 1 a", "1u3 a 1 a", "1u33d a 1 a"],
        ),
    ] {
        let doc = json!({ "f": { "input": "a", "contexts": contexts } });
        assert_eq!(told(doc).unwrap(), terms, "{contexts}");
    }
    let doc = json!({
        "f": ["a", { "input": "b", "contexts": { "kind": "x" } }],
        "o": [{ "kind": ["y", "too long"] }, { "kind": null }],
        "at": [[13.4, 52.5], [13.41, 52.51]],
    });
    let all = ["0x b 1 b", "0y a 1 a", "0y b 1 b", "1u33d a 1 a", "1u33d b 1 b"];
    assert_eq!(told(doc).unwrap(), all);
    // The same text may count differently for each context.
    let of =
        |kind: Value, weight: u32| json!({ "input": "a", "weight": weight, "contexts": { "kind": kind } });
    let doc = json!({ "f": [of("x".into(), 2), of(json!(["y", "z"]), 3), of(json!(["x", "z"]), 1)] });
    assert_eq!(told(doc).unwrap(), ["0x a 2 a", "0y a 3 a", "0z a 3 a"]);
    let doc = json!({ "f": [of("x".into(), 2), { "input": "a", "weight": 3 }], "o": { "kind": "y" } });
    assert_eq!(told(doc).unwrap(), ["0x a 2 a", "0y a 3 a"]);

    for (value, why) in [
        (json!("a"), "Contexts are mandatory in context enabled completion field [f]"),
        (json!({ "input": "a", "contexts": { "kind": [] } }), "Contexts are mandatory"),
        (json!({ "input": "a", "contexts": 3 }), "contexts must be an object or an array , but was"),
        (json!({ "contexts": { "d": "x" } }), "Unknown context name [d], must be one of [kind, place]"),
        (json!({ "contexts": { "kind": null } }), "contexts must be a string, number or boolean or a list"),
        (
            json!({ "contexts": { "kind": [null] } }),
            "context array must have string, number or boolean values",
        ),
        (json!({ "input": "a", "contexts": { "kind": "x\0" } }), "Illegal context"),
    ] {
        let error = told(json!({ "f": value })).unwrap_err();
        assert!(error.contains(why), "{value}: {error}");
    }
}

#[test]
fn sub_fields_have_the_weights_and_the_contexts() {
    let with = |contexts: Value| json!({ "type": "completion", "contexts": contexts });
    let place = |letters: u32| json!({ "name": "place", "type": "geo", "precision": letters });
    let kind = json!({ "name": "kind", "type": "category" });
    let mut parent = with(json!([place(6), kind]));
    parent["fields"] = json!({ "s": with(json!([kind, place(4)])), "t": { "type": "text" } });
    let mapper = mapper(json!({ "f": parent }));
    let doc = json!({ "f": [
        { "input": ["a", "b"], "weight": 2, "contexts": { "kind": ["x", "y"], "place": "52.5,13.4" } },
        { "input": "a", "weight": 3, "contexts": { "kind": "y" } },
    ] });
    let all = ["0x a 2 a", "0x b 2 b", "0y a 3 a", "0y b 2 b", "1u33d a 2 a", "1u33d b 2 b"];
    assert_eq!(told(&mapper, "f.s", &doc).unwrap(), all);

    let refused = |contexts: Value, sub: Value| {
        let mut parent = with(json!([kind]));
        parent["fields"] = json!({ "s": sub });
        let doc = json!({ "f": { "input": "a", "contexts": contexts } });
        told(&self::mapper(json!({ "f": parent })), "f.s", &doc).unwrap_err()
    };
    let plain = refused(json!({ "kind": "x" }), json!({ "type": "completion" }));
    assert!(plain.contains("contexts field is not supported for field: [f.s]"), "{plain}");
    let other = refused(json!({ "kind": "x" }), with(json!([place(4)])));
    assert!(other.contains("Unknown context name [kind], must be one of [place]"), "{other}");
}

#[test]
fn weights_are_known_by_the_place_of_the_term() {
    let mapper = mapper(json!({
        "even": { "type": "completion" },
        "mixed": { "type": "completion" },
        "unused": { "type": "completion" },
    }));
    let dir = tempfile::tempdir().unwrap();
    let scratch = ScratchDirectory::open(dir.path()).unwrap();
    let index = Index::create(scratch.clone(), mapper.schema().clone(), Default::default()).unwrap();
    let mut writer: IndexWriter<TantivyDocument> = index.writer_with_num_threads(1, 20 << 20).unwrap();
    // Weights that need no byte above the greatest of their chunk up to four.
    let weight = |n: u32| match n % 5000 / 1000 {
        0 => 7,
        1 => n % 200,
        2 => n % 60_000,
        3 => n * 997,
        _ => n.wrapping_mul(2_654_435_761) >> 1,
    };
    for n in 0..5500 {
        let text = |word: &str| format!("{word}{n:05}");
        let doc = json!({
            "even": { "input": text("e"), "weight": 9 },
            "mixed": { "input": [text("Aa"), text("ab")], "weight": weight(n) },
        });
        writer.add_document(mapper.build(&n.to_string(), "", &doc).unwrap().doc).unwrap();
    }
    writer.commit().unwrap();
    write_weights(&scratch).unwrap();

    let segment = index.searchable_segments().unwrap().remove(0);
    let reader = tantivy::SegmentReader::open(&segment).unwrap();
    let id = segment.id().uuid_string();
    let open = |name: &str| {
        let field = mapper.completion(name).unwrap().field;
        let weights = Weights::open(index.directory(), &id, mapper.schema().get_field_name(field)).unwrap();
        (reader.inverted_index(field).unwrap(), weights)
    };
    assert!(open("unused").1.is_none());
    for name in ["even", "mixed"] {
        let (terms, weights) = open(name);
        let weights = weights.unwrap();
        let mut stream = terms.terms().stream().unwrap();
        let mut all = Vec::new();
        while stream.advance() {
            all.push(Key::read(stream.key(), false).unwrap().weight);
        }
        assert_eq!(weights.num_terms(), all.len() as u64);
        for range in [0..all.len(), 0..1, 1023..1025, 3000..5500, all.len() - 1..all.len(), 5..5] {
            let chunks = weights.chunks(range.start as u64..range.end as u64).unwrap();
            assert_eq!(chunks.is_empty(), range.is_empty());
            for chunk in &chunks {
                let known = &all[chunk.terms.start as usize..chunk.terms.end as usize];
                assert_eq!(weights.of(chunk).unwrap(), known);
                assert_eq!(Some(chunk.greatest), known.iter().copied().max());
            }
            if let (Some(first), Some(last)) = (chunks.first(), chunks.last()) {
                assert!(first.terms.contains(&(range.start as u64)));
                assert!(last.terms.contains(&(range.end as u64 - 1)));
            }
        }
        assert!(weights.chunks(0..all.len() as u64 + 1).is_err());
    }
}
