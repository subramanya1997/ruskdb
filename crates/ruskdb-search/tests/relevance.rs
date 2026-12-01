//! Queries a product search is built from: several fields at once, boosts,
//! prefixes and wildcards, near misses, and highlighting.

use ruskdb_common::FieldType;
use ruskdb_testkit::{TestCluster, index_config};
use serde_json::{Value, json};

async fn catalogue() -> TestCluster {
    let cluster = TestCluster::new();
    cluster
        .create_index(index_config(
            "products",
            &[
                ("name", FieldType::Text),
                ("description", FieldType::Text),
                ("brand", FieldType::Keyword),
                ("part_number", FieldType::Keyword),
                ("stock", FieldType::Long),
            ],
            None,
        ))
        .await;
    let product = |id: &str, name: &str, description: &str, brand: &str, part: &str, stock: i64| {
        json!({ "_id": id, "name": name, "description": description, "brand": brand,
                "part_number": part, "stock": stock })
    };
    let docs = [
        product(
            "valve-brass",
            "Brass ball valve",
            "Full port lever handle for water lines",
            "Apollo",
            "77CLF-105-01",
            4,
        ),
        product(
            "valve-pvc",
            "PVC check valve",
            "Swing check for drain lines, not a ball type",
            "Spears",
            "S1520-10",
            0,
        ),
        product(
            "elbow",
            "Copper elbow 90 degree",
            "Wrot copper fitting for a ball valve assembly",
            "Nibco",
            "607-12",
            9,
        ),
        product(
            "pipe",
            "Copper pipe type L",
            "Hard drawn copper pipe sold by the foot",
            "Mueller",
            "LH04010",
            2,
        ),
        product(
            "cement",
            "PVC cement",
            "Regular body clear cement for pipe and valve fittings",
            "Oatey",
            "31013",
            7,
        ),
    ];
    // Two splits, so every case also crosses a split boundary.
    cluster.ingest_docs("products", &docs[..3]).await.unwrap();
    cluster.ingest_docs("products", &docs[3..]).await.unwrap();
    cluster
}

async fn ranked(cluster: &TestCluster, query: Value) -> Vec<String> {
    cluster.search_ids("products", json!({ "query": query })).await
}

