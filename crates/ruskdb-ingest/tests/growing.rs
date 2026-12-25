//! Mappings that grow with what documents bring.

use std::time::Duration;

use ruskdb_common::{CURRENT_FORMAT, Error, IndexConfig, Mapping};
use ruskdb_ingest::{Action, DocInput, MergeOptions, Outcome, Update, Upsert, merge_splits};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

fn config(mapping: Value) -> IndexConfig {
    IndexConfig {
        name: "things".into(),
        mapping: Mapping::from_request(&mapping).unwrap(),
        format: CURRENT_FORMAT,
        ..Default::default()
    }
}

async fn with_mapping(mapping: Value) -> TestCluster {
    let cluster = TestCluster::new();
    cluster.create_index(config(mapping)).await;
    cluster
}

async fn mapping(cluster: &TestCluster) -> Value {
    json!(cluster.metastore.refresh("things").await.unwrap().config.mapping)
}

/// Writes the documents as one batch, all of which must be fine.
async fn write(cluster: &TestCluster, docs: &[Value]) {
    let items = cluster.ingest_docs("things", docs).await.unwrap();
    assert!(items.iter().all(|item| item.error.is_none()), "{items:?}");
}

async fn found(cluster: &TestCluster, query: Value) -> Vec<String> {
    let mut ids = cluster.search_ids("things", json!({ "query": query })).await;
    ids.sort();
    ids
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_define_the_fields_they_bring() {
    let a = with_mapping(json!({})).await;
    let b = TestCluster::on(a.storage.clone(), |_| {});
    write(&a, &[json!({ "_id": "1", "name": "Ball Valve", "size": { "mm": 20 } })]).await;
    // Another node adds fields to those, and its own.
    let more =
        json!({ "_id": "2", "name": "Gate valve", "size": { "in": 0.5 }, "made": "2026-02-03", "new": true });
    write(&b, &[more]).await;
    let text = json!({ "type": "text", "fields": { "keyword": { "type": "keyword", "ignore_above": 256 } } });
    let expected = json!({ "properties": {
        "name": text, "new": { "type": "boolean" }, "made": { "type": "date" },
        "size": { "properties": { "mm": { "type": "long" }, "in": { "type": "float" } } },
    }});
    assert_eq!(mapping(&a).await, expected);
    // The first node had the first split open with fewer fields.
    for cluster in [&a, &b] {
        for (query, ids) in [
            (json!({ "match": { "name": "valve" } }), vec!["1", "2"]),
            (json!({ "term": { "name.keyword": "Ball Valve" } }), vec!["1"]),
            (json!({ "range": { "size.in": { "gte": 0.5 } } }), vec!["2"]),
            (json!({ "range": { "size.mm": { "lte": 20 } } }), vec!["1"]),
            (json!({ "exists": { "field": "size" } }), vec!["1", "2"]),
            (json!({ "exists": { "field": "made" } }), vec!["2"]),
            (json!({ "bool": { "must_not": { "exists": { "field": "new" } } } }), vec!["1"]),
            (json!({ "term": { "size.cm": 2 } }), vec![]),
        ] {
            assert_eq!(found(cluster, query.clone()).await, ids, "{query}");
        }
        let sorted = json!({ "sort": [{ "size.in": "asc" }] });
        assert_eq!(cluster.search_ids("things", sorted).await, ["2", "1"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn new_fields_can_be_runtime_fields() {
    let mapped = json!({ "dynamic": "runtime", "runtime": { "code": { "type": "keyword" } }, "properties": {
        "in": { "properties": {}, "dynamic": "true" },
        "to": { "type": "keyword", "copy_to": ["copy", "in.copy"] },
    }});
    let cluster = with_mapping(mapped).await;
    write(
        &cluster,
        &[
            json!({ "_id": "1", "size": 5, "at": "2026-02-03", "part": { "of": [true] }, "code": 7 }),
            // Whatever comes later has to do with what is there.
            json!({ "_id": "2", "size": "big", "in": { "size": 5 }, "to": "x" }),
        ],
    )
    .await;
    write(&cluster, &[json!({ "_id": "3", "size": "7", "more": 0.5 })]).await;
    let text = json!({ "type": "text", "fields": { "keyword": { "type": "keyword", "ignore_above": 256 } } });
    let expected = json!({
        "dynamic": "runtime",
        "runtime": {
            "code": { "type": "keyword" }, "copy": { "type": "keyword" }, "size": { "type": "long" },
            "at": { "type": "date" }, "part.of": { "type": "boolean" }, "more": { "type": "double" },
        },
        "properties": {
            "in": { "dynamic": "true", "properties": { "size": { "type": "long" }, "copy": text } },
            "to": { "type": "keyword", "copy_to": ["copy", "in.copy"] },
        },
    });
    assert_eq!(mapping(&cluster).await, expected);
    assert_eq!(found(&cluster, json!({ "range": { "size": { "gte": 5 } } })).await, ["1", "3"]);
    assert_eq!(found(&cluster, json!({ "term": { "part.of": true } })).await, ["1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_fields_count_for_the_limit() {
    let mut config = config(json!({ "dynamic": "runtime" }));
    config.settings.insert("mapping.total_fields.limit".into(), "2".into());
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let docs = [json!({ "_id": "1", "a": 1, "b": 2 }), json!({ "_id": "2", "a": 1, "c": 2 })];
    let items = cluster.ingest_docs("things", &docs).await.unwrap();
    assert!(items[0].error.is_none(), "{items:?}");
    let why = items[1].error.as_ref().unwrap().to_string();
    assert!(why.contains("Limit of total fields [2] has been exceeded"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn splits_from_before_and_after_are_merged() {
    let cluster = with_mapping(json!({})).await;
    write(&cluster, &[json!({ "_id": "1", "a": "one two" }), json!({ "_id": "2", "a": "two" })]).await;
    write(&cluster, &[json!({ "_id": "3", "a": "two", "b": "two three", "n": 5 })]).await;
    write(&cluster, &[json!({ "_id": "4", "b": "three", "c": { "d": "two" }, "n": 7 })]).await;
    let queries = [
        json!({ "match": { "a": "two" } }),
        json!({ "match": { "b": "three" } }),
        json!({ "match": { "c.d": "two" } }),
        json!({ "multi_match": { "query": "two", "fields": ["a", "b", "c.d"] } }),
        json!({ "range": { "n": { "gt": 5 } } }),
        json!({ "exists": { "field": "b" } }),
    ];
    let mut before = Vec::new();
    for query in &queries {
        before.push(found(&cluster, query.clone()).await);
    }
    assert_eq!(
        before,
        [vec!["1", "2", "3"], vec!["3", "4"], vec!["4"], vec!["1", "2", "3", "4"], vec!["4"], vec!["3", "4"]]
    );
    // In either order, the one with the fewest fields first or last.
    for newest_first in [false, true] {
        let mut splits = cluster.metastore.refresh("things").await.unwrap().splits.clone();
        if newest_first {
            write(&cluster, &[json!({ "_id": "5", "e": "five" })]).await;
            splits = cluster.metastore.refresh("things").await.unwrap().splits.clone();
            splits.reverse();
        }
        let options = MergeOptions::new(1_000_000);
        let (storage, dir) = (&cluster.storage, cluster.scratch_dir());
        merge_splits(storage, &cluster.metastore, "things", &splits, dir, options).await.unwrap();
        assert_eq!(cluster.num_splits("things").await, 1);
        for (query, ids) in queries.iter().zip(&before) {
            assert_eq!(&found(&cluster, query.clone()).await, ids, "{query}");
        }
    }
    assert_eq!(found(&cluster, json!({ "match": { "e": "five" } })).await, ["5"]);
    // Whoever has not looked since finds the same.
    let fresh = TestCluster::on(cluster.storage.clone(), |_| {});
    assert_eq!(found(&fresh, queries[3].clone()).await, before[3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_define_fields_too() {
    let cluster = with_mapping(json!({ "properties": { "n": { "type": "long" } } })).await;
    write(&cluster, &[json!({ "_id": "1", "n": 1 })]).await;
    let update = |id: &str, doc: Value, upsert: Upsert| DocInput {
        id: Some(id.into()),
        raw: doc.to_string(),
        action: Action::Update(Update { upsert, ..Default::default() }.into()),
        ..Default::default()
    };
    let items = cluster
        .ingest
        .write(
            "things",
            vec![
                update("1", json!({ "o": { "k": "added" } }), Upsert::No),
                update("2", json!({}), Upsert::Document(json!({ "first": "time" }).to_string())),
            ],
        )
        .await
        .unwrap();
    assert_eq!(items.iter().map(|i| i.outcome).collect::<Vec<_>>(), [Outcome::Updated, Outcome::Created]);
    assert_eq!(found(&cluster, json!({ "match": { "o.k": "added" } })).await, ["1"]);
    assert_eq!(found(&cluster, json!({ "match": { "first": "time" } })).await, ["2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mapping_only_grows_so_far() {
    let cluster = TestCluster::new();
    let mut small = config(json!({ "properties": { "n": { "type": "long" } } }));
    small.settings.insert("mapping.total_fields.limit".into(), "3".into());
    cluster.create_index(small).await;
    let docs = [
        json!({ "_id": "1", "a": 1, "b": 1 }),
        json!({ "_id": "2", "n": 1, "c": 1 }),
        json!({ "_id": "3", "n": 2 }),
        json!({ "_id": "4", "b": 3 }),
    ];
    let items = cluster.ingest_docs("things", &docs).await.unwrap();
    let outcomes: Vec<Outcome> = items.iter().map(|item| item.outcome).collect();
    assert_eq!(outcomes, [Outcome::Created, Outcome::Invalid, Outcome::Created, Outcome::Created]);
    let Some(Error::Problem(problem)) = &items[1].error else { panic!("{items:?}") };
    assert_eq!(problem.reason, "failed to parse: Limit of total fields [3] has been exceeded");
    assert_eq!(found(&cluster, json!({ "match_all": {} })).await, ["1", "3", "4"]);
}

/// Whatever becomes a field and whatever does not, every document is kept and
/// says which of its fields cannot be searched.
#[tokio::test(flavor = "multi_thread")]
async fn fields_beyond_the_limit_are_left_out() {
    let small = |limit: &str| {
        let mut small = config(json!({ "properties": { "n": { "type": "long" } } }));
        small.settings.insert("mapping.total_fields.limit".into(), limit.into());
        small.settings.insert("mapping.total_fields.ignore_dynamic_beyond_limit".into(), "true".into());
        small
    };
    // One document, and what is made of it with room for so many fields.
    for (limit, document, fields, ignored) in [
        ("2", json!({ "a": 1, "b": 2 }), vec!["a"], vec!["b"]),
        ("2", json!({ "a": "text" }), vec![], vec!["a"]),
        ("3", json!({ "a": "text", "b": 1 }), vec!["a"], vec!["b"]),
        ("3", json!({ "o": { "x": 1, "y": 2 }, "p": 1 }), vec!["o"], vec!["o.y", "p"]),
        ("2", json!({ "o": { "x": 1 }, "p": 1 }), vec!["o"], vec!["o.x", "p"]),
        ("3", json!({ "a.b.c": 1 }), vec!["a"], vec!["a.b.c"]),
        ("1", json!({ "a": null, "b": [], "o": [{ "x": 1 }, { "y": "z" }] }), vec![], vec!["o"]),
        ("0", json!({ "n": 5, "a": 1 }), vec![], vec!["a"]),
    ] {
        let cluster = TestCluster::new();
        cluster.create_index(small(limit)).await;
        let mut document = document;
        document["_id"] = "1".into();
        write(&cluster, std::slice::from_ref(&document)).await;
        let mapping = mapping(&cluster).await;
        let names = mapping["properties"].as_object().unwrap().keys();
        assert_eq!(names.filter(|name| *name != "n").collect::<Vec<_>>(), fields, "{document}");
        for path in ["a", "b", "o", "p", "o.x", "o.y", "a.b", "a.b.c"] {
            let listed = !found(&cluster, json!({ "term": { "_ignored": path } })).await.is_empty();
            assert_eq!(listed, ignored.contains(&path), "{path} of {document}");
        }
    }

    // Nodes and documents that compete for the last places.
    let a = TestCluster::new();
    a.create_index(small("20")).await;
    let b = TestCluster::on(a.storage.clone(), |_| {});
    let name = |document: usize, field: usize| format!("f{}", (document * 7 + field * 3) % 40);
    let documents: Vec<Value> = (0..60)
        .map(|document| {
            let fields = (0..5).map(|field| (name(document, field), json!(field)));
            let id = ("_id".to_string(), json!(document.to_string()));
            Value::Object(fields.chain([id]).collect())
        })
        .collect();
    futures::join!(write(&a, &documents[..30]), write(&b, &documents[30..]));
    let mapping = a.metastore.refresh("things").await.unwrap().config.mapping.clone();
    assert_eq!(mapping.num_fields(), 20);
    for (id, document) in documents.iter().enumerate() {
        for field in document.as_object().unwrap().keys().filter(|key| *key != "_id") {
            let id = json!({ "ids": { "values": [id.to_string()] } });
            let with = |query: Value| json!({ "bool": { "filter": [id, query] } });
            let query = match mapping.properties.contains_key(field) {
                true => json!({ "exists": { "field": field } }),
                false => json!({ "term": { "_ignored": field } }),
            };
            assert_eq!(found(&a, with(query)).await.len(), 1, "{field} of {document}");
        }
    }
}

/// The outcomes of a batch, with the reason of each error.
async fn outcomes(cluster: &TestCluster, docs: &[Value]) -> Vec<(Outcome, String)> {
    let items = cluster.ingest_docs("things", docs).await.unwrap();
    let reason = |error: Option<Error>| error.map(|error| error.to_string()).unwrap_or_default();
    items.into_iter().map(|item| (item.outcome, reason(item.error))).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_nest_only_so_deep() {
    let cluster = with_mapping(json!({})).await;
    let name = |parts: usize| vec!["a"; parts].join(".");
    let nested = |parts: usize| (0..parts).fold(json!(1), |inner, _| json!({ "b": inner }));
    let too_deep = |path: &str| {
        format!("failed to parse: Limit of mapping depth [20] has been exceeded due to object field [{path}]")
    };
    let docs = [
        json!({ "_id": "1", "c": 1, format!("d.{}", name(5_000)): 1 }),
        json!({ "_id": "2", name(20): 1 }),
        json!({ "_id": "3", format!("d.{}", name(20)): 1 }),
        json!({ "_id": "4", "b": nested(19)["b"] }),
        json!({ "_id": "5", "e": nested(20) }),
        json!({ "_id": "6", format!("d.{}", name(19)): {} }),
        json!({ "_id": "7", format!("d.{}", name(100_000)): null }),
    ];
    let refused = |path: String| (Outcome::Invalid, too_deep(&path));
    let fine = || (Outcome::Created, String::new());
    let (d, e) = (format!("d.{}", name(19)), format!("e{}", ".b".repeat(19)));
    let expected =
        [refused(d.clone()), fine(), refused(d.clone()), fine(), refused(e), refused(d.clone()), refused(d)];
    assert_eq!(outcomes(&cluster, &docs).await, expected);
    assert!(mapping(&cluster).await["properties"].get("c").is_none());

    // What an index allows can be read again by whoever has not seen it.
    let mut deep = config(json!({ "properties": { name(50): { "type": "long" } } }));
    deep.name = "deep".into();
    let create = |config: IndexConfig| cluster.metastore.create_index(config);
    let Err(Error::Problem(why)) = create(deep.clone()).await else { panic!("too deep") };
    assert_eq!(why.reason, "Failed to parse mapping: Limit of mapping depth [20] has been exceeded");
    deep.settings.insert("mapping.depth.limit".into(), "1000".into());
    create(deep).await.unwrap();
    let fresh = TestCluster::on(cluster.storage.clone(), |_| {});
    assert_eq!(fresh.metastore.refresh("deep").await.unwrap().config.mapping.depth(), 50);
    for request in [json!({ name(51): { "type": "long" } }), json!({ name(100_000): { "type": "long" } })] {
        assert!(Mapping::from_request(&json!({ "properties": request })).is_err());
    }
}

/// Nothing can be told about such a template before, for the name of the
/// field is in it.
#[tokio::test(flavor = "multi_thread")]
async fn templates_that_do_not_work_refuse_their_documents_only() {
    let templates = json!([
        { "a": { "match": "a_*", "mapping": { "type": "text", "analyzer": "{name}" } } },
        { "b": { "match": "b_*", "mapping": { "type": "{name}" } } },
    ]);
    let cluster = with_mapping(json!({ "dynamic_templates": templates })).await;
    let docs = [
        json!({ "_id": "1", "x": 1 }),
        json!({ "_id": "2", "a_x": "one", "y": 1 }),
        json!({ "_id": "3", "b_x": "one" }),
        json!({ "_id": "4", "z": 1 }),
    ];
    let found_outcomes = outcomes(&cluster, &docs).await;
    let each: Vec<Outcome> = found_outcomes.iter().map(|(outcome, _)| *outcome).collect();
    assert_eq!(each, [Outcome::Created, Outcome::Invalid, Outcome::Invalid, Outcome::Created]);
    assert!(found_outcomes[1].1.contains("a_x"), "{found_outcomes:?}");
    let long = json!({ "type": "long" });
    assert_eq!(mapping(&cluster).await["properties"], json!({ "x": long, "z": long }));
    // The index is as good as before, here and elsewhere.
    let fresh = TestCluster::on(cluster.storage.clone(), |_| {});
    write(&fresh, &[json!({ "_id": "5", "x": 2 })]).await;
    assert_eq!(found(&fresh, json!({ "match_all": {} })).await, ["1", "4", "5"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_documents_leave_no_fields() {
    let templates = json!([{ "ip": { "match": "ip", "mapping": { "type": "ip" } } }]);
    let cluster = with_mapping(json!({ "dynamic_templates": templates, "numeric_detection": true })).await;
    let docs = [
        json!({ "_id": "1", "x": 1 }),
        // Not for what the mapping says, but for the document before it.
        json!({ "_id": "2", "x": "words", "a": 1 }),
        json!({ "_id": "3", "n": [1, "words"], "b": 1 }),
        json!({ "_id": "4", "n": [1, { "o": 1 }], "b": 1 }),
        json!({ "_id": "5", "o": [{ "p": 1 }, 5], "b": 1 }),
        json!({ "_id": "6", "ip": "words", "b": 1 }),
        json!({ "_id": "7", "nan": "NaN", "b": 1 }),
        json!({ "_id": "8", "word": "nan", "list": [1, 2.5, "3", null, ""], "day": ["2026-01-01", "2026"] }),
    ];
    let of = |field: &str, kind: &str, id: u32, value: &str| {
        format!(
            "failed to parse field [{field}] of type [{kind}] in document with id '{id}'. Preview of field's \
             value: '{value}'"
        )
    };
    let wrong = |reason: String| (Outcome::Invalid, reason);
    let expected = [
        (Outcome::Created, String::new()),
        wrong(of("x", "long", 2, "words")),
        wrong(of("n", "long", 3, "words")),
        wrong(of("n", "long", 4, "{o=1}")),
        wrong("object mapping for [o] tried to parse field [o] as object, but found a concrete value".into()),
        wrong(of("ip", "ip", 6, "words")),
        wrong(of("nan", "float", 7, "NaN")),
        (Outcome::Created, String::new()),
    ];
    assert_eq!(outcomes(&cluster, &docs).await, expected);
    let mapping = mapping(&cluster).await;
    let names: Vec<&String> = mapping["properties"].as_object().unwrap().keys().collect();
    assert_eq!(names, ["day", "list", "word", "x"]);
}

/// Nothing to add must not look like something to add, over and over.
#[tokio::test(flavor = "multi_thread")]
async fn empty_values_change_the_mapping_once() {
    let cluster = with_mapping(json!({ "properties": { "o": { "type": "object" } } })).await;
    let doc = |id: &str| json!({ "_id": id, "o": { "z": null, "l": [], "p": { "q": null } }, "o.r.s": null, "t": [null], "u": {} });
    let version = async || cluster.metastore.refresh("things").await.unwrap().version;
    let before = version().await;
    write(&cluster, &[doc("1")]).await;
    let object = json!({ "type": "object" });
    let expected = json!({ "o": { "properties": { "p": object, "r": object } }, "u": object });
    assert_eq!(mapping(&cluster).await["properties"], expected);
    // One for the fields, one for the document.
    assert_eq!(version().await, before + 2);
    write(&cluster, &[doc("2")]).await;
    assert_eq!(version().await, before + 3);
}

/// Splits that cannot match are left out by the times of their documents.
#[tokio::test(flavor = "multi_thread")]
async fn a_document_can_have_several_times() {
    let mut config = config(json!({ "properties": { "at": { "type": "date" } } }));
    config.timestamp_field = Some("at".into());
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    write(&cluster, &[json!({ "_id": "1", "at": ["2020-01-01", "2026-01-01", "2023-01-01"] })]).await;
    write(&cluster, &[json!({ "_id": "2", "at": "2024-01-01" })]).await;
    for (from, to, ids) in [
        ("2019-12-31", "2020-01-02", vec!["1"]),
        ("2025-12-31", "2026-01-02", vec!["1"]),
        ("2022-12-31", "2024-01-02", vec!["1", "2"]),
        ("2027-01-01", "2028-01-01", vec![]),
    ] {
        let query = json!({ "range": { "at": { "gte": from, "lte": to } } });
        assert_eq!(found(&cluster, query).await, ids, "{from}");
    }
    // The same goes for a document that has been updated.
    let update = DocInput {
        id: Some("2".into()),
        raw: json!({ "at": ["2024-01-01", "2010-01-01"] }).to_string(),
        action: Action::Update(Default::default()),
        ..Default::default()
    };
    cluster.ingest.write("things", vec![update]).await.unwrap();
    assert_eq!(found(&cluster, json!({ "range": { "at": { "lt": "2011-01-01" } } })).await, ["2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_define_the_fields_a_document_had_all_along() {
    let cluster = with_mapping(json!({ "dynamic": false, "properties": { "n": { "type": "long" } } })).await;
    write(&cluster, &[json!({ "_id": "1", "n": 1, "late": "words" })]).await;
    let more = Mapping::from_request(&json!({ "dynamic": true })).unwrap();
    cluster.metastore.commit("things", |manifest| manifest.config.grow(&more).map(|_| ())).await.unwrap();
    let update = |id: &str, doc: Value| DocInput {
        id: Some(id.into()),
        raw: doc.to_string(),
        action: Action::Update(Default::default()),
        ..Default::default()
    };
    let updates = vec![
        update("1", json!({ "n": 2 })),
        update("none", json!({ "other": 1 })),
        update("1", json!({ "k": "x" })),
        update("1", json!({ "n": "words", "bad": 1 })),
    ];
    let items = cluster.ingest.write("things", updates).await.unwrap();
    let outcomes: Vec<Outcome> = items.iter().map(|item| item.outcome).collect();
    assert_eq!(outcomes, [Outcome::Updated, Outcome::Missing, Outcome::Updated, Outcome::Invalid]);
    assert_eq!((items[0].version, items[2].version), (2, 3));
    assert_eq!(found(&cluster, json!({ "match": { "late": "words" } })).await, ["1"]);
    let mapping = mapping(&cluster).await;
    let names: Vec<&String> = mapping["properties"].as_object().unwrap().keys().collect();
    assert_eq!(names, ["k", "late", "n"]);
}

/// Nobody could look for them, and Lucene has no room for them.
#[tokio::test(flavor = "multi_thread")]
async fn endless_keywords_are_refused() {
    let keyword = |options: Value| {
        let mut field = json!({ "type": "keyword" });
        field.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        field
    };
    let cluster = with_mapping(json!({ "properties": {
        "k": keyword(json!({})), "short": keyword(json!({ "ignore_above": 10 })),
        "aside": keyword(json!({ "index": false, "doc_values": false })),
        "whole": { "type": "text", "analyzer": "keyword" },
        "unindexed": { "type": "text", "analyzer": "keyword", "index": false },
    }}))
    .await;
    let long = "é".repeat(16_384);
    let docs = [
        json!({ "_id": "1", "k": &long[2..] }),
        json!({ "_id": "2", "k": long }),
        json!({ "_id": "3", "short": long, "aside": long, "text": long, "unindexed": long }),
        json!({ "_id": "4", "whole": ["a", long] }),
        json!({ "_id": "5", "whole": ["a", &long[2..]] }),
    ];
    let items = cluster.ingest_docs("things", &docs).await.unwrap();
    let outcomes: Vec<Outcome> = items.iter().map(|item| item.outcome).collect();
    use Outcome::{Created, Invalid};
    assert_eq!(outcomes, [Created, Invalid, Created, Invalid, Created]);
    let Some(Error::Problem(problem)) = &items[1].error else { panic!("{items:?}") };
    let why = &problem.cause.as_ref().unwrap().reason;
    assert!(why.contains("immense term in field=\"k\"") && why.contains("'[-61, -87, -61,"), "{why}");
    let Some(Error::Problem(problem)) = &items[3].error else { panic!("{items:?}") };
    assert_eq!(problem.kind, "illegal_argument_exception");
    assert!(problem.reason.contains("immense term in field=\"whole\""), "{}", problem.reason);
    let why = &problem.cause.as_ref().unwrap().reason;
    assert_eq!(why, "bytes can be at most 32766 in length; got 32768");
}

/// Many writers bring fields of their own at the same time, on two nodes.
#[tokio::test(flavor = "multi_thread")]
async fn a_mapping_grows_under_concurrent_writes() {
    let a = with_mapping(json!({})).await;
    let b = TestCluster::on(a.storage.clone(), |_| {});
    let (a, b) = (std::sync::Arc::new(a), std::sync::Arc::new(b));
    let mut writers = Vec::new();
    for writer in 0..12 {
        let cluster = if writer % 2 == 0 { a.clone() } else { b.clone() };
        writers.push(tokio::spawn(async move {
            for round in 0..5 {
                let id = format!("{writer}-{round}");
                let field = format!("f{}", (writer + round) % 8);
                write(&cluster, &[json!({ "_id": id, "all": "x", field: writer })]).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }));
    }
    for writer in writers {
        writer.await.unwrap();
    }
    let fresh = TestCluster::on(a.storage.clone(), |_| {});
    for cluster in [&*a, &*b, &fresh] {
        assert_eq!(
            cluster.search.count("things", Some(json!({ "match": { "all": "x" } }))).await.unwrap(),
            60
        );
        let mut each = 0;
        for field in 0..8 {
            let query = json!({ "exists": { "field": format!("f{field}") } });
            each += cluster.search.count("things", Some(query)).await.unwrap();
        }
        assert_eq!(each, 60);
    }
}
