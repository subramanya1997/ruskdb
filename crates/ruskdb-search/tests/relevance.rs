//! Queries a product search is built from: several fields at once, boosts,
//! prefixes and wildcards, near misses, and highlighting.

use ruskdb_common::{CURRENT_FORMAT, FieldType, IndexConfig};
use ruskdb_search::Hit;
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
        async move { c.search("products", body).await.unwrap().to_json() }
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

    // Phrases as older indexes look for them.
    for (query, expected) in [
        (json!({ "match_phrase_prefix": { "name": "ball va" } }), "Brass <em>ball valve</em>"),
        (
            json!({ "match_phrase": { "name": { "query": "brass valve", "slop": 1 } } }),
            "<em>Brass ball valve</em>",
        ),
    ] {
        let found = search(json!({ "query": query, "highlight": { "fields": { "name": {} } } })).await;
        assert_eq!(highlight_of(&found, "valve-brass"), json!({ "name": [expected] }));
    }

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

/// Where Elasticsearch puts its marks, and which fragments it takes for the
/// best.
#[tokio::test(flavor = "multi_thread")]
async fn marks_and_fragments_are_those_of_elasticsearch() {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "marks",
        "format": CURRENT_FORMAT,
        "analysis": {
            "char_filter": { "ph": { "type": "mapping", "mappings": ["ph => f", "x =>"] } },
            "filter": { "parts": { "type": "word_delimiter_graph" }, "some": { "type": "word_delimiter" } },
            "analyzer": {
                "html": { "tokenizer": "standard", "char_filter": ["html_strip"], "filter": ["lowercase"] },
                "ph": { "tokenizer": "standard", "char_filter": ["ph"] },
                "parts": { "tokenizer": "whitespace", "filter": ["parts", "lowercase"] },
                "some": { "tokenizer": "whitespace", "filter": ["some", "lowercase"] }
            },
            "normalizer": { "low": { "type": "custom", "filter": ["lowercase"] } }
        },
        "mapping": { "properties": {
            "html": { "type": "text", "analyzer": "html", "term_vector": "with_positions_offsets" },
            "ph": { "type": "text", "analyzer": "ph", "term_vector": "with_positions_offsets" },
            "parts": { "type": "text", "analyzer": "parts" },
            "some": { "type": "text", "analyzer": "some" },
            "word": { "type": "keyword", "normalizer": "low" },
            "t": { "type": "text", "fields": { "en": { "type": "text", "analyzer": "english" } } },
            "v": { "type": "text", "term_vector": "with_positions_offsets" }
        } }
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let brown = "One quick brown fox. Then a brown bear. And a quick fox. The quick brown thing. \
                 Foxes brown foxes run and run. Browned bread.";
    let cars = "Fast cars win. A boat came by. One bat flew. The coat is warm.";
    let fore = "One quick brown fox. Slow quick fox. Fast fox here. Slow foxes. Quick one. A fore thing.";
    let docs = [
        json!({ "_id": "a", "html": "Caf&eacute; <b>bold</b> r&eacute;sum&eacute; 😀 <i>caf&eacute;</i>",
                "ph": "A graph 😀 fox", "parts": "The dogs. have WiFi-4x power-shot ha-ha football",
                "some": "The dogs. have WiFi-4x power-shot", "word": "Quick FOX", "t": brown }),
        json!({ "_id": "b", "t": cars, "v": "Dogs and fast quick the fone" }),
        json!({ "_id": "c", "t": fore, "v": "Dogs and fast quick. Then dogs quick" }),
        json!({ "_id": "d", "t": ["", "", "abc def"], "word": ["", "ABC"] }),
        json!({ "_id": "e", "t": [" ", "abc"] }),
        json!({ "_id": "f", "t": "One a! bbb two. Omega." }),
    ];
    cluster.ingest_docs("marks", &docs).await.unwrap();
    let check = async |id: &str, field: &str, query: Value, options: Value, expected: &[&str]| {
        let query = json!({ "bool": { "must": [query], "filter": [{ "ids": { "values": [id] } }] } });
        let request = json!({ "query": query, "highlight": { "fields": { field: options } } });
        let answer = cluster.search("marks", request.clone()).await.unwrap().to_json();
        let marked = answer["hits"]["hits"][0]["highlight"][field].as_array().cloned().unwrap_or_default();
        assert_eq!(marked, expected, "{request}");
    };
    let whole = |kind: &str| json!({ "type": kind, "number_of_fragments": 0 });

    // What a character filter replaced belongs to the word it is in.
    for kind in ["unified", "plain", "fvh"] {
        for (field, word, expected) in [
            (
                "html",
                "café",
                "<em>Caf&eacute;</em> <b>bold</b> r&eacute;sum&eacute; 😀 <i><em>caf&eacute;</i></em>",
            ),
            ("html", "bold", "Caf&eacute; <b><em>bold</b></em> r&eacute;sum&eacute; 😀 <i>caf&eacute;</i>"),
            ("html", "résumé", "Caf&eacute; <b>bold</b> <em>r&eacute;sum&eacute;</em> 😀 <i>caf&eacute;</i>"),
            ("ph", "graph", "A <em>graph</em> 😀 fox"),
            ("ph", "fo", "A graph 😀 <em>fox</em>"),
        ] {
            check("a", field, json!({ "match": { field: word } }), whole(kind), &[expected]).await;
        }
    }
    // The parts of a word have places of their own.
    for kind in ["unified", "plain"] {
        for (word, expected) in [
            ("dogs", "The <em>dogs</em>. have WiFi-4x power-shot"),
            ("fi", "The dogs. have Wi<em>Fi</em>-4x power-shot"),
            ("power-shot", "The dogs. have WiFi-4x <em>power</em>-<em>shot</em>"),
        ] {
            check("a", "some", json!({ "match": { "some": word } }), whole(kind), &[expected]).await;
            let expected = format!("{expected} ha-ha football");
            check("a", "parts", json!({ "match": { "parts": word } }), whole(kind), &[&expected]).await;
        }
        let expected = "The dogs. have WiFi-4x power-shot <em>ha</em>-<em>ha</em> football";
        check("a", "parts", json!({ "match": { "parts": "ha" } }), whole(kind), &[expected]).await;
        let word = json!({ "term": { "word": "quick fox" } });
        check("a", "word", word, json!({ "type": kind }), &["<em>quick fox</em>"]).await;
    }

    // The beginning of the first value that has one.
    let beginning = |kind: &str| json!({ "type": kind, "no_match_size": 5 });
    for (id, field, kind, expected) in [
        ("d", "t", "unified", &["abc def"][..]),
        ("d", "word", "unified", &["abc"]),
        ("d", "t", "plain", &[]),
        ("e", "t", "unified", &[]),
        ("e", "t", "plain", &[" "]),
    ] {
        check(id, field, json!({ "match_all": {} }), beginning(kind), expected).await;
    }

    // A field that matches as well as itself counts twice, and a word is the
    // same in all fields.
    let best = |matched: Value| json!({ "fragment_size": 0, "order": "score", "number_of_fragments": 2, "matched_fields": matched });
    let (one, then) = ("One quick <em>brown</em> fox.", "Then a <em>brown</em> bear.");
    let word = json!({ "match": { "t": "brown" } });
    check("a", "t", word.clone(), best(json!([])), &[then, one]).await;
    check("a", "t", word.clone(), best(json!(["t.en"])), &[then, one]).await;
    check("a", "t", word, best(json!(["t", "t.en"])), &[one, then]).await;
    let near =
        json!({ "bool": { "should": [{ "fuzzy": { "t": "brwn" } }, { "fuzzy": { "t.en": "brwn" } }] } });
    check("a", "t", near, best(json!(["t.en"])), &[one, then]).await;

    // A word that is like two others counts once, unless both are needed.
    let first = json!({ "order": "score", "fragment_size": 10, "number_of_fragments": 1 });
    let both = |operator: &str| json!({ "match": { "t": { "query": "cat bat", "fuzziness": "AUTO", "operator": operator } } });
    check("b", "t", both("or"), first.clone(), &["A <em>boat</em> came"]).await;
    check("b", "t", both("and"), first, &["One <em>bat</em> flew"]).await;

    // Marked by the words, a phrase with a begun word marks that everywhere,
    // and one that is scored otherwise all of its words.
    let by_words = json!({ "number_of_fragments": 0, "require_field_match": false });
    let begun = json!({ "match_phrase_prefix": { "t": "quick fo" } });
    let expected = "One quick brown <em>fox</em>. Slow <em>quick</em> <em>fox</em>. Fast <em>fox</em> here. \
                    Slow <em>foxes</em>. Quick one. A <em>fore</em> thing.";
    check("c", "t", begun, by_words.clone(), &[expected]).await;
    let phrase = json!({ "match_phrase": { "t": "quick fox" } });
    let expected = "One quick brown fox. Slow <em>quick</em> <em>fox</em>. Fast fox here. \
                    Slow foxes. Quick one. A fore thing.";
    check("c", "t", phrase.clone(), by_words.clone(), &[expected]).await;
    let scored = json!({ "function_score": { "query": phrase, "weight": 2 } });
    let expected = "One <em>quick</em> brown <em>fox</em>. Slow <em>quick</em> <em>fox</em>. Fast <em>fox</em> here. \
                    Slow foxes. <em>Quick</em> one. A fore thing.";
    check("c", "t", scored, by_words, &[expected]).await;

    // A loose phrase has to fit into a fragment.
    let loose = json!({ "match_phrase": { "v": { "query": "dogs quick", "slop": 2 } } });
    let fvh = |size: usize| json!({ "type": "fvh", "fragment_size": size });
    check("b", "v", loose.clone(), fvh(18), &[]).await;
    check("b", "v", loose.clone(), fvh(19), &["<em>Dogs</em> and fast <em>quick</em>"]).await;
    check("c", "v", loose, fvh(18), &["Then <em>dogs quick</em>"]).await;

    // The middle of the phrase is the first letter of the second sentence.
    let phrase = json!({ "match_phrase": { "t": "a bbb" } });
    check("f", "t", phrase.clone(), json!({ "fragment_size": 0 }), &["One <em>a! bbb</em> two."]).await;
    check("f", "t", phrase, json!({ "fragment_size": 14 }), &["One <em>a! bbb</em>"]).await;
}

