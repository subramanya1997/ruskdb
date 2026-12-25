//! Runtime fields of the type `lookup`: documents that show what documents of
//! another index have.

use ruskdb_common::{Error, IndexConfig, Problem};
use ruskdb_search::changes_with_time;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn create(cluster: &TestCluster, name: &str, mapping: Value) {
    let config = json!({ "name": name, "format": 3, "mapping": mapping });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
}

/// With fields in the long form, which is how a mapping is kept.
fn lookup(index: &str, input: &str, target: &str, fields: Value) -> Value {
    let long = |field: &Value| if field.is_string() { json!({ "field": field }) } else { field.clone() };
    let fields: Value = fields.as_array().unwrap().iter().map(long).collect();
    json!({ "type": "lookup", "target_index": index, "input_field": input, "target_field": target,
            "fetch_fields": fields })
}

/// Loans of books, whose titles and authors are kept elsewhere.
async fn library() -> TestCluster {
    let cluster = TestCluster::new();
    let people = json!({ "properties": { "name": { "type": "keyword" } } });
    create(&cluster, "people", people).await;
    let books = json!({
        "runtime": { "author": lookup("people", "by", "_id", json!(["name"])) },
        "properties": {
            "code": { "type": "long" },
            "title": { "type": "text" },
            "by": { "type": "keyword" },
            "printed": { "type": "date" },
        }
    });
    create(&cluster, "books", books).await;
    let shown = json!(["title", { "field": "printed", "format": "yyyy" }]);
    let loans = json!({
        "runtime": { "book": lookup("books", "code", "code", shown) },
        "properties": { "code": { "type": "long" }, "to": { "type": "keyword" } }
    });
    create(&cluster, "loans", loans).await;

    let people = [json!({ "_id": "p1", "name": "Ada" }), json!({ "_id": "p2", "name": "Grace" })];
    cluster.ingest_docs("people", &people).await.unwrap();
    let books = [
        json!({ "_id": "x", "code": 1, "title": "On engines", "by": ["p1", "p2"], "printed": "1843-09-01" }),
        json!({ "_id": "y", "code": 2, "title": "On compilers", "by": "p2" }),
        json!({ "_id": "z", "code": 3, "by": "nobody" }),
    ];
    cluster.ingest_docs("books", &books).await.unwrap();
    let loans = [
        [
            json!({ "_id": "a", "code": 1, "to": "Kim" }),
            json!({ "_id": "b", "code": [2, 1, 2], "to": "Kim" }),
        ],
        // A book without a title, and one that is not there.
        [json!({ "_id": "c", "code": [3, 9], "to": "Lee" }), json!({ "_id": "d", "to": "Lee" })],
    ];
    for loans in loans {
        cluster.ingest_docs("loans", &loans).await.unwrap();
    }
    cluster
}

/// What each hit of a search shows, in the order of their ids.
async fn shown(cluster: &TestCluster, index: &str, body: Value) -> Value {
    let found = cluster.search(index, body.clone()).await.unwrap_or_else(|error| panic!("{body}: {error}"));
    found.hits.into_iter().map(|hit| (hit.id, Value::Object(hit.fields))).collect()
}

async fn problem(cluster: &TestCluster, body: Value) -> Problem {
    match cluster.search("loans", body.clone()).await {
        Err(Error::Problem(problem)) => *problem,
        other => panic!("{body}: {other:?}"),
    }
}

