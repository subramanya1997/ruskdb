//! Document mapping: JSON values to typed tantivy fields.

use ruskdb_common::{CURRENT_FORMAT, Error, FieldType, IndexConfig, Mapping};
use ruskdb_split::{DocMapper, ID_FIELD, SOURCE_FIELD};
use ruskdb_testkit::{index_config, logs_config};
use serde_json::{Value, json};
use tantivy::schema::{OwnedValue, Value as _};

fn mapper() -> DocMapper {
    DocMapper::new(&logs_config("logs")).unwrap()
}

/// The document and its first and last time.
type Times = Option<(i64, i64)>;

fn build(mapper: &DocMapper, doc: Value) -> Result<(tantivy::TantivyDocument, Times), Error> {
    mapper.build("id-1", &doc.to_string(), &doc).map(|built| (built.doc, built.times))
}

fn values(mapper: &DocMapper, doc: &tantivy::TantivyDocument, name: &str) -> Vec<OwnedValue> {
    let (field, _) = mapper.field(name).unwrap();
    doc.get_all(field).map(OwnedValue::from).collect()
}

#[test]
fn schema_has_reserved_and_mapped_fields() {
    let mapper = mapper();
    let schema = mapper.schema();
    assert!(schema.get_field(ID_FIELD).is_ok());
    assert!(schema.get_field(SOURCE_FIELD).is_ok());
    for name in ["message", "level", "service", "status", "latency_ms", "ok", "ts"] {
        assert!(mapper.field(name).is_some(), "{name}");
    }
    assert!(mapper.field("nope").is_none());
    assert_eq!(mapper.field("_id").unwrap().1, FieldType::Keyword);
    assert_eq!(mapper.text_fields().len(), 1);
}

#[test]
fn stores_id_and_verbatim_source() {
    let mapper = mapper();
    let raw = r#"{ "message":"hi there",   "extra": {"kept": true} }"#;
    let doc = mapper.build("abc", raw, &serde_json::from_str(raw).unwrap()).unwrap().doc;
    assert_eq!(doc.get_first(mapper.id_field()).unwrap().as_str(), Some("abc"));
    // Byte-for-byte, including whitespace and unmapped fields.
    assert_eq!(doc.get_first(mapper.source_field()).unwrap().as_str(), Some(raw));
}

#[test]
fn coerces_values_to_field_types() {
    let mapper = mapper();
    let (doc, ts) = build(
        &mapper,
        json!({
            "message": "hello", "level": 7, "status": "404", "latency_ms": "1.5",
            "ok": "true", "ts": "2026-01-01T00:00:00.250Z",
        }),
    )
    .unwrap();
    assert_eq!(values(&mapper, &doc, "level"), [OwnedValue::Str("7".into())]);
    assert_eq!(values(&mapper, &doc, "status"), [OwnedValue::I64(404)]);
    assert_eq!(values(&mapper, &doc, "latency_ms"), [OwnedValue::F64(1.5)]);
    assert_eq!(values(&mapper, &doc, "ok"), [OwnedValue::Bool(true)]);
    assert_eq!(ts, Some((1_767_225_600_250_000, 1_767_225_600_250_000)));

    // Fractions are cut off.
    for status in [json!(200.0), json!(200.5), json!("200.5")] {
        let (doc, _) = build(&mapper, json!({ "status": status })).unwrap();
        assert_eq!(values(&mapper, &doc, "status"), [OwnedValue::I64(200)]);
    }
}

#[test]
fn arrays_nulls_and_missing_fields() {
    let mapper = mapper();
    let (doc, ts) = build(&mapper, json!({ "level": ["a", null, "b"], "status": null })).unwrap();
    assert_eq!(values(&mapper, &doc, "level").len(), 2);
    assert!(values(&mapper, &doc, "status").is_empty());
    assert!(values(&mapper, &doc, "message").is_empty());
    assert_eq!(ts, None);
}

#[test]
fn rejects_wrong_types_with_field_name() {
    let mapper = mapper();
    for doc in [
        json!({ "status": "abc" }),
        json!({ "status": true }),
        json!({ "latency_ms": "fast" }),
        json!({ "ok": "yes" }),
        json!({ "ok": 1 }),
        json!({ "ts": "yesterday" }),
        json!({ "ts": {} }),
        json!({ "message": { "nested": 1 } }),
    ] {
        let field = doc.as_object().unwrap().keys().next().unwrap().clone();
        match build(&mapper, doc) {
            Err(Error::Problem(problem)) => {
                assert_eq!((problem.status, problem.kind), (400, "document_parsing_exception"));
                assert!(problem.reason.contains(&format!("[{field}]")), "{}", problem.reason);
            }
            other => panic!("expected a problem with [{field}], got {:?}", other.map(|_| ())),
        }
    }
    assert!(mapper.build("x", "[]", &json!([])).is_err());
}