/// People whose names are in two fields, and places that have two names.
async fn people() -> TestCluster {
    let names = json!({ "type": "text", "search_analyzer": "names" });
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "people",
        "format": 3,
        "analysis": {
            "filter": { "names": {
                "type": "synonym_graph", "synonyms": ["bill, will", "big apple, york"]
            } },
            "analyzer": { "names": { "tokenizer": "standard", "filter": ["lowercase", "names"] } }
        },
        "mapping": { "properties": {
            "first": { "type": "text" },
            "last": { "type": "text" },
            "about": { "type": "text", "analyzer": "english" },
            "home": names,
            "work": names,
            "bare": { "type": "text", "norms": false },
            "k": { "type": "keyword" }
        } }
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let docs = json!([
        { "first": "will", "last": "smith", "about": "a sailor who wills", "home": "york", "k": "will" },
        { "first": "smith", "last": "will", "about": "the smith of the big ships", "work": "the big apple" },
        { "first": "anna", "last": "smith", "home": "bill york", "work": "york" },
        { "first": "anna maria", "last": "jones", "about": "will sail for smith", "home": "big old apple" },
        { "first": ["will", "bill"], "last": "smith jones smith", "work": "will" },
        { "first": "john", "last": "smith", "bare": "will", "k": "smith" }
    ]);
    let mut docs = docs.as_array().unwrap().clone();
    for (n, doc) in docs.iter_mut().enumerate() {
        doc["_id"] = n.to_string().into();
    }
    // What a word is worth comes from both splits.
    cluster.ingest_docs("people", &docs[..4]).await.unwrap();
    cluster.ingest_docs("people", &docs[4..]).await.unwrap();
    cluster
}

