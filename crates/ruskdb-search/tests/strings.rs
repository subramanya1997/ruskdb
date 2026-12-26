//! Queries written as text: `query_string` and `simple_query_string`.

use std::time::{Duration, Instant};

use ruskdb_common::IndexConfig;
use ruskdb_search::Hit;
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

async fn index(format: u32, settings: Value) -> TestCluster {
    let config: IndexConfig = serde_json::from_value(json!({
        "name": "p",
        "format": format,
        "settings": settings,
        "mapping": { "properties": {
            "t": { "type": "text" },
            "s": { "type": "text" },
            "k": { "type": "keyword" },
            "n": { "type": "integer" },
            "d": { "type": "date" },
            "b": { "type": "boolean" },
        } },
    }))
    .unwrap();
    let cluster = TestCluster::new();
    cluster.create_index(config).await;
    let docs = [
        json!({ "_id": "0", "t": "red boat on the quiet lake", "k": "boat", "n": 1, "d": "2024-01-01", "b": true }),
        json!({ "_id": "1", "t": "the lake has a red wooden boat", "k": "red boat", "n": 2, "d": "2024-01-02", "b": false }),
        json!({ "_id": "2", "t": "boat red boat", "k": "lake", "n": 2, "d": "2024-01-03" }),
        json!({ "_id": "3", "t": "a quiet lake", "k": "Boat", "n": 3 }),
        json!({ "_id": "4", "t": "boots and boats", "k": "a:b", "n": 1, "d": "2024-02-01" }),
        json!({ "_id": "5", "t": "wooden lake", "s": "red lake", "k": "red", "n": 7 }),
    ];
    cluster.ingest_docs("p", &docs).await.unwrap();
    cluster
}

/// A clause that asks for `text` with some more options.
fn clause(kind: &str, text: &str, mut options: Value) -> Value {
    options["query"] = text.into();
    json!({ kind: options })
}

/// The documents that `query` finds with their scores, by id.
async fn scores(cluster: &TestCluster, query: &Value) -> Vec<(usize, f64)> {
    let answer = cluster.search("p", json!({ "query": query })).await;
    let answer = answer.unwrap_or_else(|why| panic!("{query}: {why}"));
    let scored = |hit: &Hit| (hit.id.parse().unwrap(), f64::from(hit.score.unwrap()));
    let mut found: Vec<(usize, f64)> = answer.hits.iter().map(scored).collect();
    found.sort_by_key(|(id, _)| *id);
    found
}

async fn check(cluster: &TestCluster, query: Value, wanted: &[(usize, f64)]) {
    let found = scores(cluster, &query).await;
    let near = |(a, b): (&(usize, f64), &(usize, f64))| a.0 == b.0 && (a.1 - b.1).abs() <= 1e-4 * b.1;
    let same = found.len() == wanted.len() && found.iter().zip(wanted).all(near);
    assert!(same, "{query}: {found:?} instead of {wanted:?}");
}

