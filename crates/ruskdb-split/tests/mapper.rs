//! Document mapping: JSON values to typed tantivy fields.

use std::borrow::Cow;

use ruskdb_common::{CURRENT_FORMAT, Error, FieldType, IndexConfig, Mapping, NewFields};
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
        mapper.build("1", "{}", &doc).map(|built| built.missing.properties.into_keys().collect::<Vec<_>>())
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

/// The first document that stands for several brings a column that the
/// mapping does not show, after the fields there are.
#[test]
fn documents_say_how_many_they_stand_for() {
    let mut config = config(json!({ "dynamic": "strict", "properties": { "z": { "type": "long" } } }));
    let before = DocMapper::new(&config).unwrap();
    let missing = before.build("1", "{}", &json!({ "z": 1, "_doc_count": 2 })).unwrap().missing;
    let mapping = config.mapping.clone();
    assert!(config.discover(&missing).unwrap() && !config.discover(&missing).unwrap());
    assert_eq!(config.mapping, mapping);
    let more = Mapping::from_request(&json!({ "properties": { "a": { "type": "long" } } })).unwrap();
    assert!(config.discover(&NewFields { properties: more.properties, ..NewFields::default() }).unwrap());

    let mapper = DocMapper::new(&config).unwrap();
    let names = |mapper: &DocMapper| {
        mapper.schema().fields().map(|(_, field)| field.name().to_string()).collect::<Vec<_>>()
    };
    let old = names(&before);
    assert_eq!(names(&mapper), [&old[..], &["_doc_count".to_string(), "a".to_string()]].concat());

    let field = mapper.doc_count().unwrap();
    let count = |value: Value| {
        let built = mapper.build("1", "{}", &json!({ "_doc_count": value })).map_err(|e| match e {
            Error::Problem(problem) => problem.cause.unwrap().reason,
            other => panic!("{other}"),
        })?;
        Ok::<_, String>(built.doc.get_first(field).and_then(|count| count.as_u64()))
    };
    for (value, expected) in
        [(json!(7), Some(7)), (json!([3]), Some(3)), (json!(1e3), Some(1000)), (json!([]), None)]
    {
        assert_eq!(count(value), Ok(expected));
    }
    for (value, why) in [
        (json!(0), "must be a positive integer. Value [0]"),
        (json!(1.5), "cannot be converted to Integer"),
        (json!([1, 2]), "Arrays are not allowed"),
        (json!("3"), "but found [VALUE_STRING]"),
        (json!(1u64 << 31), "out of range of int"),
        (json!(1e300), "out of range of int"),
    ] {
        let error = count(value).unwrap_err();
        assert!(error.contains(why), "{error}");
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

/// The fields of a schema with what each of them costs.
fn schema_of(mapping: Value) -> Value {
    let schema = serde_json::to_value(DocMapper::new(&config(mapping)).unwrap().schema()).unwrap();
    let own = |entry: &&Value| !entry["name"].as_str().unwrap().starts_with('_');
    schema.as_array().unwrap().iter().filter(own).cloned().collect()
}

#[test]
fn only_what_is_asked_for_is_in_the_schema() {
    let words = |tokenizer: &str, record: &str, norms: bool| json!({ "record": record, "fieldnorms": norms, "tokenizer": tokenizer });
    let text = |name: &str, indexing: Value, fast: bool| {
        let mut options = json!({ "indexing": indexing, "stored": false, "fast": fast });
        options.as_object_mut().unwrap().retain(|_, value| !value.is_null());
        json!({ "name": name, "type": "text", "options": options })
    };
    let bytes = |name: &str, fast: bool| {
        json!({ "name": name, "type": "bytes",
                "options": { "indexed": false, "fieldnorms": false, "fast": fast, "stored": false } })
    };
    let whole_numbers = json!({
        "name": "f", "type": "i64",
        "options": { "indexed": true, "fieldnorms": false, "fast": true, "stored": false },
    });
    let ends = |kind: &str| {
        let options = json!({ "indexed": false, "fieldnorms": false, "fast": true, "stored": false });
        ["f", "f..to"].map(|name| json!({ "name": name, "type": kind, "options": options }))
    };
    for (field, wanted) in [
        // What there was before any of the other types.
        (json!({ "type": "text" }), text("f", words("ruskdb:f", "position", true), false)),
        (json!({ "type": "text", "index": false }), text("f", Value::Null, false)),
        (json!({ "type": "keyword" }), text("f", words("raw", "basic", false), true)),
        (
            json!({ "type": "keyword", "split_queries_on_whitespace": true }),
            text("f", words("raw", "basic", false), true),
        ),
        (json!({ "type": "text", "doc_values": true }), text("f", words("ruskdb:f", "position", true), true)),
        (json!({ "type": "text", "doc_values": true, "index": false }), text("f", Value::Null, true)),
        (json!({ "type": "match_only_text" }), text("f", words("ruskdb:f", "position", false), false)),
        // The parts of it are looked up in its own words.
        (json!({ "type": "search_as_you_type" }), text("f", words("ruskdb:f", "position", true), false)),
        (json!({ "type": "binary" }), bytes("f", false)),
        (json!({ "type": "binary", "doc_values": true }), bytes("f", true)),
        (json!({ "type": "long" }), whole_numbers.clone()),
        // They are terms in any case.
        (json!({ "type": "long", "index_terms": true }), whole_numbers.clone()),
        (json!({ "type": "token_count", "analyzer": "standard" }), whole_numbers),
    ] {
        let found = schema_of(json!({ "properties": { "f": field } }));
        assert_eq!(found, json!([wanted]), "{field}");
    }
    for (kind, held) in [("integer_range", "i64"), ("date_range", "i64"), ("ip_range", "ip_addr")] {
        let found = schema_of(json!({ "properties": { "f": { "type": kind } } }));
        assert_eq!(found, json!(ends(held)), "{kind}");
    }
    let whole = words("raw", "basic", false);
    for (options, indexing, fast) in [
        (json!({}), whole.clone(), true),
        (json!({ "index": false }), Value::Null, true),
        (json!({ "doc_values": false }), whole, false),
    ] {
        let mut field = json!({ "type": "flattened" });
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        let wanted = json!([text("f", indexing.clone(), fast), text("f..keyed", indexing, fast)]);
        assert_eq!(schema_of(json!({ "properties": { "f": field } })), wanted, "{options}");
    }
    let column = &ends("i64")[0];
    let cells = json!({
        "name": "f..cells", "type": "u64",
        "options": { "indexed": true, "fieldnorms": false, "fast": false, "stored": false },
    });
    let mut nothing = column.clone();
    nothing["options"]["fast"] = false.into();
    for (options, wanted) in [
        (json!({}), json!([column, cells])),
        (json!({ "index": false }), json!([column])),
        // What is found by its cell is compared with the column.
        (json!({ "doc_values": false }), json!([column, cells])),
        (json!({ "doc_values": false, "index": false }), json!([nothing])),
    ] {
        let mut field = json!({ "type": "geo_point" });
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        assert_eq!(schema_of(json!({ "properties": { "f": field } })), wanted, "{options}");
    }
}

#[test]
fn columns_are_not_shared_by_name() {
    for (kind, column) in [
        ("long_range", "x..to"),
        ("geo_point", "x..cells"),
        ("point", "x..cells"),
        ("geo_shape", "x..to"),
        ("shape", "x..shape"),
        ("geo_shape", "x..map"),
        ("flattened", "x..keyed"),
    ] {
        let of =
            |fields: Value| DocMapper::new(&config(json!({ "subobjects": false, "properties": fields })));
        let long = json!({ "type": "long" });
        let error = of(json!({ "x": { "type": kind }, column: long })).map(drop).unwrap_err().to_string();
        assert!(error.contains(&format!("type [{kind}] beside a field [{column}]")), "{error}");
        of(json!({ "x": { "type": kind }, column: { "type": "alias", "path": "x" }, "y": long })).unwrap();
        of(json!({ "x": long, column: long })).unwrap();
    }
}

#[test]
fn shapes_have_columns_and_cells() {
    let names = |kind: &str, options: Value| {
        let mut field = json!({ "type": kind });
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        let fields = schema_of(json!({ "properties": { "f": field } }));
        let used = fields.as_array().unwrap().iter().filter(|field| {
            let options = &field["options"];
            options["fast"] == true || options["indexed"] == true
        });
        used.map(|field| field["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>().join(" ")
    };
    let all = "f f..to f..shape f..map f..cells";
    for (kind, options, wanted) in [
        ("shape", json!({}), all),
        ("geo_shape", json!({}), all),
        // Those that are found by their cells are compared with the columns.
        ("geo_shape", json!({ "doc_values": false }), all),
        ("geo_shape", json!({ "index": false }), "f f..to f..shape f..map"),
        ("geo_shape", json!({ "index": false, "doc_values": false }), ""),
        ("point", json!({}), "f f..cells"),
    ] {
        assert_eq!(names(kind, options.clone()), wanted, "{kind} {options}");
    }
}

#[test]
fn all_shapes_of_a_document_are_held_together() {
    let mapper = DocMapper::new(&config(json!({ "properties": {
        "g": { "type": "geo_shape" }, "s": { "type": "shape" },
    }})))
    .unwrap();
    let count = |document: Value| {
        let (doc, _) = build(&mapper, document).unwrap();
        ["g", "g..to", "g..shape", "s..shape"].map(|name| {
            let field = mapper.schema().get_field(name).unwrap();
            doc.get_all(field).count()
        })
    };
    let line = "LINESTRING (1 2, 3 4)";
    assert_eq!(count(json!({ "g": line })), [1, 1, 1, 0]);
    assert_eq!(count(json!({ "g": [line, [line, "POINT (1 2)"]], "s": line })), [1, 1, 1, 1]);
    // A place is no more than its corner.
    assert_eq!(count(json!({ "g": { "type": "Point", "coordinates": [1, 2] } })), [1, 1, 0, 0]);
    assert_eq!(count(json!({ "g": "GEOMETRYCOLLECTION EMPTY", "s": [] })), [0, 0, 0, 0]);
    // One value of a column cannot have all of it.
    let long: Vec<String> = (0..20_000).map(|n| format!("{} {}", n % 170, n % 80)).collect();
    let [_, _, pieces, _] = count(json!({ "g": format!("LINESTRING ({})", long.join(", ")) }));
    assert!(pieces > 1);
    for (shape, why) in [
        (json!("CIRCLE (1 2 3)"), "CIRCLE geometry is not supported"),
        (json!("POLYGON ((0 0, 9 9, 9 0, 0 9, 0 0))"), "self-intersection"),
        (json!("POLYGON EMPTY"), "at least 4 polygon points required"),
        (json!("BBOX (1, 2, 91, 0)"), "invalid latitude 91.0"),
        (json!(5), "shape must be an object"),
    ] {
        let Err(Error::Problem(problem)) = build(&mapper, json!({ "g": shape })) else { panic!("{shape}") };
        let cause = problem.cause.as_ref().map(|cause| cause.reason.clone()).unwrap_or_default();
        assert!(cause.contains(why), "{shape}: {problem:?}");
    }
}

#[test]
fn stored_values_are_held_apart_if_the_source_may_lack_them() {
    let raw = r#"{"a":["x",null,7],"b":"y","n":1.50}"#;
    let fields = json!({
        "a": { "type": "keyword", "store": true }, "b": { "type": "keyword" }, "n": { "type": "double" },
    });
    let whole = schema_of(json!({ "properties": fields }));
    for (source, kept, apart) in [
        (json!({}), Some(raw), None),
        (json!({ "excludes": ["a"] }), Some(r#"{"b":"y","n":1.50}"#), Some(r#"{"a":["x",7]}"#)),
        (json!({ "enabled": false }), None, Some(r#"{"a":["x",7]}"#)),
    ] {
        let mapping = json!({ "_source": source, "properties": fields });
        // Splits from before sources could be left out are still read.
        assert_eq!(schema_of(mapping.clone()), whole);
        let mapper = DocMapper::new(&config(mapping)).unwrap();
        let source = |doc: &tantivy::TantivyDocument| {
            let source = mapper.source_of(doc, 0, |_| true, || panic!("it has no vectors"));
            source.unwrap().map(Cow::into_owned)
        };
        let doc = mapper.build("1", raw, &serde_json::from_str(raw).unwrap()).unwrap().doc;
        assert_eq!((source(&doc).as_deref(), mapper.held_apart(&doc)), (kept, apart));
        let raw = r#"{"b":"y"}"#;
        let doc = mapper.build("2", raw, &serde_json::from_str(raw).unwrap()).unwrap().doc;
        assert_eq!((source(&doc).as_deref(), mapper.held_apart(&doc)), (kept.map(|_| raw), None));
    }
}

#[test]
fn a_field_with_a_column_has_its_own_words() {
    let mapping = |first: bool, second: bool| {
        json!({ "properties": { "f": { "type": "text", "doc_values": first, "fields": {
            "g": { "type": "text", "search_analyzer": "whitespace", "doc_values": second },
        }}}})
    };
    let mapper = |first, second| DocMapper::new(&config(mapping(first, second))).unwrap();
    for (first, second, same) in [(false, false, true), (true, false, true), (false, true, false)] {
        let mapper = mapper(first, second);
        assert_eq!(mapper.field("f").unwrap().0 == mapper.field("f.g").unwrap().0, same);
        assert_eq!(mapper.mapped("f.g").unwrap().stored_as == "f", same);
    }
}

#[test]
fn bytes_are_only_read_if_anybody_can_ask_for_them() {
    let mapper = DocMapper::new(&config(json!({ "properties": {
        "b": { "type": "binary" }, "s": { "type": "binary", "store": true },
        "d": { "type": "binary", "doc_values": true },
    }})))
    .unwrap();
    let system = mapper.system_fields().unwrap();
    let (doc, _) = build(&mapper, json!({ "b": ["?", 5], "s": "AAAA", "d": ["AQ\n==", "", null] })).unwrap();
    assert!(values(&mapper, &doc, "b").is_empty());
    assert_eq!(values(&mapper, &doc, "d"), [OwnedValue::Bytes(vec![1]), OwnedValue::Bytes(Vec::new())]);
    let listed: Vec<_> = doc.get_all(system.field_names).filter_map(|value| value.as_str()).collect();
    assert_eq!(listed, ["s"]);
    for bad in [json!({ "b": {} }), json!({ "s": "?" }), json!({ "d": 5 }), json!({ "d": "AQ" })] {
        assert!(build(&mapper, bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn words_are_counted_as_analyzed() {
    let count = |options: Value, values: Value| {
        let mut field = json!({ "type": "token_count", "analyzer": "a" });
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        let mut config = config(json!({ "properties": { "n": field } }));
        config.analysis = serde_json::from_value(json!({
            "analyzer": { "a": { "type": "custom", "tokenizer": "whitespace", "filter": ["stop", "two"] } },
            "filter": { "two": { "type": "shingle", "max_shingle_size": 2 } },
        }))
        .unwrap();
        let mapper = DocMapper::new(&config).unwrap();
        let (doc, _) = build(&mapper, json!({ "n": values })).unwrap();
        let counts = self::values(&mapper, &doc, "n").into_iter();
        counts.map(|value| value.as_ref().as_i64().unwrap()).collect::<Vec<_>>()
    };
    let texts = json!(["old boat", "the old boat on the", "", 7, null]);
    assert_eq!(count(json!({}), texts.clone()), [2, 5, 0, 1]);
    let bare = json!({ "enable_position_increments": false, "null_value": 9 });
    assert_eq!(count(bare, texts), [2, 3, 0, 1, 9]);
}

#[test]
fn values_of_an_array_are_as_far_apart_as_asked() {
    let gaps = |gap: Option<u64>| {
        let mut field = json!({ "type": "text" });
        if let Some(gap) = gap {
            field["position_increment_gap"] = gap.into();
        }
        let mapper = DocMapper::new(&config(json!({ "properties": { "f": field } }))).unwrap();
        let mut analyzer = mapper.tokenizers().get("ruskdb:f").unwrap();
        let mut stream = analyzer.token_stream("one two");
        let mut last = (0, 0);
        while let Some(token) = stream.next() {
            last = (token.position, token.position_length);
        }
        last
    };
    assert_eq!([gaps(None), gaps(Some(0)), gaps(Some(7))], [(1, 100), (1, 0), (1, 7)]);

    // One without words has a gap as well, which tantivy does not know of.
    let mapper = DocMapper::new(&config(json!({ "properties": { "f": { "type": "text" } } }))).unwrap();
    let (doc, _) = build(&mapper, json!({ "f": ["a", "", " - ", "b", "c", ""] })).unwrap();
    let texts: Vec<_> = doc.get_all(mapper.field("f").unwrap().0).collect();
    let [first, second, third] = &texts[..] else { panic!("{texts:?}") };
    assert_eq!([first.as_str(), third.as_str()], [Some("a"), Some("c")]);
    let tokens = &second.as_pre_tokenized_text().unwrap().tokens;
    assert_eq!((tokens.len(), tokens[0].position, tokens[0].position_length), (1, 200, 100));
}