#[test]
fn dotted_fields_read_nested_objects_and_literal_keys() {
    let config = index_config("i", &[("user.name", FieldType::Keyword)], None);
    let mapper = DocMapper::new(&config).unwrap();
    let names = |doc: Value| {
        let (doc, _) = build(&mapper, doc).unwrap();
        let names = values(&mapper, &doc, "user.name").into_iter();
        names.map(|v| v.as_ref().as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(names(json!({ "user": { "name": "ada" } })), ["ada"]);
    assert_eq!(names(json!({ "user.name": "bob", "user": { "name": "ada" } })), ["ada", "bob"]);
    assert_eq!(names(json!({ "user": [{ "name": "ada" }, { "name": ["bob", null] }] })), ["ada", "bob"]);
    assert!(build(&mapper, json!({ "user": "flat" })).is_err());
    assert!(build(&mapper, json!({ "user.name": { "first": "ada" } })).is_err());

    // An index from before objects were mapped ignores what it cannot read.
    let old = IndexConfig { format: 2, field_order: Vec::new(), ..config };
    let mapper = DocMapper::new(&old).unwrap();
    let (absent, _) = build(&mapper, json!({ "user": "flat" })).unwrap();
    assert!(values(&mapper, &absent, "user.name").is_empty());
}

fn config(mapping: Value) -> IndexConfig {
    let mapping = Mapping::from_request(&mapping).unwrap();
    let mut config = IndexConfig { name: "i".into(), mapping, format: CURRENT_FORMAT, ..Default::default() };
    config.settle();
    config
}

#[test]
fn unknown_fields_are_reported_ignored_or_refused() {
    let doc = json!({ "a": 1, "o": { "b": "x" }, "none": null });
    let missing = |mapping: Value| {
        let mapper = DocMapper::new(&config(mapping)).unwrap();
        mapper.build("1", "{}", &doc).map(|built| built.missing.into_keys().collect::<Vec<_>>())
    };
    assert_eq!(missing(json!({})).unwrap(), ["a", "o"]);
    assert_eq!(missing(json!({ "properties": { "a": { "type": "long" } } })).unwrap(), ["o"]);
    assert_eq!(missing(json!({ "dynamic": false })).unwrap(), [""; 0]);
    assert_eq!(
        missing(json!({ "properties": { "o": { "type": "object", "dynamic": false } } })).unwrap(),
        ["a"]
    );
    assert_eq!(missing(json!({ "enabled": false })).unwrap(), [""; 0]);
    let error = missing(json!({ "dynamic": "strict" })).unwrap_err().to_string();
    assert_eq!(error, "mapping set to strict, dynamic introduction of [a] within [_doc] is not allowed");
    let strict =
        json!({ "dynamic": false, "properties": { "o": { "type": "object", "dynamic": "strict" } } });
    assert!(missing(strict).unwrap_err().to_string().contains("of [b] within [o]"));
    // Those of older indexes do not grow.
    let old = IndexConfig { format: 2, ..config(json!({})) };
    assert!(DocMapper::new(&old).unwrap().build("1", "{}", &doc).unwrap().missing.is_empty());
}

#[test]
fn options_of_fields_are_followed() {
    let mapper = DocMapper::new(&config(json!({ "dynamic": false, "properties": {
        "k": { "type": "keyword", "ignore_above": 3, "null_value": "-", "copy_to": ["all", "o.n"] },
        "all": { "type": "text" },
        "n": { "type": "integer", "ignore_malformed": true, "coerce": false },
        "o": { "properties": { "n": { "type": "keyword" } } },
        "off": { "enabled": false },
        "ip": { "type": "ip" },
    }})))
    .unwrap();
    let system = mapper.system_fields().unwrap();
    let texts = |doc: &tantivy::TantivyDocument, field| {
        doc.get_all(field).map(|v| v.as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let doc = json!({
        "k": ["abc", "abcd", null], "n": ["1", 2], "off": { "k": [{}] }, "ip": ["10.0.0.1", "::1"],
    });
    let (doc, _) = build(&mapper, doc).unwrap();
    assert_eq!(texts(&doc, mapper.field("k").unwrap().0), ["abc", "-"]);
    assert_eq!(texts(&doc, mapper.field("all").unwrap().0), ["abc", "abcd"]);
    assert_eq!(texts(&doc, mapper.field("o.n").unwrap().0), ["abc", "abcd"]);
    assert_eq!(values(&mapper, &doc, "n"), [OwnedValue::I64(2)]);
    assert_eq!(values(&mapper, &doc, "ip").len(), 2);
    assert_eq!(texts(&doc, system.ignored), ["k", "n"]);
    // Only what has no column has to be listed.
    assert_eq!(texts(&doc, system.field_names), ["all"]);
    for bad in [json!({ "_id": "x" }), json!({ "": 1 }), json!({ "a..b": 1 }), json!({ "ip": "10" })] {
        assert!(build(&mapper, bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn a_grown_mapping_only_adds_to_the_schema() {
    let mut config = config(json!({ "properties": {
        "m": { "type": "text", "fields": { "raw": { "type": "keyword" } } }, "z": { "type": "long" },
    }}));
    let before = DocMapper::new(&config).unwrap().schema().clone();
    let more = json!({ "properties": {
        "a": { "type": "text" }, "m": { "type": "text", "fields": {
            "again": { "type": "text", "search_analyzer": "whitespace" }, "raw": { "type": "keyword" },
        }},
    }});
    config.grow(&Mapping::from_request(&more).unwrap()).unwrap();
    let mapper = DocMapper::new(&config).unwrap();
    let after: Vec<_> = mapper.schema().fields().map(|(_, entry)| entry.clone()).collect();
    let before: Vec<_> = before.fields().map(|(_, entry)| entry.clone()).collect();
    assert_eq!(after[..before.len()], before[..]);
    // The new sub-field reads the words its parent has indexed all along.
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(mapper.mapped("m.again").unwrap().field, mapper.mapped("m").unwrap().field);
}

#[test]
fn timestamp_comes_only_from_the_configured_field() {
    let config = index_config("i", &[("a", FieldType::Date), ("b", FieldType::Date)], Some("b"));
    let mapper = DocMapper::new(&config).unwrap();
    let (_, ts) = build(&mapper, json!({ "a": 10_000, "b": 20_000 })).unwrap();
    assert_eq!(ts, Some((20_000_000, 20_000_000)));
    let (_, ts) = build(&mapper, json!({ "b": [20_000, 15_000, 30_000, 25_000] })).unwrap();
    assert_eq!(ts, Some((15_000_000, 30_000_000)));
    let (_, ts) = build(&mapper, json!({ "a": 10_000 })).unwrap();
    assert_eq!(ts, None);
}

#[test]
fn numbers_become_words_as_they_are_written() {
    let mapping = json!({ "properties": {
        "k": { "type": "keyword", "copy_to": "all" }, "all": { "type": "text" },
        "n": { "type": "long", "null_value": 7 }, "m": { "type": "long" },
    }});
    let mapping = Mapping::from_request(&mapping).unwrap();
    let config = IndexConfig { name: "i".into(), mapping, format: CURRENT_FORMAT, ..Default::default() };
    let mapper = DocMapper::new(&config).unwrap();
    let raw = r#"{"k": [1.10, 1E5, 9400110200881234567890, 18446744073709551615, 5, -0, true], "n": [null, "", 3],
                  "m": ""}"#;
    let doc = mapper.build("1", raw, &serde_json::from_str(raw).unwrap()).unwrap().doc;
    let words = ["1.10", "1E5", "9400110200881234567890", "18446744073709551615", "5", "-0", "true"];
    for name in ["k", "all"] {
        let found: Vec<&str> =
            doc.get_all(mapper.mapped(name).unwrap().field).filter_map(|value| value.as_str()).collect();
        assert_eq!(found, words, "{name}");
    }
    let numbers = |name: &str| -> Vec<i64> {
        doc.get_all(mapper.mapped(name).unwrap().field).filter_map(|value| value.as_i64()).collect()
    };
    assert_eq!((numbers("n"), numbers("m")), (vec![7, 7, 3], vec![]));
}

#[test]
fn dynamic_templates_are_checked_before_they_are_needed() {
    let check = |rule: Value| {
        let mapping = json!({ "dynamic_templates": [{ "t": rule }] });
        DocMapper::check(&config(mapping)).err().map(|error| error.to_string())
    };
    for works in [
        json!({ "match": "ip*", "mapping": { "type": "ip" } }),
        json!({ "match_mapping_type": "string", "mapping": { "type": "keyword", "ignore_above": 9 } }),
        json!({ "match_mapping_type": "object", "mapping": { "dynamic": "strict" } }),
        json!({ "match": "*", "mapping": { "type": "{dynamic_type}", "index": false } }),
        json!({ "match": "*", "mapping": { "type": "text", "analyzer": "{name}" } }),
        json!({ "mapping": {} }),
    ] {
        assert_eq!(check(works.clone()), None, "{works}");
    }
    for breaks in [
        json!({ "match": "a", "mapping": { "type": "foo" } }),
        json!({ "match_mapping_type": "*", "mapping": { "type": "scaled_float" } }),
        json!({ "match_mapping_type": "string", "mapping": { "type": "text", "analyzer": "no" } }),
    ] {
        let error = check(breaks.clone()).unwrap_or_default();
        let expected = "Failed to parse mapping: dynamic template [t] has invalid content";
        assert!(error.starts_with(expected), "{breaks}: {error}");
    }
}

#[test]
fn numbers_in_text_are_read_as_java_does() {
    let mapper = DocMapper::new(&config(json!({ "properties": {
        "d": { "type": "double" }, "l": { "type": "long" },
    }})))
    .unwrap();
    let read = |field: &str, text: &str| build(&mapper, json!({ field: text })).is_ok();
    for text in ["1f", "1.5D", " 5 ", "+5", ".5", "5.", "-1e3"] {
        assert!(read("d", text), "{text:?}");
    }
    for text in ["1_0", "inf", "nan", "NaN", "Infinity", "f", "1ff", "--1", "+-1"] {
        assert!(!read("d", text), "{text:?}");
    }
    for (text, works) in [("+5", true), ("1e2", true), ("5.9", true), ("1f", false), (" 5 ", false)] {
        assert_eq!(read("l", text), works, "{text:?}");
    }
}
