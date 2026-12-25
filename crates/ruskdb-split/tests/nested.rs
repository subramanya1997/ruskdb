//! What becomes of the nested objects of a document.

use ruskdb_common::{IndexConfig, Mapping};
use ruskdb_split::{Built, DocMapper, Objects};
use ruskdb_testkit::index_config;
use serde_json::{Value, json};
use tantivy::schema::OwnedValue;

fn config(mapping: Value) -> IndexConfig {
    IndexConfig { mapping: Mapping::from_request(&mapping).unwrap(), ..index_config("i", &[], None) }
}

fn mapper(properties: Value) -> DocMapper {
    DocMapper::new(&config(json!({ "properties": properties }))).unwrap()
}

fn build(mapper: &DocMapper, doc: Value) -> Built {
    let built = mapper.build("1", &doc.to_string(), &doc).unwrap();
    assert!(built.missing.is_empty(), "{:?}", built.missing);
    built
}

fn values(mapper: &DocMapper, doc: &tantivy::TantivyDocument, name: &str) -> Vec<Value> {
    let Some((field, _)) = mapper.field(name) else { return Vec::new() };
    let value = |value| match OwnedValue::from(value) {
        OwnedValue::Str(text) => text.into(),
        OwnedValue::I64(number) => number.into(),
        other => panic!("{other:?}"),
    };
    doc.get_all(field).map(value).collect()
}

/// The parent of each object at `path`, and the values it has of `field`.
fn objects(mapper: &DocMapper, built: &Built, path: &str, field: &str) -> Vec<(u32, Vec<Value>)> {
    let level = mapper.level(path).unwrap();
    let of_path = |objects: &&Objects| *objects.path == *path;
    let docs = built.objects.iter().find(of_path).into_iter().flat_map(|objects| &objects.docs);
    docs.map(|(parent, object)| (*parent, values(&level.mapper, object, field))).collect()
}

#[test]
fn each_object_has_its_own_values() {
    let mapper = mapper(json!({
        "name": { "type": "keyword" },
        "a": { "type": "nested", "properties": {
            "k": { "type": "long" },
            "o": { "properties": { "b": { "type": "nested", "properties": { "m": { "type": "long" } } } } },
        } },
    }));
    let doc = json!({ "name": "n", "a": [
        { "k": [1, 2], "o": { "b": { "m": 10 } } },
        null,
        [{ "k": 3 }, { "o": [{ "b": [{ "m": 20 }, {}] }, { "b.m": 21 }] }],
        {},
    ] });
    let built = build(&mapper, doc);
    let one = |parent: u32, value: i64| (parent, vec![json!(value)]);
    assert_eq!(
        objects(&mapper, &built, "a", "a.k"),
        [(0, vec![json!(1), json!(2)]), one(0, 3), (0, vec![]), (0, vec![])]
    );
    assert_eq!(
        objects(&mapper, &built, "a.o.b", "a.o.b.m"),
        [one(0, 10), one(2, 20), (2, vec![]), one(2, 21)]
    );
    // The document has none of it, and an object nothing of the others.
    assert!(mapper.field("a.k").is_none() && mapper.field("a.o.b.m").is_none());
    let level = mapper.level("a").unwrap();
    assert!(level.mapper.field("name").is_none() && level.mapper.field("a.o.b.m").is_none());
    assert_eq!(values(&mapper, &built.doc, "name"), ["n"]);
    // Which fields have a value is known for each object.
    let names = level.mapper.system_fields().unwrap().field_names;
    assert!(built.objects[0].docs.iter().all(|(_, object)| object.get_all(names).next().is_none()));

    // A name with dots goes through objects too, and each makes its own.
    let built = build(&mapper, json!({ "a.k": 1, "a.o.b.m": [2, 3] }));
    assert_eq!(objects(&mapper, &built, "a", "a.k"), [one(0, 1), (0, vec![])]);
    assert_eq!(objects(&mapper, &built, "a.o.b", "a.o.b.m"), [(1, vec![json!(2), json!(3)])]);
    for none in [json!({ "a": null }), json!({ "a": [] }), json!({ "a": [[], null] }), json!({})] {
        assert!(build(&mapper, none).objects.is_empty());
    }
}