/// The reason at the bottom of an error.
fn reason(problem: Problem) -> String {
    let told = serde_json::to_value(problem).unwrap();
    let mut at = &told;
    loop {
        at = match (&at["caused_by"], &at["failed_shards"][0]["reason"]) {
            (cause @ Value::Object(_), _) | (_, cause @ Value::Object(_)) => cause,
            _ => return at["reason"].as_str().unwrap_or_default().to_string(),
        };
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_show_what_others_have() {
    let library = library().await;
    let engines = json!({ "title": ["On engines"], "printed": ["1843"] });
    let compilers = json!({ "title": ["On compilers"] });
    let expected = json!({
        "a": { "book": [engines] },
        // One for each value, in their order.
        "b": { "book": [compilers, engines, compilers] },
        "c": {},
        "d": {},
    });
    assert_eq!(shown(&library, "loans", json!({ "fields": ["book"] })).await, expected);
    assert_eq!(shown(&library, "loans", json!({ "fields": ["bo*"] })).await, expected);
    let nothing = json!({ "a": {}, "b": {}, "c": {}, "d": {} });
    assert_eq!(shown(&library, "loans", json!({ "_source": true })).await, nothing);

    // Beside other fields, and in requests of their own.
    let who = lookup("people", "_id", "name", json!(["name"]));
    let body = json!({ "query": { "term": { "to": "Kim" } }, "size": 1, "sort": "code",
                       "fields": ["to", "book", "who"], "runtime_mappings": { "who": who } });
    assert_eq!(
        shown(&library, "loans", body).await,
        json!({ "a": { "to": ["Kim"], "book": [{ "title": ["On engines"], "printed": ["1843"] }] } })
    );
    let made = json!({ "made": { "type": "long", "script": "emit(doc['code'].size())" },
                       "by_count": lookup("books", "made", "code", json!(["title"])) });
    let body =
        json!({ "query": { "term": { "_id": "a" } }, "fields": ["by_count"], "runtime_mappings": made });
    assert_eq!(
        shown(&library, "loans", body).await,
        json!({ "a": { "by_count": [{ "title": ["On engines"] }] } })
    );
}

/// Fields may go by other names, and may be the same in all documents.
#[tokio::test(flavor = "multi_thread")]
async fn lookups_go_by_any_kind_of_field() {
    let library = library().await;
    let mapping = json!({ "properties": {
        "code": { "type": "keyword" },
        "number": { "type": "alias", "path": "code" },
        "favourite": { "type": "constant_keyword", "value": "x1" },
    } });
    for index in ["shelves", "racks"] {
        create(&library, index, mapping.clone()).await;
    }
    library.ingest_docs("shelves", &[json!({ "_id": "a", "code": "x1" })]).await.unwrap();
    library.ingest_docs("racks", &[json!({ "code": "x1" })]).await.unwrap();
    for input in ["code", "number", "favourite"] {
        for target in ["code", "number", "favourite"] {
            let field = lookup("racks", input, target, json!(["number", "favourite"]));
            let body = json!({ "fields": ["f"], "runtime_mappings": { "f": field } });
            assert_eq!(
                shown(&library, "shelves", body).await,
                json!({ "a": { "f": [{ "number": ["x1"], "favourite": ["x1"] }] } }),
                "{input} {target}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lookups_follow_lookups_but_not_for_ever() {
    let library = library().await;
    let through = |fields: Value| {
        json!({ "fields": ["book"], "query": { "term": { "_id": "a" } },
        "runtime_mappings": { "book": lookup("books", "code", "code", fields) } })
    };
    let ada_and_grace = json!([{ "author": [{ "name": ["Ada"] }, { "name": ["Grace"] }] }]);
    assert_eq!(
        shown(&library, "loans", through(json!(["author"]))).await,
        json!({ "a": { "book": ada_and_grace } })
    );

    let itself = json!({ "runtime": { "next": lookup("ring", "n", "n", json!(["next", "n"])) },
                         "properties": { "n": { "type": "long" } } });
    create(&library, "ring", itself).await;
    library.ingest_docs("ring", &[json!({ "n": 1 })]).await.unwrap();
    let ring = lookup("ring", "code", "n", json!(["next"]));
    let body = json!({ "fields": ["ring"], "runtime_mappings": { "ring": ring } });
    assert_eq!(reason(problem(&library, body).await), "lookup fields may show each other only [5] deep");
}

#[tokio::test(flavor = "multi_thread")]
async fn lookups_that_fail_say_so() {
    let library = library().await;
    let asking = |field: Value| json!({ "fields": ["f"], "runtime_mappings": { "f": field } });
    for (field, status, expected) in [
        (lookup("gone", "code", "code", json!(["title"])), 404, "no such index [gone]"),
        (lookup("books,people", "code", "code", json!(["title"])), 404, "no such index [books,people]"),
        (lookup("books", "to", "code", json!(["title"])), 400, "For input string: \"Kim\""),
    ] {
        let problem = problem(&library, asking(field)).await;
        assert_eq!((problem.status, problem.reason.as_str()), (status, "failed to fetch lookup fields"));
        let reason = reason(problem);
        // Any of the values may be the first to fail.
        assert!(reason == expected || reason == expected.replace("Kim", "Lee"), "{reason}");
    }
    let unknown = asking(lookup("books", "nope", "code", json!(["title"])));
    assert_eq!(
        reason(problem(&library, unknown).await),
        "No field mapping can be found for the field with name [nope]"
    );
    let member = json!({ "y": lookup("books", "code", "code", json!(["title"])) });
    let several = asking(json!({ "type": "composite", "script": "emit('y', 1)", "fields": member }));
    assert_eq!(
        reason(problem(&library, several).await),
        "[y] cannot be a [lookup], as its values come from a script"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn lookups_are_only_shown() {
    let library = library().await;
    let no_values = "Fielddata is not supported on field [book] of type [lookup]";
    for (body, expected) in [
        (
            json!({ "query": { "term": { "book": "x" } } }),
            "Cannot search on field [book] since it is a lookup field.",
        ),
        (
            json!({ "query": { "match": { "book": "x" } } }),
            "Field [book] of type [lookup] does not support match queries",
        ),
        (
            json!({ "query": { "geo_distance": { "book": "1,2", "distance": "1km" } } }),
            "Field [book] is of unsupported type [lookup] for [geo_distance] query",
        ),
        (json!({ "sort": "book" }), no_values),
        (json!({ "sort": [{ "book": { "unmapped_type": "long" } }] }), no_values),
        (json!({ "aggs": { "a": { "terms": { "field": "book" } } } }), no_values),
        (json!({ "docvalue_fields": ["book"] }), no_values),
        (json!({ "script_fields": { "a": { "script": "doc['book'].size()" } } }), no_values),
    ] {
        assert_eq!(reason(problem(&library, body.clone()).await), expected, "{body}");
    }
    let found = library.search("loans", json!({ "query": { "exists": { "field": "book" } } })).await.unwrap();
    assert!(found.hits.is_empty());
}

/// The other index may change while this one does not.
#[tokio::test(flavor = "multi_thread")]
async fn answers_with_lookups_are_not_kept() {
    let library = library().await;
    let body = json!({ "fields": ["book"], "query": { "term": { "_id": "a" } } });
    let before = shown(&library, "loans", body.clone()).await;
    assert_eq!(before["a"]["book"][0]["title"], json!(["On engines"]));
    assert!(library.search.versions("loans").await.unwrap().is_none());
    assert!(library.search.versions("people").await.unwrap().is_some());

    library.ingest_docs("books", &[json!({ "_id": "x", "code": 1, "title": "On looms" })]).await.unwrap();
    let after = shown(&library, "loans", body).await;
    assert_eq!(after, json!({ "a": { "book": [{ "title": ["On looms"] }] } }));

    let own = json!({ "fields": ["b"], "runtime_mappings": { "b": lookup("books", "code", "code", json!(["title"])) } });
    assert!(changes_with_time(&own));
    assert!(!changes_with_time(&json!({ "fields": ["b"] })));
}
