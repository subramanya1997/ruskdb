//! Fields whose values a script makes when a document is indexed.

use ruskdb_common::{Error, IndexConfig, Mapping};
use ruskdb_ingest::ItemResult;
use ruskdb_testkit::TestCluster;
use serde_json::{Map, Value, json};

async fn with_fields(properties: Value) -> TestCluster {
    let cluster = TestCluster::new();
    let mapping = Mapping::from_request(&json!({ "dynamic": "strict", "properties": properties })).unwrap();
    let config = json!({ "name": "things", "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    cluster
}

async fn write(cluster: &TestCluster, docs: &[Value]) -> Vec<ItemResult> {
    cluster.ingest_docs("things", docs).await.unwrap()
}

async fn found(cluster: &TestCluster, query: Value) -> String {
    let mut ids = cluster.search_ids("things", json!({ "query": query })).await;
    ids.sort();
    ids.concat()
}

/// The fields of the first hit.
async fn fields(cluster: &TestCluster, body: Value) -> Map<String, Value> {
    std::mem::take(&mut cluster.search("things", body).await.unwrap().hits[0].fields)
}

/// The reasons of an error, the outermost first.
fn reasons(item: &ItemResult) -> Vec<String> {
    let Some(Error::Problem(problem)) = &item.error else { panic!("{item:?}") };
    let mut reasons = Vec::new();
    let mut at = Some(problem);
    while let Some(problem) = at {
        reasons.push(problem.reason.clone());
        reasons.extend(problem.thrown.as_ref().and_then(|thrown| thrown.reason.clone()));
        at = problem.cause.as_ref();
    }
    reasons
}

#[tokio::test(flavor = "multi_thread")]
async fn what_scripts_make_is_indexed() {
    let cluster = with_fields(json!({
        "word": { "type": "keyword" },
        "size": { "type": "long" },
        "text": { "type": "text", "store": true },
        // Reads a field that is made after it.
        "all": { "type": "keyword", "script": "for (w in doc['loud']) emit(w + doc['size'].size())" },
        "loud": { "type": "keyword", "script": "for (w in doc['word']) emit(w.toUpperCase())" },
        "twice": { "type": "long", "store": true, "script": {
            "source": "def size = params._source.size; if (size != null) for (s in size) emit(s * params.by)",
            "params": { "by": 2 }
        } },
        "day": { "type": "date", "format": "yyyy-MM-dd", "script": "emit(86400000L * doc['size'].size())" },
        "flags": { "type": "boolean", "script": "emit(true); emit(false)" },
        "half": { "type": "double", "script": "for (s in doc['size']) emit(s / 2.0)" },
        "home": { "type": "ip", "script": "emit('10.0.0.' + doc['size'].size())" },
        "short": { "type": "keyword", "ignore_above": 2, "script": "for (w in doc['word']) emit(w)" },
        "letters": { "type": "long", "script": "emit(params._fields.text.value.length())" },
        // `field` needs no column of it.
        "copy": { "type": "keyword", "script": "for (t in field('text')) emit(t + field('size').size())" },
        // The column will have a word once, which is not made yet.
        "words": { "type": "long", "script": "emit(doc['word'].size())" },
        "louds": { "type": "long", "script": "emit(doc['loud'].size())" },
        "same": { "type": "keyword", "store": true, "script": "for (w in doc['word']) emit(w)" },
    }))
    .await;
    let docs = [
        json!({ "_id": "a", "word": ["it", "all", "it"], "size": [3, 1, 3], "text": "four" }),
        json!({ "_id": "b", "word": "be", "size": [2], "text": "fives" }),
    ];
    assert!(write(&cluster, &docs).await.iter().all(|item| item.error.is_none()));
    for (query, expected) in [
        (json!({ "term": { "loud": "IT" } }), "a"),
        (json!({ "term": { "all": "BE1" } }), "b"),
        (json!({ "range": { "twice": { "gte": 5 } } }), "a"),
        (json!({ "range": { "day": { "lte": "1970-01-02" } } }), "b"),
        (json!({ "term": { "flags": false } }), "ab"),
        (json!({ "term": { "home": "10.0.0.0/24" } }), "ab"),
        (json!({ "term": { "letters": 5 } }), "b"),
        (json!({ "term": { "copy": "four3" } }), "a"),
        (json!({ "term": { "short": "all" } }), ""),
        (json!({ "term": { "_ignored": "short" } }), "a"),
    ] {
        assert_eq!(found(&cluster, query.clone()).await, expected, "{query}");
    }
    let names = json!(["twice", "day", "flags", "half", "short", "all"]);
    let body =
        json!({ "query": { "ids": { "values": ["a"] } }, "fields": names, "docvalue_fields": ["twice"] });
    // As the scripts give them out, even what is not indexed of it.
    let expected = json!({
        "day": ["1970-01-04"], "flags": [false, true], "half": [0.5, 1.5, 1.5], "short": ["all", "it"],
        "all": ["ALL3", "IT3"], "twice": [6, 2, 6],
    });
    assert_eq!(Value::Object(fields(&cluster, body.clone()).await), expected);
    let stored = json!({ "query": { "ids": { "values": ["a"] } }, "stored_fields": ["twice"] });
    assert_eq!(fields(&cluster, stored).await["twice"], json!([6, 2, 6]));
    let columns =
        json!({ "query": { "ids": { "values": ["a"] } }, "docvalue_fields": ["words", "louds", "same"] });
    let expected = json!({ "words": [3], "louds": [3], "same": ["all", "it"] });
    assert_eq!(Value::Object(fields(&cluster, columns).await), expected);
    let stored = json!({ "query": { "ids": { "values": ["a"] } }, "stored_fields": ["same"] });
    assert_eq!(fields(&cluster, stored).await["same"], json!(["all", "it", "it"]));
    let marked = json!({ "query": { "term": { "loud": "IT" } }, "highlight": { "fields": { "loud": {} } } });
    let marked = cluster.search("things", marked).await.unwrap();
    assert_eq!(marked.hits[0].highlight, Some(json!({ "loud": ["<em>IT</em>"] })));
    let body = json!({
        "size": 0, "aggs": { "w": { "terms": { "field": "loud" } }, "s": { "sum": { "field": "half" } } },
    });
    let counted = cluster.search("things", body).await.unwrap().aggregations.unwrap();
    assert_eq!(counted["w"]["buckets"].as_array().unwrap().len(), 3);
    assert_eq!(counted["s"]["value"], 4.5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_that_fails_refuses_its_document_unless_told_otherwise() {
    let cluster = with_fields(json!({
        "n": { "type": "long" },
        "strict": { "type": "long", "script": "emit(10 / (int) doc['n'].value)" },
        "lenient": { "type": "long", "script": "emit(1); emit(10 / ((int) doc['n'].value - 1))",
                     "on_script_error": "continue" },
        "after": { "type": "long", "script": "emit(doc['lenient'].size())" },
    }))
    .await;
    let docs = [
        json!({ "_id": "a", "n": 0 }),
        json!({ "_id": "b", "n": 1 }),
        json!({ "_id": "c", "n": 2 }),
        json!({ "_id": "d", "n": 2, "after": 5 }),
        json!({ "_id": "e", "n": 2, "after": null }),
    ];
    let items = write(&cluster, &docs).await;
    let expected = ["Error executing script on field [strict]", "runtime error", "/ by zero"];
    assert_eq!(reasons(&items[0]), expected);
    let given = "Cannot index data directly into a field with a [script] parameter";
    assert!(reasons(&items[3]).ends_with(&[given.to_string()]) && reasons(&items[4]).contains(&given.into()));
    assert_eq!(found(&cluster, json!({ "match_all": {} })).await, "bc");
    assert_eq!(found(&cluster, json!({ "term": { "_ignored": "lenient" } })).await, "b");
    assert_eq!(found(&cluster, json!({ "term": { "after": 2 } })).await, "c");
    // What it gave out before it failed does not count.
    let of_b = json!({ "query": { "ids": { "values": ["b"] } }, "fields": ["*"] });
    let expected = json!({ "n": [1], "strict": [10], "after": [0] });
    assert_eq!(Value::Object(fields(&cluster, of_b).await), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_come_to_an_end() {
    for (properties, expected) in [
        (
            json!({ "a": { "type": "long", "script": "emit(doc['b'].value)" },
                    "b": { "type": "long", "script": "emit(doc['a'].value)" } }),
            "Loop in field resolution detected: a->b->a",
        ),
        (
            json!({ "a": { "type": "long", "script": "while (true) { int i = 1; }" } }),
            "The maximum number of statements that can be executed in a loop has been reached.",
        ),
        (
            json!({ "a": { "type": "keyword", "script": "String s = 'x'; while (true) { s += s; }" } }),
            "the script uses more memory than one run may",
        ),
        (
            json!({ "a": { "type": "long", "script": "for (int i = 0; i < 101; ++i) emit(i)" } }),
            "Runtime field [a] is emitting [101] values while the maximum number of values allowed is [100]",
        ),
    ] {
        let cluster = with_fields(properties).await;
        let items = write(&cluster, &[json!({ "_id": "a" })]).await;
        let reasons = reasons(&items[0]);
        assert!(reasons.last().unwrap().starts_with(expected), "{reasons:?}");
    }
}

#[test]
fn fields_with_scripts_have_their_rules() {
    let refused = |field: Value| {
        let mapping = json!({ "properties": { "a": field } });
        Mapping::from_request(&mapping).err().map(|error| error.to_string()).unwrap_or_default()
    };
    for (field, expected) in [
        (json!({ "type": "short", "script": "emit(1)" }), "Unknown parameter [script] for mapper [a]"),
        (json!({ "type": "long", "script": "emit(1)", "null_value": 1 }), "Field [null_value] cannot be set"),
        (json!({ "type": "long", "script": "emit(1)", "copy_to": "b" }), "Cannot define copy_to parameter"),
        (json!({ "type": "long", "script": { "id": "x" } }), "stored scripts are not supported on field [a]"),
        (json!({ "type": "long", "on_script_error": "continue" }), "requires field [script]"),
        (json!({ "type": "long", "script": "emit(1)", "on_script_error": "no" }), "Unknown value [no]"),
        (
            json!({ "type": "long", "script": "emit(1)", "index": false, "doc_values": false }),
            "Cannot define script on field with index:false and doc_values:false",
        ),
    ] {
        let why = refused(field.clone());
        assert!(why.contains(expected), "{field}: {why}");
    }
    assert_eq!(refused(json!({ "type": "long", "script": null })), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn points_are_calculated() {
    let cluster = with_fields(json!({
        "lat": { "type": "double" },
        "at": { "type": "geo_point", "script": "emit(doc['lat'].value, 7.5)" },
        "try": { "type": "geo_point", "script": "emit(doc['lat'].value * 2, 0)", "on_script_error": "continue" },
    }))
    .await;
    let docs = [
        json!({ "_id": "a", "lat": 10 }),
        json!({ "_id": "b", "lat": 80 }),
        json!({ "_id": "c", "lat": 100 }),
        json!({ "_id": "d", "lat": 1, "at": "1,2" }),
    ];
    let written = write(&cluster, &docs).await;
    assert!(written[..2].iter().all(|item| item.error.is_none()));
    assert!(reasons(&written[2]).iter().any(|why| why.starts_with("invalid latitude 100.0;")), "{written:?}");
    let refusal = "Cannot index data directly into a field with a [script] parameter";
    assert!(reasons(&written[3]).iter().any(|why| why == refusal), "{written:?}");
    for (query, expected) in [
        (json!({ "geo_distance": { "distance": "1km", "at": "10,7.5" } }), "a"),
        (json!({ "exists": { "field": "at" } }), "ab"),
        (json!({ "exists": { "field": "try" } }), "a"),
        (json!({ "term": { "_ignored": "try" } }), "b"),
    ] {
        assert_eq!(found(&cluster, query.clone()).await, expected, "{query}");
    }
    let found = fields(&cluster, json!({ "query": { "ids": { "values": ["a"] } }, "fields": ["at"] })).await;
    assert_eq!(found["at"], json!([{ "type": "Point", "coordinates": [7.5, 10.0] }]));
}
