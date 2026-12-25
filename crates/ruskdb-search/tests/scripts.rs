//! Scripts in searches: finding, scoring, sorting and showing documents.

use std::time::{Duration, Instant};

use ruskdb_common::{Error, IndexConfig};
use ruskdb_search::{Hit, SearchResponse};
use ruskdb_testkit::TestCluster;
use serde_json::{Value, json};

/// Five boats in three splits. One has no length.
async fn boats() -> TestCluster {
    let cluster = TestCluster::new();
    let fields = json!({
        "name": { "type": "keyword", "store": true },
        "about": { "type": "text" },
        "length": { "type": "double" },
        "crew": { "type": "long" },
        "built": { "type": "date" },
        "version": { "type": "keyword" },
    });
    let config = json!({ "name": "boats", "format": 3, "mapping": { "properties": fields } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    let splits = [
        vec![
            json!({ "_id": "a", "name": "Alma", "about": "old green boat", "length": 9.5, "crew": [4, 2],
                    "built": "1931-05-01", "version": "1.10.0" }),
            json!({ "_id": "b", "name": "Berta", "about": "boat with a green boat on deck", "length": 20,
                    "crew": 3, "built": "1988-01-31", "version": "1.9.2" }),
        ],
        vec![
            json!({ "_id": "c", "name": "Cleo", "about": "red raft", "crew": 1, "version": "1.9.2-beta" }),
            json!({ "_id": "d", "name": "Dora", "about": "green ferry", "length": 41.25, "crew": 12,
                    "built": "2004-07-15", "version": "none" }),
        ],
        vec![json!({ "_id": "e", "name": "Edda", "about": "small boat", "length": 4, "crew": 1,
                     "version": "1.9.10" })],
    ];
    for docs in splits {
        cluster.ingest_docs("boats", &docs).await.unwrap();
    }
    assert_eq!(cluster.num_splits("boats").await, 3);
    cluster
}

fn ids(found: &SearchResponse) -> Vec<&str> {
    found.hits.iter().map(|hit| hit.id.as_str()).collect()
}

fn sorted_by(found: &SearchResponse) -> Vec<Value> {
    found.hits.iter().map(|hit| hit.sort[0].clone()).collect()
}

/// The kind and the reason of what is at the bottom of an error.
async fn failure(cluster: &TestCluster, body: Value) -> (String, String) {
    let problem = match cluster.search("boats", body.clone()).await {
        Ok(_) => panic!("no problem with {body}"),
        Err(Error::Problem(problem)) => problem,
        Err(error) => return (String::new(), error.to_string()),
    };
    let told = serde_json::to_value(problem).unwrap();
    let mut at = &told["failed_shards"][0]["reason"];
    if at.is_null() {
        at = &told;
    }
    while at["caused_by"].is_object() {
        at = &at["caused_by"];
    }
    let text = |key: &str| at[key].as_str().unwrap_or_default().to_string();
    (text("type"), text("reason"))
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_find_documents() {
    let boats = boats().await;
    let find = async |query: Value| {
        let mut ids = boats.search_ids("boats", json!({ "query": query })).await;
        ids.sort();
        ids.concat()
    };
    assert_eq!(find(json!({ "script": { "script": "doc['crew'].size() > 1" } })).await, "a");
    let long = json!({ "source": "doc['length'].size() > 0 && doc['length'].value > params.m",
                       "params": { "m": 9 } });
    assert_eq!(find(json!({ "script": { "script": long } })).await, "abd");
    let words = |script: &str| {
        let filter = json!({ "script": { "source": script } });
        json!({ "intervals": { "about": { "match": { "query": "green boat", "filter": filter } } } })
    };
    assert_eq!(find(words("interval.gaps == 0 && interval.start > 0")).await, "ab");
    assert_eq!(find(words("interval.end - interval.start == 1 && interval.start == 3")).await, "b");

    // A script is not run on what other clauses leave out: one of the boats
    // has no length, which would make it fail.
    let longer = json!({ "script": { "script": "doc['length'].value > 5" } });
    let measured = json!({ "exists": { "field": "length" } });
    for clauses in [json!([longer, measured]), json!([measured, longer])] {
        assert_eq!(find(json!({ "bool": { "filter": clauses } })).await, "abd");
        assert_eq!(find(json!({ "bool": { "must": clauses } })).await, "abd");
    }
    let (kind, reason) = failure(&boats, json!({ "query": longer })).await;
    assert_eq!(kind, "illegal_state_exception");
    assert!(reason.starts_with("A document doesn't have a value for a field!"), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_score_documents() {
    let boats = boats().await;
    let scored = |query: Value, script: &str| json!({ "query": { "script_score": { "query": query, "script": { "source": script } } } });
    let green = json!({ "match": { "about": "green" } });
    let found = boats.search("boats", scored(green.clone(), "doc['length'].value * 2")).await.unwrap();
    assert_eq!(ids(&found), ["d", "b", "a"]);
    assert_eq!(found.hits[0].score, Some(82.5));

    let plain = boats.search("boats", json!({ "query": green })).await.unwrap();
    let raised = boats.search("boats", scored(green.clone(), "_score + 100")).await.unwrap();
    assert_eq!(ids(&plain), ids(&raised));
    let gain = raised.hits[0].score.unwrap() - plain.hits[0].score.unwrap();
    assert!((gain - 100.0).abs() < 0.001, "{gain}");

    let mut few = scored(json!({ "match_all": {} }), "doc['crew'].value");
    few["query"]["script_score"]["min_score"] = json!(2);
    let found = boats.search("boats", few).await.unwrap();
    assert_eq!((ids(&found), found.total), (vec!["d", "b", "a"], 3));

    let (kind, reason) = failure(&boats, scored(green, "-doc['crew'].value")).await;
    assert_eq!(kind, "illegal_argument_exception");
    assert!(reason.contains("Must be a non-negative score!"), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_score_the_best_hits_again() {
    let boats = boats().await;
    let by_length = json!({ "script": { "source": "_score * 0 + doc['length'].value" } });
    let body = |window: usize| {
        json!({ "query": { "match": { "about": "boat" } }, "explain": true,
                "rescore": { "window_size": window, "script": by_length } })
    };
    let found = boats.search("boats", body(10)).await.unwrap();
    assert_eq!(ids(&found), ["b", "a", "e"]);
    assert_eq!(found.hits[1].score, Some(9.5));
    let explained = found.hits[1].explanation.as_ref().unwrap();
    assert_eq!(explained["value"], 9.5);
    assert_eq!(explained["details"][0]["description"], "_score: ");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_make_fields() {
    let boats = boats().await;
    let fields = json!({
        "feet": { "script": "Math.round(doc['length'].value * 3.28084)" },
        "all": { "script": "doc['crew']" },
        "mixed": { "script": "[1, 'a', [2.5, null], ['k': true]]" },
        "words": { "script": "new String[] {'a', 'b'}" },
        "none": { "script": "[]" },
        "null": { "script": "null" },
        "year": { "script": "doc['built'].value.getYear()" },
        "given": { "script": { "source": "params._source.name + params.end", "params": { "end": "!" } } },
        "kept": { "script": "params._fields.name.value + params['_fields']['_id'].value" },
        "letter": { "script": "(char) 'x'" },
    });
    let mut body = json!({ "query": { "term": { "name": "Alma" } }, "script_fields": fields });
    let found = boats.search("boats", body.clone()).await.unwrap();
    let [hit] = &found.hits[..] else { panic!("{found:?}") };
    assert!(hit.source.is_none());
    let wanted = json!({
        "feet": [31], "all": [2, 4], "mixed": [1, "a", [2.5, null], { "k": true }], "words": [["a", "b"]],
        "null": [null], "year": [1931], "given": ["Alma!"], "kept": ["Almaa"], "letter": ["<unserializable>"],
    });
    assert_eq!(Value::Object(hit.fields.clone()), wanted);

    body["_source"] = json!(["crew"]);
    let found = boats.search("boats", body).await.unwrap();
    assert_eq!(found.hits[0].source.as_ref().unwrap().get(), r#"{"crew":[4,2]}"#);

    // One boat has no length: that may be ignored.
    let feet = |ignore: bool| {
        json!({ "script_fields": {
            "feet": { "script": "doc['length'].value", "ignore_failure": ignore }, "one": { "script": "1" },
        } })
    };
    let found = boats.search("boats", feet(true)).await.unwrap();
    let bare: Vec<&str> =
        found.hits.iter().filter(|hit| hit.fields.len() == 1).map(|hit| hit.id.as_str()).collect();
    assert_eq!((found.hits.len(), bare), (5, vec!["c"]));
    assert_eq!(failure(&boats, feet(false)).await.0, "illegal_state_exception");

    let many: serde_json::Map<String, Value> =
        (0..33).map(|n| (format!("f{n}"), json!({ "script": "1" }))).collect();
    let (_, reason) = failure(&boats, json!({ "script_fields": many })).await;
    assert!(reason.starts_with("Trying to retrieve too many script_fields."), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_sort_documents() {
    let boats = boats().await;
    let sort = |kind: &str, script: &str, order: &str| json!({ "_script": { "type": kind, "script": script, "order": order } });
    let search = async |sort: Value, more: Value| {
        let mut body = json!({ "sort": sort });
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        boats.search("boats", body).await.unwrap()
    };
    let crew = "doc['crew'].stream().mapToLong(n -> n).sum()";
    let found = search(json!([sort("number", crew, "desc"), "name"]), json!({})).await;
    assert_eq!(ids(&found), ["d", "a", "b", "c", "e"]);
    assert_eq!(sorted_by(&found), [json!(12.0), json!(6.0), json!(3.0), json!(1.0), json!(1.0)]);

    let ending = "def n = doc['name'].value; n.substring(n.length() - 2)";
    let found = search(sort("string", ending, "asc"), json!({})).await;
    assert_eq!(ids(&found), ["e", "c", "a", "d", "b"]);
    assert_eq!(sorted_by(&found), ["da", "eo", "ma", "ra", "ta"]);
    let found = search(sort("string", ending, "desc"), json!({ "size": 2 })).await;
    assert_eq!(ids(&found), ["b", "d"]);
    let found = search(sort("string", ending, "desc"), json!({ "size": 2, "search_after": ["ra"] })).await;
    assert_eq!(ids(&found), ["a", "c"]);

    let versions = sort("version", "doc['version'].value", "asc");
    let found = search(versions.clone(), json!({})).await;
    assert_eq!(sorted_by(&found), ["1.9.2-beta", "1.9.2", "1.9.10", "1.10.0", "none"]);
    let found = search(versions, json!({ "search_after": ["1.9.5"], "size": 2 })).await;
    assert_eq!(sorted_by(&found), ["1.9.10", "1.10.0"]);

    // What there is no word for comes last, whatever the order.
    let some = "if (doc['length'].size() == 0) { return null } return doc['name'].value";
    for (order, wanted) in [("asc", ["a", "b", "d", "e", "c"]), ("desc", ["e", "d", "b", "a", "c"])] {
        let found = search(sort("string", some, order), json!({})).await;
        assert_eq!(ids(&found), wanted);
        assert_eq!(found.hits[4].sort, [Value::Null]);
    }

    // A field may decide first, and a script between those it finds equal.
    let first = json!([{ "crew": "asc" }, sort("string", "doc['name'].value", "desc")]);
    let found = search(first, json!({ "size": 3 })).await;
    assert_eq!(ids(&found), ["e", "c", "a"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_sort_the_top_hits_of_buckets() {
    let boats = boats().await;
    let top = async |sort: Value| {
        let top = json!({ "top_hits": { "size": 2, "_source": false, "sort": sort } });
        let filters = json!({ "all": { "match_all": {} }, "small": { "range": { "length": { "lt": 10 } } } });
        let aggs = json!({ "f": { "filters": { "filters": filters }, "aggs": { "top": top } } });
        let found = boats.search("boats", json!({ "size": 0, "aggs": aggs })).await.unwrap();
        let of = |bucket: &str| {
            let hits = &found.aggregations.as_ref().unwrap()["f"]["buckets"][bucket]["top"]["hits"]["hits"];
            hits.as_array().unwrap().iter().map(|hit| hit["sort"].to_string()).collect::<Vec<_>>().join(" ")
        };
        [of("all"), of("small")]
    };
    let sort =
        |kind: &str, script: &str| json!({ "_script": { "type": kind, "script": script, "order": "desc" } });
    let name = "doc['name'].value.toLowerCase()";
    assert_eq!(top(sort("string", name)).await, [r#"["edda"] ["dora"]"#, r#"["edda"] ["alma"]"#]);
    let some = "def l = doc['length']; l.size() == 0 || l.value > 20 ? null : doc['name'].value.substring(1)";
    let both = json!([sort("string", some), { "name": "asc" }]);
    let wanted = [r#"["lma","Alma"] ["erta","Berta"]"#, r#"["lma","Alma"] ["dda","Edda"]"#];
    assert_eq!(top(both).await, wanted);
    let versions = sort("version", "doc['version'].value");
    assert_eq!(top(versions).await, [r#"["none"] ["1.10.0"]"#, r#"["1.10.0"] ["1.9.10"]"#]);
    let numbers = sort("number", "_score + doc['crew'].value");
    assert_eq!(top(numbers).await, ["[13.0] [4.0]", "[3.0] [2.0]"]);
}

/// Scripts are at work on several threads, each on segments of its own.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_read_what_is_kept_about_documents() {
    let boats = boats().await;
    boats.ingest_docs("boats", &[json!({ "_id": "c", "crew": 9 })]).await.unwrap();
    let body = json!({
        "sort": "_doc",
        "query": { "script": { "script": "doc['_seq_no'].value > 1" } },
        "script_fields": {
            "number": { "script": "doc['_seq_no'].value" },
            "version": { "script": "def name = '_version'; field('_version').get(0L) + doc[name].value" },
        },
    });
    let found = boats.search("boats", body).await.unwrap();
    let told = |hit: &Hit| format!("{} {} {}", hit.id, hit.fields["number"], hit.fields["version"]);
    let told: Vec<String> = found.hits.iter().map(told).collect();
    assert_eq!(told, ["d [3] [2]", "e [4] [2]", "c [5] [4]"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn versions_are_only_there_for_scripts_that_name_them() {
    let boats = boats().await;
    let late = json!({ "source": "doc[params.name]", "params": { "name": "_version" } });
    let late = json!({ "script_fields": { "x": { "script": late } } });
    let (_, reason) = failure(&boats, late).await;
    assert!(reason.starts_with("the field [_version] can only be read by scripts"), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_that_sort_are_told_what_every_match_scores() {
    let boats = boats().await;
    let sort = json!({ "_script": { "type": "number", "script": "_score * 10" } });
    let by_score = async |query: Value| {
        let found = boats.search("boats", json!({ "query": query, "sort": sort })).await.unwrap();
        sorted_by(&found)[0].clone()
    };
    assert_eq!(by_score(json!({ "match_all": {} })).await, 10.0);
    assert_eq!(by_score(json!({ "bool": { "filter": { "term": { "crew": 1 } } } })).await, 10.0);
    assert_eq!(by_score(json!({ "match": { "about": "boat" } })).await, 0.0);
    let either = json!([{ "match_all": {} }, { "match": { "about": "boat" } }]);
    let mut body = json!({ "query": { "bool": { "should": either } }, "sort": sort });
    let (_, reason) = failure(&boats, body.clone()).await;
    assert!(reason.contains("needs [track_scores]"), "{reason}");
    body["track_scores"] = json!(true);
    assert_eq!(sorted_by(&boats.search("boats", body).await.unwrap())[0], 10.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_documents_are_sorted_by_words() {
    let cluster = TestCluster::new();
    let config =
        json!({ "name": "many", "format": 3, "mapping": { "properties": { "n": { "type": "long" } } } });
    cluster.create_index(serde_json::from_value::<IndexConfig>(config).unwrap()).await;
    for split in 0..6 {
        let docs: Vec<Value> = (0..500).map(|n| json!({ "n": (n * 6 + split) * 7919 % 3000 })).collect();
        cluster.ingest_docs("many", &docs).await.unwrap();
    }
    let script = "String.format('%05d', new def[] {doc['n'].value})";
    let body = |order: &str| {
        json!({ "size": 40, "from": 5,
                "sort": { "_script": { "type": "string", "script": script, "order": order } } })
    };
    let found = cluster.search("many", body("asc")).await.unwrap();
    let wanted: Vec<Value> = (5..45).map(|n| format!("{n:05}").into()).collect();
    assert_eq!((sorted_by(&found), found.total), (wanted, 3000));
    let found = cluster.search("many", body("desc")).await.unwrap();
    let wanted: Vec<Value> = (5..45).map(|n| format!("{:05}", 2999 - n).into()).collect();
    assert_eq!(sorted_by(&found), wanted);
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_scripts_come_to_an_end() {
    let boats = boats().await;
    let endless = "int i = 1; while (i > 0) { i = 2 } i";
    let nothing = json!({ "match_all": {} });
    let started = Instant::now();
    for mut body in [
        json!({ "query": { "script": { "script": "int i = 1; while (i > 0) { i = 2 } true" } } }),
        json!({ "query": { "script_score": { "query": nothing, "script": { "source": endless } } } }),
        json!({ "sort": { "_script": { "type": "number", "script": endless } } }),
        json!({ "query": { "intervals": { "about": { "match": {
            "query": "boat", "filter": { "script": { "source": "while (true) { int i = interval.start }" } } } } } } }),
    ] {
        body["timeout"] = json!("20ms");
        let found = boats.search("boats", body.clone()).await.unwrap();
        assert!(found.timed_out && found.hits.is_empty(), "{body}");
    }
    // The time does not count once there are hits, but nobody waits for them
    // any longer. A script that ran on would keep the test from ending.
    let body = json!({ "script_fields": { "x": { "script": endless } } });
    assert!(tokio::time::timeout(Duration::from_millis(100), boats.search("boats", body)).await.is_err());
    assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_wrong_with_a_script_is_told() {
    let boats = boats().await;
    let cases = [
        (json!({ "query": { "script": { "script": "doc['nope'].value > 1" } } }), {
            "No field found for [nope] in mapping"
        }),
        (json!({ "query": { "script": { "script": { "id": "nope" } } } }), {
            "unable to find script [nope] in cluster state"
        }),
        (json!({ "script_fields": { "x": { "script": "nope" } } }), "cannot resolve symbol [nope]"),
        (json!({ "script_fields": { "x": {} } }), "Script field [x] requires a [script]"),
        (json!({ "sort": { "_script": { "script": "1" } } }), "Required [type]"),
        (json!({ "sort": { "_script": { "type": "number" } } }), "Required [script]"),
        (json!({ "sort": { "_script": { "type": "string", "script": "'a'", "mode": "sum" } } }), {
            "script sort of type [string] doesn't support mode [sum]"
        }),
        (json!({ "rescore": { "script": {} } }), "script_score: script must not be null"),
    ];
    for (body, wanted) in cases {
        assert_eq!(failure(&boats, body.clone()).await.1, wanted, "{body}");
    }
}