async fn found(cluster: &TestCluster, query: Value) -> Vec<String> {
    let mut ids = ranked(cluster, query).await;
    ids.sort();
    ids
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_match_searches_several_fields() {
    let c = catalogue().await;
    // In either field.
    let both = json!({ "multi_match": { "query": "valve", "fields": ["name", "description"] } });
    assert_eq!(found(&c, both).await, ["cement", "elbow", "valve-brass", "valve-pvc"]);
    // No field list means every text field; a pattern picks fields by name.
    assert_eq!(found(&c, json!({ "multi_match": { "query": "drawn" } })).await, ["pipe"]);
    assert_eq!(
        found(&c, json!({ "multi_match": { "query": "drawn", "fields": ["desc*"] } })).await,
        ["pipe"]
    );
    assert!(found(&c, json!({ "multi_match": { "query": "drawn", "fields": ["name"] } })).await.is_empty());
    // Unmapped fields are ignored; a word is not a number, so `stock` cannot match.
    let lenient = json!({ "multi_match": { "query": "copper", "fields": ["name", "stock", "missing"] } });
    assert_eq!(found(&c, lenient).await, ["elbow", "pipe"]);
    // Keyword fields match as whole values.
    let brand = json!({ "multi_match": { "query": "Nibco", "fields": ["name", "brand"] } });
    assert_eq!(found(&c, brand).await, ["elbow"]);
    // All words required, in the same field.
    let all = json!({ "multi_match": { "query": "ball valve", "fields": ["name", "description"], "operator": "and" } });
    assert_eq!(found(&c, all).await, ["elbow", "valve-brass"]);
    // As phrases.
    let phrase = json!({ "multi_match": { "query": "check valve", "type": "phrase", "fields": ["name", "description"] } });
    assert_eq!(found(&c, phrase).await, ["valve-pvc"]);
    // As you type.
    for kind in ["bool_prefix", "phrase_prefix"] {
        let typing = json!({ "multi_match": { "query": "ball va", "type": kind, "fields": ["name"] } });
        assert!(found(&c, typing).await.contains(&"valve-brass".to_string()), "{kind}");
    }
    let unknown = json!({ "multi_match": { "query": "x", "type": "nope" } });
    assert!(c.search("products", json!({ "query": unknown })).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn boosts_change_the_order() {
    let c = catalogue().await;
    // "ball" is in valve-brass's name and in the descriptions of two others.
    let weighted = |name: f32, description: f32| {
        json!({ "multi_match": { "query": "ball", "type": "most_fields",
                 "fields": [format!("name^{name}"), format!("description^{description}")] } })
    };
    assert_eq!(ranked(&c, weighted(10.0, 1.0)).await[0], "valve-brass");
    assert_ne!(ranked(&c, weighted(0.01, 10.0)).await[0], "valve-brass");

    // `boost` on single clauses, inside a bool.
    let prefer = |brand: &str| {
        json!({ "bool": { "must": [{ "match": { "name": "copper" } }],
                 "should": [{ "term": { "brand": { "value": brand, "boost": 50 } } }] } })
    };
    assert_eq!(ranked(&c, prefer("Mueller")).await[0], "pipe");
    assert_eq!(ranked(&c, prefer("Nibco")).await[0], "elbow");

    // dis_max takes the best clause instead of adding them up.
    let best = json!({ "dis_max": { "queries": [
        { "match": { "name": { "query": "copper", "boost": 0.1 } } },
        { "constant_score": { "filter": { "term": { "brand": "Mueller" } }, "boost": 30 } } ] } });
    assert_eq!(ranked(&c, best).await[0], "pipe");
    let score = c
        .search(
            "products",
            json!({ "query": { "constant_score": { "filter": { "match_all": {} }, "boost": 3 } } }),
        )
        .await
        .unwrap();
    assert_eq!(score.max_score, Some(3.0));
}

#[tokio::test(flavor = "multi_thread")]
async fn prefixes_wildcards_and_patterns() {
    let c = catalogue().await;
    assert_eq!(found(&c, json!({ "prefix": { "part_number": "77CLF" } })).await, ["valve-brass"]);
    assert!(found(&c, json!({ "prefix": { "part_number": "77clf" } })).await.is_empty());
    let any_case = json!({ "prefix": { "part_number": { "value": "77clf", "case_insensitive": true } } });
    assert_eq!(found(&c, any_case).await, ["valve-brass"]);
    // Punctuation in the text is literal, not pattern syntax.
    assert_eq!(found(&c, json!({ "prefix": { "part_number": "607-" } })).await, ["elbow"]);
    assert!(found(&c, json!({ "prefix": { "part_number": "6.7" } })).await.is_empty());
    // Text fields hold lowercase words.
    assert_eq!(found(&c, json!({ "prefix": { "name": "Cop" } })).await, ["elbow", "pipe"]);

    assert_eq!(found(&c, json!({ "wildcard": { "part_number": "*-10" } })).await, ["valve-pvc"]);
    assert_eq!(found(&c, json!({ "wildcard": { "part_number": { "value": "LH0?010" } } })).await, ["pipe"]);
    assert_eq!(found(&c, json!({ "wildcard": { "part_number": "s15*", } })).await, Vec::<String>::new());
    let any_case = json!({ "wildcard": { "part_number": { "value": "s15*", "case_insensitive": true } } });
    assert_eq!(found(&c, any_case).await, ["valve-pvc"]);
    assert_eq!(found(&c, json!({ "regexp": { "part_number": "[0-9]+" } })).await, ["cement"]);
    assert!(c.search("products", json!({ "query": { "regexp": { "part_number": "[" } } })).await.is_err());
    assert!(c.search("products", json!({ "query": { "prefix": { "stock": "1" } } })).await.is_err());

    assert_eq!(found(&c, json!({ "match_phrase_prefix": { "name": "copper el" } })).await, ["elbow"]);
    assert_eq!(found(&c, json!({ "match_phrase_prefix": { "name": "cop" } })).await, ["elbow", "pipe"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn near_misses_and_loose_phrases() {
    let c = catalogue().await;
    assert_eq!(found(&c, json!({ "fuzzy": { "name": "vlave" } })).await, ["valve-brass", "valve-pvc"]);
    assert!(found(&c, json!({ "fuzzy": { "name": { "value": "vlave", "fuzziness": 0 } } })).await.is_empty());

    // With fuzziness, the exact word still ranks above a near miss:
    // "cooper" is one edit from "copper", and nothing is named cooper.
    let typo = json!({ "match": { "name": { "query": "cooper pipe", "fuzziness": "AUTO" } } });
    assert_eq!(ranked(&c, typo).await[0], "pipe");

    // Words in the right order with others between them.
    let loose = |slop: u32| json!({ "match_phrase": { "description": { "query": "cement fittings", "slop": slop } } });
    assert!(found(&c, loose(0)).await.is_empty());
    assert_eq!(found(&c, loose(4)).await, ["cement"]);

    // A share of the words, or a count of them.
    let most = |minimum: Value| json!({ "match": { "description": { "query": "copper pipe foot handle", "minimum_should_match": minimum } } });
    assert_eq!(found(&c, most(json!("75%"))).await, ["pipe"]);
    assert_eq!(found(&c, most(json!(1))).await, ["cement", "elbow", "pipe", "valve-brass"]);
    let bool_share = json!({ "bool": { "minimum_should_match": "100%", "should": [
        { "term": { "brand": "Nibco" } }, { "match": { "name": "elbow" } } ] } });
    assert_eq!(found(&c, bool_share).await, ["elbow"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn highlighting_marks_what_matched() {
    let c = catalogue().await;
    let search = |body: Value| {
        let c = &c;
        async move { c.search("products", body).await.unwrap().to_json("products") }
    };
    let highlight_of = |response: &Value, id: &str| -> Value {
        let hits = response["hits"]["hits"].as_array().unwrap();
        hits.iter().find(|h| h["_id"] == id).map(|h| h["highlight"].clone()).unwrap_or(Value::Null)
    };

    let response = search(json!({
        "query": { "multi_match": { "query": "ball valve", "fields": ["name", "description"] } },
        "highlight": { "fields": { "name": {}, "description": {} } }
    }))
    .await;
    assert_eq!(
        highlight_of(&response, "valve-brass"),
        json!({ "name": ["Brass <em>ball</em> <em>valve</em>"] })
    );
    assert_eq!(
        highlight_of(&response, "elbow"),
        json!({ "description": ["Wrot copper fitting for a <em>ball</em> <em>valve</em> assembly"] })
    );

    // Own tags, short fragments, a typo, a prefix, and a keyword filter.
    let response = search(json!({
        "_source": false,
        "query": { "bool": {
            "must": [{ "match": { "description": { "query": "cemnt fittings", "fuzziness": "AUTO" } } }],
            "should": [{ "match_bool_prefix": { "name": "pvc cem" } }],
            "filter": [{ "term": { "brand": "Oatey" } }] } },
        "highlight": { "pre_tags": ["[["], "post_tags": ["]]"], "fragment_size": 30,
                       "fields": { "description": {}, "name": {}, "brand": {}, "part_number": {} } }
    }))
    .await;
    let cement = highlight_of(&response, "cement");
    assert_eq!(cement["name"], json!(["[[PVC]] [[cement]]"]));
    assert_eq!(cement["brand"], json!(["[[Oatey]]"]));
    assert!(cement.get("part_number").is_none());
    let fragments: Vec<&str> =
        cement["description"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(fragments.iter().any(|f| f.contains("[[cement]]")), "{fragments:?}");
    assert!(fragments.iter().any(|f| f.contains("[[fittings]]")), "{fragments:?}");
    assert!(fragments.iter().all(|f| f.len() <= 30 + 4 * "[[]]".len()), "{fragments:?}");
    // `_source: false` still highlights, and returns no source.
    assert!(response["hits"]["hits"][0].get("_source").is_none());

    // Words from another field are marked only when asked to.
    let across = |require: bool| {
        json!({ "query": { "match": { "name": "copper" } },
                "highlight": { "require_field_match": require, "fields": { "description": {} } } })
    };
    assert_eq!(highlight_of(&search(across(true)).await, "pipe"), Value::Null);
    let marked = highlight_of(&search(across(false)).await, "pipe");
    assert_eq!(marked["description"][0], "Hard drawn <em>copper</em> pipe sold by the foot");

    assert!(c.search("products", json!({ "highlight": { "fields": 3 } })).await.is_err());
}