/// The scores are those of Elasticsearch 9.6 for the same documents.
#[tokio::test(flavor = "multi_thread")]
async fn query_strings_are_read_as_in_elasticsearch() {
    let cluster = index(3, json!({})).await;
    let both = vec![(0, 1.150886), (1, 1.060817), (2, 1.797272)];
    let everything = |score: f64| (0..6).map(|id| (id, score)).collect::<Vec<_>>();
    for (text, options, wanted) in [
        ("red boat", json!({}), both.clone()),
        ("red AND boat", json!({}), both.clone()),
        ("red (boat", json!({ "escape": true }), both),
        // What one of them leaves out is left out of all.
        ("red AND NOT wooden", json!({}), vec![(0, 0.575443), (2, 0.772113)]),
        ("red OR NOT wooden", json!({}), vec![(0, 0.575443), (2, 0.772113)]),
        (
            "lake OR (NOT red)",
            json!({}),
            vec![(0, 0.366805), (1, 0.338098), (3, 0.492168), (4, 0.0), (5, 0.555447)],
        ),
        ("NOT red", json!({}), vec![(3, 0.0), (4, 0.0), (5, 0.0)]),
        ("NOT (NOT red)", json!({}), vec![(0, 0.0), (1, 0.0), (2, 0.0)]),
        ("-red -boots", json!({}), vec![(3, 0.0), (5, 0.0)]),
        ("+lake red", json!({}), vec![(0, 0.942247), (1, 0.868506), (3, 0.492168), (5, 0.555447)]),
        (
            "red boat lake",
            json!({ "minimum_should_match": 2 }),
            vec![(0, 1.51769), (1, 1.398915), (2, 1.797272)],
        ),
        (
            "red boat lake",
            json!({ "default_operator": "and", "minimum_should_match": "-1" }),
            vec![(0, 1.51769), (1, 1.398915)],
        ),
        ("red lake", json!({ "default_operator": "and" }), vec![(0, 0.942247), (1, 0.868506)]),
        ("\"red boat\"", json!({}), vec![(0, 1.150886), (2, 1.544227)]),
        ("\"boat red\"~3^2", json!({}), vec![(0, 1.025159), (1, 0.717611), (2, 3.523289)]),
        ("\"red boat\"", json!({ "phrase_slop": 1 }), vec![(0, 1.150886), (1, 0.642073), (2, 1.544227)]),
        ("boo* OR wo?den", json!({}), vec![(1, 1.0), (4, 1.0), (5, 1.0)]),
        ("/boa(t|ts)/", json!({}), vec![(0, 1.0), (1, 1.0), (2, 1.0), (4, 1.0)]),
        ("baot~", json!({}), vec![(0, 0.431582), (1, 0.397806), (2, 0.768869)]),
        (
            "RED Boa*",
            json!({ "analyze_wildcard": true }),
            vec![(0, 1.575443), (1, 1.530408), (2, 1.772113), (4, 1.0)],
        ),
        (
            "lake^3 red",
            json!({}),
            vec![(0, 1.675857), (1, 1.544703), (2, 0.772113), (3, 1.476504), (5, 1.666341)],
        ),
        ("(red boat)^2 quiet", json!({}), vec![(0, 3.15655), (1, 2.121633), (2, 3.594544), (3, 1.146918)]),
        (
            "t:(quiet boats)",
            json!({ "default_field": "k" }),
            vec![(0, 0.854778), (3, 1.146918), (4, 1.715939)],
        ),
        ("n:2", json!({}), vec![(1, 1.0), (2, 1.0)]),
        ("n:{1 TO *}", json!({}), vec![(1, 1.0), (2, 1.0), (3, 1.0), (5, 1.0)]),
        ("n:>2 OR n:<=1", json!({}), vec![(0, 1.0), (3, 1.0), (4, 1.0), (5, 1.0)]),
        ("d:[2024-01-02 TO 2024-01-31]", json!({}), vec![(1, 1.0), (2, 1.0)]),
        ("d:2024-01-02", json!({}), vec![(1, 1.0)]),
        ("_exists_:d", json!({}), vec![(0, 1.0), (1, 1.0), (2, 1.0), (4, 1.0)]),
        ("_id:2", json!({}), vec![(2, 1.0)]),
        (r"k:a\:b", json!({}), vec![(4, 1.540445)]),
        ("k:\"red boat\"", json!({}), vec![(1, 1.540445)]),
        ("zz:red", json!({}), vec![]),
        ("", json!({}), vec![]),
        ("*", json!({}), everything(1.0)),
        ("n:abc", json!({ "lenient": true }), vec![]),
        (
            "red wo",
            json!({ "type": "bool_prefix" }),
            vec![(0, 0.575443), (1, 1.530408), (2, 0.772113), (5, 1.0)],
        ),
        ("red wo", json!({ "type": "phrase_prefix" }), vec![(1, 1.318291)]),
        (
            "red",
            json!({ "fields": ["t", "s"] }),
            vec![(0, 0.575443), (1, 0.530408), (2, 0.772113), (5, 0.287682)],
        ),
        (
            "red lake",
            json!({ "fields": ["t", "s"], "type": "most_fields" }),
            vec![(0, 0.942247), (1, 0.868506), (2, 0.772113), (3, 0.492168), (5, 1.130811)],
        ),
    ] {
        let mut options = options;
        if options.get("fields").is_none() && options.get("default_field").is_none() {
            options["default_field"] = "t".into();
        }
        check(&cluster, clause("query_string", text, options), &wanted).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_name_of_an_object_stands_for_what_is_in_it() {
    let cluster = TestCluster::new();
    let word = json!({ "type": "keyword" });
    let constant = json!({ "properties": { "k": { "type": "constant_keyword", "value": "v" } } });
    let inner =
        json!({ "a": word, "b": { "type": "text" }, "in": { "properties": { "n": { "type": "long" } } } });
    let fields = json!({ "id": word, "o": { "properties": inner }, "c": constant });
    let config = json!({ "name": "p", "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value(config).unwrap()).await;
    let docs = [
        json!({ "_id": "0", "o": { "a": "x" } }),
        json!({ "_id": "1", "o": { "b": "x y" } }),
        json!({ "_id": "2", "o": { "in": { "n": 1 } } }),
        json!({ "_id": "3", "id": "3" }),
    ];
    cluster.ingest_docs("p", &docs).await.unwrap();
    for (text, options, wanted) in [
        ("o:*", json!({}), vec![0, 1, 2]),
        ("NOT o:*", json!({}), vec![3]),
        ("o.in:*", json!({}), vec![2]),
        ("c:*", json!({}), vec![0, 1, 2, 3]),
        ("*", json!({ "default_field": "o" }), vec![0, 1, 2]),
        ("o:(* OR y)", json!({}), vec![0, 1, 2]),
        // Only an object by itself does.
        ("*", json!({ "fields": ["o", "id"] }), vec![3]),
        ("o:x", json!({}), vec![]),
        ("none:*", json!({}), vec![]),
    ] {
        let found = scores(&cluster, &clause("query_string", text, options)).await;
        assert_eq!(found.iter().map(|(id, _)| *id).collect::<Vec<_>>(), wanted, "{text}");
    }
}

/// Likewise.
#[tokio::test(flavor = "multi_thread")]
async fn simple_query_strings_are_read_as_in_elasticsearch() {
    let cluster = index(3, json!({})).await;
    let both = vec![(0, 1.150886), (1, 1.060817), (2, 1.797272)];
    for (text, options, wanted) in [
        ("red boat", json!({}), both.clone()),
        ("red + boat", json!({}), both.clone()),
        ("red \"boat", json!({}), both),
        ("red | boots -lake", json!({}), vec![(0, 0.575443), (1, 0.530408), (2, 1.772113), (4, 2.715939)]),
        ("red +-wooden", json!({}), vec![(0, 1.575443), (2, 1.772113)]),
        ("-red", json!({}), vec![(3, 1.0), (4, 1.0), (5, 1.0)]),
        ("\"red boat\" | wood*", json!({}), vec![(0, 1.150886), (1, 1.0), (2, 1.544227), (5, 1.0)]),
        ("\"boat red\"~2", json!({}), vec![(0, 0.512579), (2, 1.761645)]),
        ("baot~1", json!({}), vec![(0, 0.431582), (1, 0.397806), (2, 0.768869)]),
        (
            "(quiet | wooden) + lake",
            json!({}),
            vec![(0, 1.221583), (1, 1.125981), (3, 1.639086), (5, 1.849826)],
        ),
        (
            "red boat lake",
            json!({ "minimum_should_match": 2 }),
            vec![(0, 1.51769), (1, 1.398915), (2, 1.797272)],
        ),
        ("red lake", json!({ "default_operator": "and" }), vec![(0, 0.942247), (1, 0.868506)]),
        (
            "red + lake",
            json!({ "flags": "OR" }),
            vec![(0, 0.942247), (1, 0.868506), (2, 0.772113), (3, 0.492168), (5, 0.555447)],
        ),
        (
            "red",
            json!({ "fields": ["t^2", "s"] }),
            vec![(0, 1.150886), (1, 1.060817), (2, 1.544227), (5, 0.287682)],
        ),
        ("*", json!({}), (0..6).map(|id| (id, 1.0)).collect()),
    ] {
        let mut options = options;
        if options.get("fields").is_none() {
            options["fields"] = json!(["t"]);
        }
        check(&cluster, clause("simple_query_string", text, options), &wanted).await;
    }
}

/// Without fields a word is looked for in all that can have it, unless the
/// index says otherwise. No field has to be there.
#[tokio::test(flavor = "multi_thread")]
async fn words_without_a_field_are_looked_for_everywhere() {
    let cluster = index(3, json!({})).await;
    let wanted = vec![(0, 0.575443), (1, 1.530408), (2, 1.772113), (5, 1.828127)];
    check(&cluster, clause("simple_query_string", "red 2", json!({})), &wanted).await;
    let set_up = index(3, json!({ "query.default_field": "s" })).await;
    check(&set_up, clause("query_string", "red", json!({})), &[(5, 0.287682)]).await;
    check(&set_up, clause("multi_match", "red", json!({})), &[(5, 0.287682)]).await;
    let set_up = index(3, json!({ "query.default_field": ["s", "n"] })).await;
    let refused = set_up.search("p", json!({ "query": clause("multi_match", "red", json!({})) })).await;
    assert!(refused.is_err());
    check(&set_up, clause("multi_match", "red", json!({ "lenient": true })), &[(5, 0.287682)]).await;
    let config =
        json!({ "name": "p", "format": 3, "mapping": { "properties": { "n": { "type": "integer" } } } });
    let numbers = TestCluster::new();
    numbers.create_index(serde_json::from_value(config).unwrap()).await;
    let docs: Vec<Value> = (0..5).map(|n| json!({ "_id": n.to_string(), "n": n })).collect();
    numbers.ingest_docs("p", &docs).await.unwrap();
    for (text, wanted) in [
        ("n:3", vec![3]),
        ("3", vec![3]),
        ("word", vec![]),
        ("_id:2", vec![2]),
        ("n:[2 TO 4]", vec![2, 3, 4]),
        ("n:>2 -n:3", vec![4]),
        ("NOT n:1 AND NOT n:2", vec![0, 3, 4]),
        ("*", vec![0, 1, 2, 3, 4]),
    ] {
        let found = scores(&numbers, &clause("query_string", text, json!({}))).await;
        assert_eq!(found.iter().map(|(id, _)| *id).collect::<Vec<_>>(), wanted, "{text}");
    }
}

/// A word is worth in each field what it is worth there, not what it is worth
/// in the first one, and words that no date can be do no harm.
#[tokio::test(flavor = "multi_thread")]
async fn every_field_is_asked_in_its_own_way() {
    let cluster = index(3, json!({})).await;
    let both = json!({ "bool": { "should": [{ "term": { "k": "boat" } }, { "match": { "t": "lake" } }] } });
    let wanted = scores(&cluster, &both).await;
    assert_eq!(wanted.len(), 4);
    check(&cluster, clause("query_string", "k:boat OR t:lake", json!({})), &wanted).await;

    let ids = async |query: Value| -> Vec<usize> {
        scores(&cluster, &query).await.into_iter().map(|(id, _)| id).collect()
    };
    for kind in ["query_string", "simple_query_string"] {
        let of = |fields: Value| json!({ "fields": fields, "lenient": true });
        assert_eq!(ids(clause(kind, "2024-01-02", of(json!(["d"])))).await, [1], "{kind}");
        assert_eq!(ids(clause(kind, "boots", of(json!(["d", "t"])))).await, [4], "{kind}");
        let strict = json!({ "query": clause(kind, "boots", json!({ "fields": ["d"], "lenient": false })) });
        assert!(cluster.search("p", strict).await.is_err(), "{kind}");
    }
    for (field, wanted) in
        [("d", vec![0, 1, 2, 4]), ("b", vec![0, 1]), ("s", vec![5]), ("n", (0..6).collect())]
    {
        let all = clause("query_string", &format!("{field}:[* TO *]"), json!({}));
        assert_eq!(ids(all).await, wanted, "{field}");
    }
    // tantivy insists on being asked for documents in order.
    let phrase = json!({ "match_phrase": { "t": "red boat" } });
    let others = json!({ "bool": { "must": { "match": { "t": "boat" } }, "must_not": phrase } });
    assert_eq!(ids(others).await, [1]);
}

/// Older indexes go on with tantivy's syntax, but leave out what they are
/// told to.
#[tokio::test(flavor = "multi_thread")]
async fn older_indexes_leave_out_what_is_negated() {
    let cluster = index(2, json!({})).await;
    for (text, wanted) in [
        ("red AND NOT wooden", vec![0, 2]),
        ("red OR NOT wooden", vec![0, 2]),
        ("NOT wooden AND red", vec![0, 2]),
        ("red AND (NOT wooden)", vec![0, 2]),
        ("red AND NOT (n:1 OR n:3)", vec![1, 2, 5]),
        ("NOT red", vec![3, 4]),
        ("NOT red AND NOT quiet", vec![4]),
        ("lake AND (NOT red NOT quiet)", vec![]),
        ("NOT (NOT boots)", vec![4]),
        ("red -wooden", vec![0, 2]),
    ] {
        let found = scores(&cluster, &clause("query_string", text, json!({}))).await;
        assert_eq!(found.iter().map(|(id, _)| *id).collect::<Vec<_>>(), wanted, "{text}");
    }
    let odd = clause("query_string", "red", json!({ "minimum_should_match": 1 }));
    check(&cluster, odd, &scores(&cluster, &clause("query_string", "red", json!({}))).await).await;
}

/// Clauses that match everything count for as much as in Elasticsearch, also
/// among others.
#[tokio::test(flavor = "multi_thread")]
async fn older_indexes_tell_what_is_in_an_object() {
    let (word, number) = (json!({ "type": "keyword" }), json!({ "type": "integer" }));
    let config = json!({ "name": "p", "format": 2, "mapping": { "properties": {
        "t": { "type": "text" },
        "o": { "properties": { "k": word, "n": number, "in": { "properties": { "k": word } } } },
        "mixed": { "properties": { "k": word, "t": { "type": "text" } } },
    } } });
    let cluster = TestCluster::new();
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let docs = [
        json!({ "_id": "0", "t": "red", "o": { "k": "a", "n": 1 } }),
        json!({ "_id": "1", "t": "red", "o": { "in": { "k": "a" } } }),
        json!({ "_id": "2", "t": "blue", "mixed": { "t": "a" } }),
    ];
    cluster.ingest_docs("p", &docs).await.unwrap();
    for (text, more, wanted) in [
        ("o:*", json!({}), vec![(0, 1.0), (1, 1.0)]),
        ("o:*", json!({ "fields": ["*"] }), vec![(0, 1.0), (1, 1.0)]),
        ("o:*^3", json!({ "boost": 2 }), vec![(0, 6.0), (1, 6.0)]),
        ("o.in:*", json!({}), vec![(1, 1.0)]),
        ("o.in:* o.n:*", json!({}), vec![(0, 1.0), (1, 1.0)]),
        ("o:* AND NOT o.in:*", json!({}), vec![(0, 1.0)]),
        ("o.in:* o.n:*", json!({ "default_operator": "and" }), vec![]),
        ("_exists_:o AND NOT _exists_:o.in", json!({}), vec![(0, 1.0)]),
        ("nosuch:*", json!({}), vec![]),
        ("nosuch:* OR o.k:*", json!({}), vec![(0, 1.0)]),
        ("nosuch:* AND o.k:*", json!({}), vec![]),
        // There is nothing to look for in `!`.
        ("o:* AND t:\"!\"", json!({}), vec![(0, 1.0), (1, 1.0)]),
    ] {
        check(&cluster, clause("query_string", text, more), &wanted).await;
    }
    // Where words are is not listed there.
    for text in ["t:*", "mixed:*", "red AND mixed:*"] {
        let request = json!({ "query": clause("query_string", text, json!({})) });
        let why = format!("{:?}", cluster.search("p", request).await.unwrap_err());
        assert!(why.contains("needs an index created by a later version"), "{text}: {why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_matches_everything_has_a_score() {
    let cluster = index(3, json!({})).await;
    let nothing_typed = |kind: &str| {
        let fields = json!(["t^3", "s"]);
        json!({ "multi_match": { "query": "", "zero_terms_query": "all", "type": kind, "fields": fields } })
    };
    let all = json!({ "match_all": {} });
    for (query, score) in [
        (json!({ "dis_max": { "queries": [all] } }), 1.0),
        (json!({ "dis_max": { "queries": [all, all], "tie_breaker": 0.5 } }), 1.5),
        (nothing_typed("best_fields"), 3.0),
        (nothing_typed("phrase"), 3.0),
        (nothing_typed("most_fields"), 4.0),
        (nothing_typed("bool_prefix"), 4.0),
        (nothing_typed("cross_fields"), 1.0),
    ] {
        let narrowed = json!({ "bool": { "must": query, "filter": { "term": { "n": 1 } } } });
        check(&cluster, narrowed, &[(0, score), (4, score)]).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_read_is_told() {
    let cluster = index(3, json!({})).await;
    for (kind, text, options, why) in [
        ("query_string", "red AND", json!({}), "Failed to parse query [red AND]"),
        ("query_string", "(red", json!({}), "Failed to parse query [(red]"),
        ("query_string", "red)", json!({}), "Failed to parse query [red)]"),
        ("query_string", "[1 TO 2", json!({}), "Failed to parse query [[1 TO 2]"),
        ("query_string", "red^x", json!({}), "Failed to parse query [red^x]"),
        ("query_string", "a\\", json!({}), "Failed to parse query [a\\]"),
        ("query_string", "*oat", json!({ "allow_leading_wildcard": false }), "Failed to parse query [*oat]"),
        ("query_string", "n:abc", json!({ "lenient": false }), "For input string: \"abc\""),
        ("query_string", "d:zz", json!({ "lenient": false }), "failed to parse date field [zz]"),
        (
            "query_string",
            "red~3.5",
            json!({ "lenient": false }),
            "fuzziness needs to be one of 0.0, 1.0 or 2.0 but was 3.5",
        ),
        (
            "query_string",
            "red",
            json!({ "fields": ["t"], "default_field": "t" }),
            "in conjunction with [default_field]",
        ),
        ("query_string", "red", json!({ "type": "foo" }), "failed to parse [multi_match] query type [foo]"),
        ("query_string", "red", json!({ "foo": 1 }), "[query_string] query does not support [foo]"),
        ("simple_query_string", "red", json!({ "foo": 1 }), "[simple_query_string] unsupported field [foo]"),
        ("simple_query_string", "red", json!({ "flags": "FOO" }), "Unknown simple_query_string flag [FOO]"),
        ("query_string", "red", json!({ "enable_position_increments": false }), "not supported yet"),
    ] {
        let query = clause(kind, text, options);
        let error = cluster.search("p", json!({ "query": query })).await.err();
        let told = error.map(|error| format!("{error:?}")).unwrap_or_default();
        assert!(told.contains(&format!("{why:?}").trim_matches('"').to_string()), "{query}: {told}");
    }
}

/// Whatever is asked for is answered or refused soon.
#[tokio::test(flavor = "multi_thread")]
async fn query_strings_are_bounded() {
    let cluster = index(3, json!({})).await;
    let many = |text: &str| text.repeat(200_000 / text.len());
    let texts = [
        many("("),
        many("(a "),
        many("NOT "),
        many("a "),
        many("a* "),
        many("a OR "),
        many("-"),
        many("\""),
        many("\\\""),
        many("[a TO b] "),
        many("a~ "),
        many("(a)"),
        many("(((((((((("),
        many("a | -(b + "),
        many("*?"),
        format!("{}a{}", "(".repeat(50_000), ")".repeat(50_000)),
        format!("{}a{}", "-(b ".repeat(50_000), ")".repeat(50_000)),
        format!("/{}/", many("(a|b)*")),
    ];
    for (n, text) in texts.iter().enumerate() {
        for kind in ["query_string", "simple_query_string"] {
            let started = Instant::now();
            let _ = cluster
                .search("p", json!({ "query": clause(kind, text, json!({ "fields": ["t", "s"] })) }))
                .await;
            // Each takes well under a second of work: the rest is room for a busy machine.
            assert!(started.elapsed() < Duration::from_secs(20), "{n} {kind}: {:?}", started.elapsed());
        }
    }
    let nested = format!("{}red{}", "(".repeat(20), ")".repeat(20));
    for kind in ["query_string", "simple_query_string"] {
        assert_eq!(scores(&cluster, &clause(kind, &nested, json!({ "fields": ["t"] }))).await.len(), 3);
    }
}