/// The scores are those of Elasticsearch 9.6 for the same documents.
#[tokio::test(flavor = "multi_thread")]
async fn several_fields_can_be_as_one() {
    let c = people().await;
    let clause = |kind: &str, text: &str, fields: &[&str], options: Value| {
        let mut clause = json!({ "query": text, "fields": fields });
        clause.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        json!({ kind: clause })
    };
    let across = |text: &str, fields: &[&str], mut options: Value| {
        options["type"] = "cross_fields".into();
        clause("multi_match", text, fields, options)
    };
    let combined =
        |text: &str, fields: &[&str], options: Value| clause("combined_fields", text, fields, options);
    let (names, places) = (&["first", "last"][..], &["home", "work"][..]);
    let and = json!({ "operator": "and" });
    let words = json!({ "operator": "and", "auto_generate_synonyms_phrase_query": false });
    let strings = json!({ "type": "cross_fields" });
    for (query, wanted) in [
        // Each word may be in another field, but has to be in one of them.
        (across("will smith", names, and.clone()), vec![(0, 1.639086), (1, 1.040749), (4, 1.304273)]),
        (
            across("will smith", &["first^2", "last"], json!({ "tie_breaker": 0.3 })),
            vec![(0, 2.786004), (1, 1.309386), (2, 0.492168), (4, 2.159051), (5, 0.492168)],
        ),
        // Unless its analyzer is another one: that field has to have them all.
        (
            across("will smith", &["first", "last", "about"], and.clone()),
            vec![(0, 1.639086), (1, 1.040749), (3, 0.523548), (4, 1.304273)],
        ),
        (across("will smith", &["first", "k"], and.clone()), vec![]),
        (
            across("anna jones smith", names, json!({ "minimum_should_match": 2 })),
            vec![(2, 1.639086), (3, 2.001696), (4, 1.130747)],
        ),
        (across("big apple", places, and.clone()), vec![(0, 0.590862), (1, 1.477962), (2, 0.470004)]),
        (
            across("big apple", places, words),
            vec![(0, 0.590862), (1, 1.477962), (2, 0.470004), (3, 1.628546)],
        ),
        (
            clause("query_string", "+will smith", names, strings),
            vec![(0, 1.639086), (1, 1.040749), (4, 1.304273)],
        ),
        // The fields are one text, and a word is as common as in all of it.
        (combined("will smith", names, and.clone()), vec![(0, 1.639086), (1, 1.639086), (4, 1.245753)]),
        (
            combined("will smith", &["first^2.5", "last"], json!({})),
            vec![(0, 2.054871), (1, 1.773949), (2, 0.469257), (4, 1.809849), (5, 0.469257)],
        ),
        (
            combined("anna jones smith", names, json!({ "minimum_should_match": 2 })),
            vec![(2, 1.639086), (3, 1.95906), (4, 1.245753)],
        ),
        (combined("bill", &["home", "work^3"], json!({})), vec![(2, 1.110645), (4, 1.756369)]),
        (combined("big apple", places, and), vec![(0, 0.669064), (1, 1.477962), (2, 0.681083)]),
        (combined("will", &["bare"], json!({})), vec![(5, 0.287682)]),
        (combined("will", &["nope"], json!({})), vec![]),
    ] {
        let answer = c.search("people", json!({ "query": query })).await;
        let answer = answer.unwrap_or_else(|why| panic!("{query}: {why}"));
        let scored = |hit: &Hit| (hit.id.parse().unwrap(), f64::from(hit.score.unwrap()));
        let mut found: Vec<(usize, f64)> = answer.hits.iter().map(scored).collect();
        found.sort_by_key(|(id, _)| *id);
        let near = |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() <= 1e-4 * b.1;
        let same = found.len() == wanted.len() && found.iter().zip(&wanted).all(near);
        assert!(same, "{query}: {found:?} instead of {wanted:?}");
    }

    // Each word is marked in the field it is in.
    for query in [across("will jones", names, json!({})), combined("will jones", names, json!({}))] {
        let body = json!({ "query": query, "highlight": { "fields": { "*": {} } } });
        let answer = c.search("people", body).await.unwrap().to_json();
        let hits = answer["hits"]["hits"].as_array().unwrap();
        let hit = hits.iter().find(|hit| hit["_id"] == "4").unwrap();
        let marked = json!({ "first": ["<em>will</em>"], "last": ["smith <em>jones</em> smith"] });
        assert_eq!(hit["highlight"], marked, "{query}");
    }

    for (query, why) in [
        (combined("will", &["first", "bare"], json!({})), "norms to be consistent across fields"),
        (combined("will", &["first", "k"], json!({})), "Field [k] of type [keyword] does not support"),
        (combined("will", &["first", "about"], json!({})), "must have the same search analyzer"),
        (combined("will", &[], json!({})), "at least one field must be provided"),
        (combined("will", names, json!({ "lenient": true })), "does not support [lenient]"),
        (combined("will", &["first^0.5"], json!({})), "failed to parse field [fields]"),
    ] {
        let refused = c.search("people", json!({ "query": query })).await.unwrap_err();
        assert!(format!("{refused:?}").contains(why), "{query}: {refused:?}");
    }
}

