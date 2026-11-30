//! Document mapping: JSON values to typed tantivy fields.

use ruskdb_common::{Error, FieldType};
use ruskdb_split::{DocMapper, ID_FIELD, SOURCE_FIELD, parse_date_micros};
use ruskdb_testkit::{index_config, logs_config};
use serde_json::{Value, json};
use tantivy::schema::{OwnedValue, Value as _};

fn mapper() -> DocMapper {
    DocMapper::new(&logs_config("logs")).unwrap()
}

fn build(mapper: &DocMapper, doc: Value) -> Result<(tantivy::TantivyDocument, Option<i64>), Error> {
    mapper.build("id-1", &doc.to_string(), &doc)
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
    let (doc, _) = mapper.build("abc", raw, &serde_json::from_str(raw).unwrap()).unwrap();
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
    assert_eq!(ts, Some(1_767_225_600_250_000));

    // Whole-number floats are accepted for long fields; fractions are not.
    let (doc, _) = build(&mapper, json!({ "status": 200.0 })).unwrap();
    assert_eq!(values(&mapper, &doc, "status"), [OwnedValue::I64(200)]);
    assert!(build(&mapper, json!({ "status": 200.5 })).is_err());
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
            Err(Error::InvalidRequest(message)) => assert!(message.contains(&field), "{message}"),
            other => panic!("expected InvalidRequest for [{field}], got {:?}", other.map(|_| ())),
        }
    }
    assert!(matches!(mapper.build("x", "[]", &json!([])), Err(Error::InvalidRequest(_))));
}

#[test]
fn dotted_fields_read_nested_objects_and_literal_keys() {
    let config = index_config("i", &[("user.name", FieldType::Keyword)], None);
    let mapper = DocMapper::new(&config).unwrap();
    let (nested, _) = build(&mapper, json!({ "user": { "name": "ada" } })).unwrap();
    assert_eq!(values(&mapper, &nested, "user.name"), [OwnedValue::Str("ada".into())]);
    let (literal, _) = build(&mapper, json!({ "user.name": "bob", "user": { "name": "ada" } })).unwrap();
    assert_eq!(values(&mapper, &literal, "user.name"), [OwnedValue::Str("bob".into())]);
    let (absent, _) = build(&mapper, json!({ "user": "flat" })).unwrap();
    assert!(values(&mapper, &absent, "user.name").is_empty());
}

#[test]
fn date_formats() {
    assert_eq!(parse_date_micros(&json!(1_767_225_600_000i64)), Some(1_767_225_600_000_000));
    assert_eq!(parse_date_micros(&json!("1767225600000")), Some(1_767_225_600_000_000));
    assert_eq!(parse_date_micros(&json!("2026-01-01T00:00:00Z")), Some(1_767_225_600_000_000));
    assert_eq!(parse_date_micros(&json!("2026-01-01T05:30:00+05:30")), Some(1_767_225_600_000_000));
    assert_eq!(parse_date_micros(&json!("1969-12-31T23:59:59Z")), Some(-1_000_000));
    assert_eq!(parse_date_micros(&json!("2026-01-01")), None);
    assert_eq!(parse_date_micros(&json!(true)), None);
    assert_eq!(parse_date_micros(&json!(i64::MAX)), None, "overflow must not wrap");
}

#[test]
fn timestamp_comes_only_from_the_configured_field() {
    let config = index_config("i", &[("a", FieldType::Date), ("b", FieldType::Date)], Some("b"));
    let mapper = DocMapper::new(&config).unwrap();
    let (_, ts) = build(&mapper, json!({ "a": 1000, "b": 2000 })).unwrap();
    assert_eq!(ts, Some(2_000_000));
    let (_, ts) = build(&mapper, json!({ "a": 1000 })).unwrap();
    assert_eq!(ts, None);
}