#[test]
fn objects_further_out_have_what_is_included_once() {
    let mapper = mapper(json!({
        "all": { "type": "keyword" },
        "a": { "type": "nested", "include_in_parent": true, "include_in_root": true, "properties": {
            "k": { "type": "keyword", "copy_to": ["all", "a.all"] },
            "all": { "type": "keyword" },
            "x": { "type": "nested", "include_in_parent": true, "include_in_root": true, "properties": {
                "y": { "type": "keyword", "copy_to": ["all", "a.all"] },
                "t": { "type": "text", "fields": { "s": { "type": "text" } } },
                "r": { "type": "integer_range" },
                "f": { "type": "flattened" },
            } },
            "z": { "type": "nested", "include_in_root": true, "properties": { "w": { "type": "keyword" } } },
        } },
    }));
    let doc = json!({ "a": [
        { "k": "k1", "x": [{ "y": "y1", "t": "one" }, { "y": "y2", "r": { "gte": 1, "lte": 2 } }] },
        { "k": "k2", "x": { "f": { "g": "h" } }, "z": { "w": "w1" } },
    ] });
    let built = build(&mapper, doc);
    let document = |field| values(&mapper, &built.doc, field);
    assert_eq!(document("a.k"), ["k1", "k2"]);
    assert_eq!(document("a.x.y"), ["y1", "y2"]);
    assert_eq!(document("a.x.t"), ["one"]);
    assert_eq!(document("a.x.t.s"), ["one"]);
    assert_eq!(document("a.x.r"), [1]);
    assert_eq!(document("a.x.f"), ["h"]);
    assert_eq!(document("a.z.w"), ["w1"]);
    assert_eq!(document("all"), ["k1", "y1", "y2", "k2"]);
    assert_eq!(document("a.all"), ["k1", "y1", "y2", "k2"]);
    let of = |path, field| objects(&mapper, &built, path, field);
    assert_eq!(of("a", "a.x.y"), [(0, vec![json!("y1"), json!("y2")]), (0, vec![])]);
    assert_eq!(of("a", "a.all"), [(0, vec![json!("k1"), json!("y1"), json!("y2")]), (0, vec![json!("k2")])]);
    assert_eq!(of("a", "a.z.w"), [(0, vec![]), (0, vec![])]);
    assert_eq!(of("a.z", "a.z.w"), [(1, vec![json!("w1")])]);
}

#[test]
fn a_word_comes_once_in_each_object() {
    let mapper = mapper(json!({
        "k": { "type": "keyword" },
        "a": { "type": "nested", "include_in_root": true, "properties": {
            "k": { "type": "keyword" },
            "b": { "type": "nested", "include_in_parent": true, "properties": { "k": { "type": "keyword" } } },
        } },
    }));
    let doc = json!({ "k": ["x", "x"], "a": [
        { "k": ["x", "y", "x"], "b": [{ "k": ["x", "x"] }, { "k": ["z", "x", "z"] }] },
        { "k": "x", "b": { "k": "x" } },
        { "k": ["y", "x"] },
    ] });
    let built = build(&mapper, doc);
    let of = |path, field| objects(&mapper, &built, path, field);
    let words = |parent: u32, words: &[&str]| (parent, words.iter().map(|word| json!(word)).collect());
    assert_eq!(of("a", "a.k"), [words(0, &["x", "y"]), words(0, &["x"]), words(0, &["y", "x"])]);
    assert_eq!(of("a.b", "a.b.k"), [words(0, &["x"]), words(0, &["z", "x"]), words(1, &["x"])]);
    // What is included is that of several objects, and comes once as well.
    assert_eq!(of("a", "a.b.k"), [words(0, &["x", "z"]), words(0, &["x"]), words(0, &[])]);
    assert_eq!(values(&mapper, &built.doc, "k"), ["x"]);
    assert_eq!(values(&mapper, &built.doc, "a.k"), ["x", "y"]);
}