/// A catalogue whose fields are analyzed the way a real one is: stemming,
/// stop words, trade synonyms, sizes written several ways, part numbers
/// findable by any piece, and prefixes for typing.
async fn analyzed_catalogue() -> TestCluster {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "parts",
        "format": 2,
        "analysis": {
            "char_filter": {
                "sizes": { "type": "mapping", "mappings": ["1-1/2 => 1.5", "1/2 => 0.5", "\" => inch"] }
            },
            "filter": {
                "stems": { "type": "stemmer", "language": "light_english" },
                "trade": { "type": "synonym_graph", "synonyms": [
                    "sharkbite, push fit, push to connect", "vlv => valve"
                ] },
                "prefixes": { "type": "edge_ngram", "min_gram": 2, "max_gram": 10 },
                "pairs": { "type": "shingle", "min_shingle_size": 2, "max_shingle_size": 2, "output_unigrams": false },
                "phrases": { "type": "shingle", "min_shingle_size": 2, "max_shingle_size": 3 },
                "pieces": { "type": "word_delimiter_graph", "preserve_original": true, "catenate_all": true,
                            "split_on_numerics": false, "split_on_case_change": false }
            },
            "analyzer": {
                "text": { "tokenizer": "standard", "char_filter": ["sizes"], "filter": ["lowercase", "stop", "stems"] },
                "text_search": { "tokenizer": "standard", "char_filter": ["sizes"],
                                 "filter": ["lowercase", "trade", "stop", "stems"] },
                "typing": { "tokenizer": "standard", "filter": ["lowercase", "prefixes"] },
                "typed": { "tokenizer": "standard", "filter": ["lowercase"] },
                "pairs": { "tokenizer": "standard", "filter": ["lowercase", "pairs"] },
                "phrases": { "tokenizer": "standard", "filter": ["lowercase", "phrases"] },
                "part": { "tokenizer": "keyword", "filter": ["lowercase", "pieces"] }
            },
            "normalizer": { "plain": { "type": "custom", "filter": ["lowercase", "asciifolding"] } }
        },
        "mapping": { "properties": {
            "name": { "type": "text", "analyzer": "text", "search_analyzer": "text_search", "fields": {
                "typing": { "type": "text", "analyzer": "typing", "search_analyzer": "typed" },
                "plain": { "type": "text" },
                "pairs": { "type": "text", "analyzer": "pairs" },
                "phrases": { "type": "text", "analyzer": "phrases" }
            } },
            "brand": { "type": "keyword", "normalizer": "plain", "fields": { "raw": { "type": "keyword" } } },
            "part_number": { "type": "keyword", "fields": { "pieces": { "type": "text", "analyzer": "part" } } }
        } }
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let product = |id: &str, name: &str, brand: &str, part: &str| json!({ "_id": id, "name": name, "brand": brand, "part_number": part });
    let docs = [
        product("ball", "Brass ball valves, 1-1/2\" full port", "Apollo", "77CLF-105-01"),
        product("coupling", "SharkBite coupling 1/2 inch", "SharkBite", "U008LFA"),
        product("tee", "Push to connect tee for the fitting of pipes", "Café Brass", "PTC-TEE-34"),
        product("elbow", "Copper elbows", "Nibco", "607-12"),
    ];
    cluster.ingest_docs("parts", &docs[..2]).await.unwrap();
    cluster.ingest_docs("parts", &docs[2..]).await.unwrap();
    cluster
}

/// A long value is found by itself, not together with every other long one.
#[tokio::test(flavor = "multi_thread")]
async fn long_normalized_keywords_stay_apart() {
    let c = analyzed_catalogue().await;
    let brand = |letter: &str, length: usize| format!("É{}", letter.repeat(length));
    let mut docs = vec![json!({ "_id": "empty", "brand": "" })];
    for length in [250, 253, 254, 255, 1000, 30_000] {
        for letter in ["A", "B"] {
            docs.push(json!({ "_id": format!("{letter}{length}"), "brand": brand(letter, length) }));
        }
    }
    c.ingest_docs("parts", &docs).await.unwrap();
    for length in [250, 253, 254, 255, 1000, 30_000] {
        let id = format!("A{length}");
        for value in [brand("A", length), brand("a", length)] {
            for query in [json!({ "term": { "brand": value } }), json!({ "match": { "brand": value } })] {
                assert_eq!(c.search_ids("parts", json!({ "query": query })).await, [id.as_str()]);
            }
        }
    }
    let empty = json!({ "query": { "term": { "brand": "" } } });
    assert_eq!(c.search_ids("parts", empty).await, ["empty"]);
    let mut longer =
        c.search_ids("parts", json!({ "query": { "prefix": { "brand": brand("a", 255) } } })).await;
    longer.sort();
    assert_eq!(longer, ["A1000", "A255", "A30000"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn analyzers_decide_what_matches() {
    let c = analyzed_catalogue().await;
    let found = |query: Value| {
        let c = &c;
        async move {
            let mut ids = c.search_ids("parts", json!({ "query": query })).await;
            ids.sort();
            ids
        }
    };
    // Stemming: singular finds plural and the other way round.
    assert_eq!(found(json!({ "match": { "name": "valve" } })).await, ["ball"]);
    assert_eq!(found(json!({ "match": { "name": "elbow fittings" } })).await, ["elbow", "tee"]);
    // The sub-field without an analyzer still matches only what was written.
    assert!(found(json!({ "match": { "name.plain": "valve" } })).await.is_empty());
    assert_eq!(found(json!({ "match": { "name.plain": "valves" } })).await, ["ball"]);
    // Stop words are not searched for.
    assert!(found(json!({ "match": { "name": "the for of" } })).await.is_empty());

    // Sizes written differently meet in the middle.
    assert_eq!(found(json!({ "match": { "name": "1-1/2\"" } })).await, ["ball"]);
    assert_eq!(found(json!({ "match": { "name": "1.5inch" } })).await, ["ball"]);
    assert_eq!(found(json!({ "match": { "name": "0.5" } })).await, ["coupling"]);

    // Synonyms, applied to the query: a brand name finds the generic
    // phrase, the phrase finds the brand, and an abbreviation is replaced.
    assert_eq!(found(json!({ "match": { "name": "sharkbite" } })).await, ["coupling", "tee"]);
    assert_eq!(found(json!({ "match": { "name": "push fit" } })).await, ["coupling", "tee"]);
    assert_eq!(found(json!({ "match": { "name": "brass vlv" } })).await, ["ball"]);
    // A synonym with several words must appear as a phrase: "push" or
    // "connect" alone in a name is not enough.
    assert_eq!(
        found(json!({ "match": { "name": { "query": "sharkbite tee", "operator": "and" } } })).await,
        ["tee"]
    );
    let through_multi = json!({ "multi_match": { "query": "vlv", "fields": ["name", "name.plain"] } });
    assert_eq!(found(through_multi).await, ["ball"]);

    // Prefixes are indexed for typing; the query is not cut up.
    assert_eq!(found(json!({ "match": { "name.typing": "cou" } })).await, ["coupling"]);
    assert_eq!(
        found(json!({ "match": { "name.typing": { "query": "bra val", "operator": "and" } } })).await,
        ["ball"]
    );

    assert!(found(json!({ "match": { "name.typing": "c" } })).await.is_empty());
    assert!(found(json!({ "match": { "name.typing": "couplingsandmore" } })).await.is_empty());

    // A field of word pairs only: the words count side by side, in order.
    assert_eq!(found(json!({ "match": { "name.pairs": "ball valves" } })).await, ["ball"]);
    assert_eq!(found(json!({ "match": { "name.pairs": "brass ball valves" } })).await, ["ball"]);
    assert!(found(json!({ "match": { "name.pairs": "valves ball" } })).await.is_empty());
    assert!(found(json!({ "match": { "name.pairs": "ball" } })).await.is_empty());
    // Words and phrases: every word matches, and side by side ranks first.
    assert_eq!(found(json!({ "match": { "name.phrases": "copper ball" } })).await, ["ball", "elbow"]);
    let in_order =
        c.search_ids("parts", json!({ "query": { "match": { "name.phrases": "connect tee brass" } } })).await;
    assert_eq!(in_order[0], "tee");

    // Part numbers by any piece, or run together.
    for typed in ["77clf-105-01", "77CLF", "105", "77clf10501"] {
        assert_eq!(found(json!({ "match": { "part_number.pieces": typed } })).await, ["ball"], "{typed}");
    }
    assert_eq!(found(json!({ "term": { "part_number": "77CLF-105-01" } })).await, ["ball"]);

    // Normalized keywords ignore case and accents, in terms and prefixes;
    // the raw sub-field does not.
    assert_eq!(found(json!({ "term": { "brand": "CAFE BRASS" } })).await, ["tee"]);
    assert_eq!(found(json!({ "terms": { "brand": ["apollo", "NIBCO"] } })).await, ["ball", "elbow"]);
    assert_eq!(found(json!({ "prefix": { "brand": "Shark" } })).await, ["coupling"]);
    assert!(found(json!({ "term": { "brand.raw": "apollo" } })).await.is_empty());
    assert_eq!(found(json!({ "term": { "brand.raw": "Apollo" } })).await, ["ball"]);

    // Facets on a normalized keyword count the normalized values.
    let facets = c
        .search("parts", json!({ "size": 0, "aggs": { "brands": { "terms": { "field": "brand" } } } }))
        .await
        .unwrap()
        .to_json();
    let keys: Vec<&str> = facets["aggregations"]["brands"]["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["key"].as_str())
        .collect();
    assert!(keys.contains(&"cafe brass") && keys.contains(&"apollo"), "{keys:?}");

    // Highlighting marks the words as written, whatever form matched.
    let response = c
        .search(
            "parts",
            json!({ "query": { "match": { "name": "valve 1.5inch" } },
                    "highlight": { "fields": { "name": {} } } }),
        )
        .await
        .unwrap()
        .to_json();
    let hits = response["hits"]["hits"].as_array().unwrap();
    let ball = hits.iter().find(|h| h["_id"] == "ball").unwrap();
    assert_eq!(ball["highlight"]["name"][0], "Brass ball <em>valves</em>, <em>1-1/2\"</em> full port");
}

#[test]
fn fields_indexed_the_same_way_share_storage() {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "x",
        "format": 2,
        "analysis": {
            "filter": {
                "prefixes": { "type": "edge_ngram", "min_gram": 2, "max_gram": 10 },
                "phrases": { "type": "shingle" },
                "trade": { "type": "synonym", "synonyms": ["vlv => valve"] }
            },
            "analyzer": {
                "words": { "tokenizer": "standard", "filter": ["lowercase"] },
                "typing": { "tokenizer": "standard", "filter": ["lowercase", "prefixes"] },
                "phrases": { "tokenizer": "standard", "filter": ["lowercase", "phrases"] },
                "with_synonyms": { "tokenizer": "standard", "filter": ["lowercase", "trade"] },
                "stemmed": { "tokenizer": "standard", "filter": ["lowercase", "stemmer"] }
            }
        },
        "mapping": { "properties": {
            "name": { "type": "text", "analyzer": "phrases", "fields": {
                "typing": { "type": "text", "analyzer": "typing", "search_analyzer": "words" },
                "synonym": { "type": "text", "analyzer": "phrases", "search_analyzer": "with_synonyms" },
                "stemmed": { "type": "text", "analyzer": "stemmed" },
                "raw": { "type": "keyword" }
            } },
            "other": { "type": "text", "analyzer": "words" }
        } }
    }))
    .unwrap();
    let mapper = ruskdb_split::DocMapper::new(&config).unwrap();
    let field = |name: &str| mapper.field(name).unwrap().0;
    // Same words from the same value: one copy.
    assert_eq!(field("name"), field("name.typing"));
    assert_eq!(field("name"), field("name.synonym"));
    // Different words, or a different value: its own.
    assert_ne!(field("name"), field("name.stemmed"));
    assert_ne!(field("name"), field("other"));
    assert_ne!(field("name"), field("name.raw"));
    // _id, _source, and four fields holding data.
    assert_eq!(mapper.schema().fields().count(), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_analysis_settings_are_refused() {
    let refuse = |field: Value| {
        let mapping = json!({ "properties": { "f": field } });
        let mapper = ruskdb_common::Mapping::from_request(&mapping).and_then(|mapping| {
            let config = ruskdb_common::IndexConfig { name: "x".into(), mapping, ..Default::default() };
            ruskdb_split::DocMapper::new(&config)
        });
        mapper.err().map(|e| e.to_string()).unwrap_or_default()
    };
    assert!(
        refuse(json!({ "type": "text", "analyzer": "nope" }))
            .contains("analyzer [nope] has not been configured in mappings")
    );
    assert!(
        refuse(json!({ "type": "keyword", "analyzer": "standard" })).contains("unknown parameter [analyzer]")
    );
    assert!(
        refuse(json!({ "type": "text", "normalizer": "lowercase" }))
            .contains("unknown parameter [normalizer]")
    );
    assert!(
        refuse(json!({ "type": "text", "fields": { "a.b": { "type": "keyword" } } }))
            .contains("cannot contain '.'")
    );
    // Built-in analyzers need no settings.
    assert_eq!(refuse(json!({ "type": "text", "analyzer": "english" })), "");
}