#[test]
fn there_is_a_limit_to_objects_and_to_levels() {
    let nested = json!({ "properties": { "a": { "type": "nested", "properties": {
        "b": { "type": "nested" },
    } } } });
    let mut config = config(nested);
    config.settings.insert("mapping.nested_objects.limit".into(), "3".into());
    let mapper = DocMapper::new(&config).unwrap();
    assert_eq!(build(&mapper, json!({ "a": [{}, { "b": {} }] })).objects.len(), 2);
    for doc in [json!({ "a": [{}, {}, {}, {}] }), json!({ "a": { "b": [{}, {}, {}] } })] {
        let error = mapper.build("1", &doc.to_string(), &doc).err().unwrap().to_string();
        assert!(error.contains("nested documents has exceeded the allowed limit of [3]"), "{error}");
    }
    let error = mapper.build("1", "", &json!({ "a": [1] })).err().unwrap().to_string();
    assert!(error.contains("tried to parse field [a] as object"), "{error}");
}

#[test]
fn new_fields_are_found_in_objects() {
    let mapping = json!({ "properties": { "a": { "type": "nested" }, "s": { "type": "nested", "dynamic": "strict" } } });
    let mut config = config(mapping);
    let doc = json!({ "a": [{ "n": 1 }, { "o": { "t": "text" } }] });
    let built = DocMapper::new(&config).unwrap().build("1", &doc.to_string(), &doc).unwrap();
    config.discover(&built.missing).unwrap();
    assert_eq!(config.mapping.nested().len(), 2);
    let mapper = DocMapper::new(&config).unwrap();
    let built = build(&mapper, doc);
    assert_eq!(objects(&mapper, &built, "a", "a.n"), [(0, vec![json!(1)]), (0, vec![])]);
    assert_eq!(objects(&mapper, &built, "a", "a.o.t.keyword"), [(0, vec![]), (0, vec![json!("text")])]);
    let doc = json!({ "s": { "n": 1 } });
    let error = mapper.build("1", &doc.to_string(), &doc).err().unwrap().to_string();
    assert!(error.contains("dynamic introduction of [n] within [s] is not allowed"), "{error}");
}

#[test]
fn names_with_dots_lead_into_objects() {
    let long = json!({ "type": "long" });
    let mut config = config(json!({ "subobjects": false, "properties": {
        "o.a": { "type": "nested", "properties": {
            "k": long, "p": { "subobjects": false, "properties": { "q": long, "q.r": long } },
        } },
        "o.all": { "type": "long" }, "o.c": { "type": "constant_keyword", "value": "x" },
        "o.k": { "type": "alias", "path": "o.all" },
    } }));
    let doc = json!({
        "o.a": [{ "k": 1, "p": { "q": 2, "q.r": 3 } }, { "p.q.r": 4, "new": { "n": 5 } }],
        "o": { "a": { "k": 6 }, "all": 7 }, "o.a.k": 8,
    });
    let found = DocMapper::new(&config).unwrap().build("1", &doc.to_string(), &doc).unwrap();
    config.discover(&found.missing).unwrap();
    let mapper = DocMapper::new(&config).unwrap();
    let built = build(&mapper, doc);
    let mut each: Vec<Value> = ["k", "p.q", "p.q.r", "new.n"]
        .map(|name| objects(&mapper, &built, "o.a", &format!("o.a.{name}")))
        .into_iter()
        .map(|objects| objects.into_iter().map(|(_, values)| Value::from(values)).collect())
        .collect();
    for values in &mut each {
        values.as_array_mut().unwrap().sort_by_key(Value::to_string);
    }
    assert_eq!(each[0], json!([[1], [6], [8], []]));
    assert_eq!(each[1], json!([[2], [], [], []]));
    assert_eq!(each[2], json!([[3], [4], [], []]));
    assert_eq!(each[3], json!([[5], [], [], []]));
    assert_eq!(values(&mapper, &built.doc, "o.all"), [json!(7)]);

    // What the mapping says of names and constants holds for objects as well.
    let level = &mapper.level("o.a").unwrap().mapper;
    assert_eq!(level.own_name("o.k"), "o.all");
    assert_eq!(level.constant("o.c").and_then(|field| field.value()), Some("x"));
    assert!(level.mapped("o.k").is_none() && level.mapped("o.a.k").is_some());
}
