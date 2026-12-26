//! Small rules of the API: what is refused and how that is said, and what
//! settings and single options change.

mod common;

use common::Api;
use serde_json::{Value, json};

/// The ids of the hits, in their order.
fn ids(answer: &Value) -> Vec<&str> {
    let hits = answer["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{answer}"));
    hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect()
}

/// The type and the reason of what went wrong in the only index of a search.
async fn failure(api: &Api, path: &str, body: Value) -> (String, String) {
    let (status, answer) = api.call("POST", path, body).await;
    assert_eq!(status, 400, "{answer}");
    let why = &answer["error"]["failed_shards"][0]["reason"];
    (why["type"].as_str().unwrap_or_default().into(), why["reason"].as_str().unwrap_or_default().into())
}

#[tokio::test(flavor = "multi_thread")]
async fn names_of_fields_have_something_in_them() {
    let api = Api::new();
    let named = |name: &str| json!({ "mappings": { "properties": { name: { "type": "long" } } } });
    for (name, why) in [
        ("", "field name cannot be an empty string"),
        ("a..b", "field name cannot be an empty string: [a..b]"),
        (" ", "field name cannot contain only whitespaces"),
        ("a. .b", "field name cannot contain only whitespaces: [a. .b]"),
        ("..", "field name cannot contain only dots"),
    ] {
        let (status, answer) = api.call("PUT", "/a", named(name)).await;
        assert_eq!((status, &answer["error"]["type"]), (400, &json!("mapper_parsing_exception")), "{name}");
        assert_eq!(answer["error"]["reason"], format!("Failed to parse mapping: {why}"), "{name}");
        let cause = json!({ "type": "illegal_argument_exception", "reason": why });
        assert_eq!(answer["error"]["caused_by"], cause, "{name}");
    }
    api.ok("PUT", "/a", named("a.b.")).await;
    let mapping = api.get("/a/_mapping").await["a"]["mappings"].clone();
    assert_eq!(mapping, json!({ "properties": { "a": { "properties": { "b": { "type": "long" } } } } }));
}

#[tokio::test(flavor = "multi_thread")]
async fn aliases_are_not_given_what_cannot_be_theirs() {
    let api = Api::new();
    api.ok("PUT", "/b", Value::Null).await;
    let create = |alias: Value| json!({ "aliases": { "x": alias } });
    let act = |alias: Value| {
        let mut add = json!({ "index": "b", "alias": "x" });
        add.as_object_mut().unwrap().extend(alias.as_object().unwrap().clone());
        json!({ "actions": [{ "add": add }] })
    };
    for (alias, on_create, on_act) in [
        (json!({ "filter": "x" }), "Unsupported String type value [x] for field [filter] in alias [x]", true),
        (
            json!({ "filter": true }),
            "Unsupported boolean type value [true] for field [filter] in alias [x]",
            true,
        ),
        (json!({ "filter": 3 }), "Unknown token [VALUE_NUMBER] in alias [x]", true),
        (json!({ "filter": null }), "Unknown token [VALUE_NULL] in alias [x]", true),
        (
            json!({ "routing": true }),
            "Unsupported boolean type value [true] for field [routing] in alias [x]",
            true,
        ),
        // Only the list of actions takes numbers for texts.
        (json!({ "routing": 3 }), "Unknown token [VALUE_NUMBER] in alias [x]", false),
    ] {
        let (status, kind, why) = api.refused("PUT", "/a", create(alias.clone())).await;
        assert_eq!((status, &*kind, &*why), (400, "illegal_argument_exception", on_create));
        let (status, answer) = api.call("POST", "/_aliases", act(alias.clone())).await;
        assert_eq!(status, if on_act { 400 } else { 200 }, "{alias}: {answer}");
        // A template would else make indexes without the filter it names.
        let template = json!({ "index_patterns": ["z*"], "template": create(alias.clone()) });
        let (status, answer) = api.call("PUT", "/_index_template/t", template).await;
        assert_eq!(
            status,
            if alias["filter"] == Value::Null && alias.get("routing").is_none() { 200 } else { 400 },
            "{alias}: {answer}"
        );
    }
    let aliases = api.get("/b/_alias").await["b"]["aliases"].clone();
    assert_eq!(aliases, json!({ "x": { "index_routing": "3", "search_routing": "3" } }));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cluster_says_whether_parts_of_an_answer_will_do() {
    let api = Api::new();
    api.ok("PUT", "/a/_doc/1", json!({ "n": 1 })).await;
    api.ok("PUT", "/b/_doc/1", json!({ "m": 1 })).await;
    let sorted = || json!({ "sort": "n" });
    let lines = "{\"index\":\"a,b\"}\n{\"sort\":\"n\"}\n";
    let set = |value: Value| json!({ "persistent": { "search.default_allow_partial_results": value } });

    let answer = api.ok("POST", "/a,b/_search", sorted()).await;
    assert_eq!((ids(&answer), &answer["_shards"]["failed"]), (vec!["1"], &json!(1)));

    api.ok("PUT", "/_cluster/settings", set(json!(false))).await;
    let (status, kind, why) = api.refused("POST", "/a,b/_search", sorted()).await;
    assert_eq!((status, &*kind, &*why), (400, "search_phase_execution_exception", "Partial shards failure"));
    let answer: Value = serde_json::from_str(&api.text("POST", "/_msearch", lines).await.1).unwrap();
    assert_eq!(answer["responses"][0]["error"]["reason"], "Partial shards failure", "{answer}");
    assert_eq!(api.call("POST", "/a,b/_search?scroll=1m", sorted()).await.0, 400);
    // Who says so gets them all the same.
    let partly = "/a,b/_search?allow_partial_search_results=true";
    assert_eq!(api.ok("POST", partly, sorted()).await["_shards"]["failed"], 1);

    api.ok("PUT", "/_cluster/settings", set(Value::Null)).await;
    assert_eq!(api.ok("POST", "/a,b/_search", sorted()).await["_shards"]["failed"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cluster_says_how_long_contexts_are_kept() {
    let api = Api::new();
    api.ok("PUT", "/a/_doc/1", json!({ "n": 1 })).await;
    let set = |usual: Value, longest: Value| json!({ "transient": { "search.default_keep_alive": usual, "search.max_keep_alive": longest } });
    assert_eq!(api.call("POST", "/a/_pit?keep_alive=2m", Value::Null).await.0, 200);
    api.ok("PUT", "/_cluster/settings", set(json!("30s"), json!("1m"))).await;
    for path in ["/a/_pit?keep_alive=2m", "/a/_search?scroll=2m"] {
        let (status, answer) = api.call("POST", path, Value::Null).await;
        let told = answer.to_string();
        assert!(status == 400 && told.contains("(2m) is too large. It must be less than (1m)"), "{told}");
    }
    assert_eq!(api.call("POST", "/a/_pit?keep_alive=1m", Value::Null).await.0, 200);
    let (_, _, why) = api.refused("PUT", "/_cluster/settings", set(json!("2m"), json!("1m"))).await;
    assert!(why.ends_with("was (2m > 1m)"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_are_found_by_their_sequence_numbers() {
    let api = Api::new();
    let mapping = json!({ "mappings": { "properties": { "n": { "type": "long" } } } });
    api.ok("PUT", "/a", mapping).await;
    // Numbers 0 to 9 in as many splits, of which 3 has been written over by
    // 8 and 5 deleted by 9.
    for id in 0..8 {
        api.ok("PUT", &format!("/a/_doc/{id}"), json!({ "n": id })).await;
    }
    api.ok("PUT", "/a/_doc/3", json!({ "n": 30 })).await;
    api.ok("DELETE", "/a/_doc/5", Value::Null).await;
    let by_number = |query: Value| json!({ "query": query, "sort": [{ "_seq_no": "asc" }] });
    // Before and after everything is in one split.
    for merged in [false, true] {
        if merged {
            api.ok("POST", "/a/_forcemerge?max_num_segments=1", Value::Null).await;
        }
        for (query, expected) in [
            (json!({ "match_all": {} }), &["0", "1", "2", "4", "6", "7", "3"][..]),
            (json!({ "exists": { "field": "_seq_no" } }), &["0", "1", "2", "4", "6", "7", "3"]),
            (json!({ "term": { "_seq_no": 4 } }), &["4"]),
            (json!({ "term": { "_seq_no": 3 } }), &[]),
            (json!({ "term": { "_seq_no": 5 } }), &[]),
            (json!({ "terms": { "_seq_no": [8, "1", 2, -7, 99] } }), &["1", "2", "3"]),
            (json!({ "range": { "_seq_no": { "gt": 4 } } }), &["6", "7", "3"]),
            (json!({ "range": { "_seq_no": { "gte": 2, "lt": 7 } } }), &["2", "4", "6"]),
            (json!({ "range": { "_seq_no": { "gt": 7, "lt": 8 } } }), &[]),
            (json!({ "bool": { "must_not": { "range": { "_seq_no": { "lte": 6 } } } } }), &["7", "3"]),
            (json!({ "exists": { "field": "_primary_term" } }), &[]),
        ] {
            let answer = api.ok("POST", "/a/_search", by_number(query.clone())).await;
            assert_eq!(ids(&answer), expected, "merged: {merged}, {query}");
        }
        let last = json!({ "size": 2, "sort": [{ "_seq_no": "desc" }], "seq_no_primary_term": true });
        let answer = api.ok("POST", "/a/_search", last).await;
        let told: Vec<_> = answer["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| (&hit["sort"][0], &hit["_seq_no"]))
            .collect();
        assert_eq!(told, [(&json!(8), &json!(8)), (&json!(7), &json!(7))], "merged: {merged}");
    }
    // Nested objects have those of the documents they are in.
    api.ok("PUT", "/b", json!({ "mappings": { "properties": { "o": { "type": "nested" } } } })).await;
    for id in 0..3 {
        api.ok("PUT", &format!("/b/_doc/{id}"), json!({ "o": [{ "n": id }, { "n": 9 }] })).await;
    }
    for (clause, expected) in [
        (json!({ "range": { "_seq_no": { "gte": 1 } } }), &["1", "2"][..]),
        (json!({ "bool": { "filter": [{ "term": { "_seq_no": 1 } }, { "term": { "o.n": 1 } }] } }), &["1"]),
        (json!({ "bool": { "filter": [{ "term": { "_seq_no": 1 } }, { "term": { "o.n": 2 } }] } }), &[]),
        (json!({ "exists": { "field": "_seq_no" } }), &["0", "1", "2"]),
    ] {
        let inside = json!({ "sort": "_seq_no", "query": { "nested": { "path": "o", "query": clause } } });
        assert_eq!(ids(&api.ok("POST", "/b/_search", inside).await), expected, "{clause}");
    }
    let sorted = json!({ "query": { "nested": {
        "path": "o", "query": { "match_all": {} }, "inner_hits": { "sort": "_seq_no" },
    } } });
    let (_, why) = failure(&api, "/b/_search", sorted).await;
    assert_eq!(why, "sorting nested objects by [_seq_no] is not supported yet");
    let (_, why) =
        failure(&api, "/a/_search", json!({ "query": { "terms": { "_seq_no": [1, "r"] } } })).await;
    assert_eq!(why, "failed to create query: For input string: \"r\"");
    for query in [
        json!({ "exists": { "field": "_source" } }),
        json!({ "term": { "_version": 1 } }),
        json!({ "range": { "_doc_count": { "gte": 1 } } }),
        json!({ "exists": { "field": "_doc_count" } }),
    ] {
        let (kind, why) = failure(&api, "/a/_search", json!({ "query": query })).await;
        assert!(kind == "query_shard_exception" && why.ends_with("is not searchable"), "{why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn indexes_without_sequence_numbers_do_not_tell_them() {
    let api = Api::new();
    let settings = json!({ "settings": { "index.disable_sequence_numbers": true } });
    api.ok("PUT", "/a", settings).await;
    let number = |answer: &Value| (answer["_seq_no"].clone(), answer["_primary_term"].clone());
    let none = (json!(-2), json!(0));
    assert_eq!(number(&api.ok("PUT", "/a/_doc/1", json!({ "a": 1 })).await), none);
    // What a hit says can be sent back.
    let again = api.ok("PUT", "/a/_doc/1?if_seq_no=-2&if_primary_term=0", json!({ "a": 2 })).await;
    assert_eq!((number(&again), &again["_version"]), (none.clone(), &json!(2)));
    let known = api.get("/a/_doc/1").await;
    assert!(known.get("_seq_no").is_none() && known["_version"] == 2, "{known}");
    let found = api.ok("POST", "/a/_search", json!({ "seq_no_primary_term": true })).await;
    assert_eq!(number(&found["hits"]["hits"][0]), none);

    for (method, path, body, expected) in [
        ("PUT", "/a/_doc/1?if_seq_no=0&if_primary_term=1", json!({}), "o_c_c_not_supported_exception"),
        ("DELETE", "/a/_doc/1?if_seq_no=0&if_primary_term=1", Value::Null, "o_c_c_not_supported_exception"),
        ("POST", "/a/_update/1", json!({ "doc": { "a": 3 } }), "update_not_supported_exception"),
    ] {
        let (status, kind, _) = api.refused(method, path, body).await;
        assert_eq!((status, &*kind), (400, expected), "{method} {path}");
    }
    let refused = "Cannot query field [_seq_no]: _seq_no cannot be queried when \
                   [index.disable_sequence_numbers] is [true]";
    for body in [
        json!({ "query": { "terms": { "_seq_no": [0] } } }),
        json!({ "docvalue_fields": ["_seq_no"] }),
        json!({ "sort": "_seq_no" }),
    ] {
        let (_, why) = failure(&api, "/a/_search", body.clone()).await;
        assert!(why.ends_with(refused), "{body}: {why}");
    }
    let nothing = json!({ "query": { "exists": { "field": "_seq_no" } } });
    assert!(ids(&api.ok("POST", "/a/_search", nothing).await).is_empty());
    // What reads and writes by itself still notices changes in between.
    let all = json!({ "query": { "match_all": {} } });
    assert_eq!(api.ok("POST", "/a/_update_by_query", all.clone()).await["updated"], 1);
    assert_eq!(api.ok("POST", "/a/_delete_by_query", all).await["deleted"], 1);
    let change = json!({ "index.disable_sequence_numbers": false });
    assert_eq!(api.refused("PUT", "/a/_settings", change).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_inside_others_say_only_what_is_wrong() {
    let api = Api::new();
    let index = json!({
        "settings": { "index.max_result_window": 2, "index.max_regex_length": 5 },
        "mappings": { "properties": { "k": { "type": "keyword" }, "t": { "type": "text" } } },
    });
    api.ok("PUT", "/a", index).await;
    api.ok("PUT", "/a/_doc/1", json!({ "k": "abcdefgh", "t": "x" })).await;
    let too_many = "Too many ids specified, allowed max result window is [2]";
    let too_long = "The length of prefix [8] used in the Prefix Query request has exceeded the allowed maximum \
                    of [5]. This maximum can be set by changing the [index.max_regex_length] index level setting.";
    for (query, why) in [
        (json!({ "ids": { "values": ["1", "2", "3"] } }), too_many),
        (json!({ "prefix": { "k": "abcdefgh" } }), too_long),
    ] {
        let wrapped = ("query_shard_exception".to_string(), format!("failed to create query: {why}"));
        let bare = ("illegal_argument_exception".to_string(), why.to_string());
        for (mut body, expected) in [
            (json!({ "query": query }), &wrapped),
            (json!({ "post_filter": query }), &wrapped),
            (json!({ "aggs": { "x": { "filter": query } } }), &bare),
            (
                json!({ "aggs": { "x": { "filters": { "filters": { "y": { "bool": { "must": query } } } } } } }),
                &bare,
            ),
            (json!({ "highlight": { "fields": { "t": { "highlight_query": query } } } }), &bare),
        ] {
            body["size"] = json!(1);
            assert_eq!(failure(&api, "/a/_search", body.clone()).await, *expected, "{body}");
        }
    }
    let short = json!({ "size": 1, "query": { "prefix": { "k": "abcde" } } });
    assert_eq!(ids(&api.ok("POST", "/a/_search", short).await), ["1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_end_at_times_that_can_be_told() {
    let api = Api::new();
    let index =
        json!({ "mappings": { "properties": { "d": { "type": "date" }, "n": { "type": "date_nanos" } } } });
    api.ok("PUT", "/a", index).await;
    api.ok("PUT", "/a/_doc/1", json!({ "d": "2020-01-01", "n": "2020-01-01" })).await;
    let range = |field: &str, end: &str, time: Value| json!({ "query": { "range": { field: { end: time, "format": "date_optional_time" } } } });
    let last = json!("292278994-08-17T07:12:55.807Z");
    assert_eq!(ids(&api.ok("POST", "/a/_search", range("d", "lte", last.clone())).await), ["1"]);
    assert!(ids(&api.ok("POST", "/a/_search", range("d", "gte", last)).await).is_empty());
    for (field, end, time, why) in [
        (
            "d",
            "lte",
            json!("292278994-08-17T07:12:55.808Z"),
            "too far in the future to be represented in a long",
        ),
        ("d", "lte", json!(522000000), "too far in the future to be represented in a long"),
        ("d", "gte", json!(-522000000), "too far in the past to be represented in a long"),
        ("n", "lte", json!("2263"), "is after 2262-04-11T23:47:16.854775807"),
        ("n", "gte", json!("1969"), "is before the epoch in 1970"),
    ] {
        let (kind, told) = failure(&api, "/a/_search", range(field, end, time)).await;
        assert!(kind == "illegal_argument_exception" && told.contains(why), "{field} {end}: {told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn texts_make_the_fields_that_the_index_wants() {
    let api = Api::new();
    let both = json!({ "type": "text", "fields": { "keyword": { "type": "keyword", "ignore_above": 256 } } });
    let of = |text: bool, keyword: bool| json!({ "settings": { "index.mapping.dynamic_strings": { "auto_text": text, "auto_keyword_subfield": keyword } } });
    for (settings, expected) in [
        (json!({}), both),
        (of(true, false), json!({ "type": "text" })),
        (of(false, false), json!({ "type": "keyword" })),
    ] {
        api.ok("PUT", "/a", settings.clone()).await;
        api.ok("PUT", "/a/_doc/1", json!({ "s": "x" })).await;
        let field = api.get("/a/_mapping").await["a"]["mappings"]["properties"]["s"].clone();
        assert_eq!(field, expected, "{settings}");
        api.ok("DELETE", "/a", Value::Null).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn indexes_to_look_things_up_in_are_one_shard() {
    let api = Api::new();
    let index =
        |shards: Value| json!({ "settings": { "index.mode": "lookup", "index.number_of_shards": shards } });
    api.ok("PUT", "/a", json!({ "settings": { "index.mode": "lookup" }, "aliases": { "x": {}, "y": {} } }))
        .await;
    // It is no stream of events, so nothing is added to its mapping.
    let known = api.get("/a").await["a"].clone();
    assert_eq!((&known["mappings"], &known["settings"]["index"]["mode"]), (&json!({}), &json!("lookup")));
    let (status, _, why) = api.refused("PUT", "/b", index(json!(2))).await;
    let expected =
        "index with [lookup] mode must have [index.number_of_shards] set to 1 or unset; provided 2";
    assert_eq!((status, &*why), (400, expected));

    // What is asked for by mode has only names for such indexes.
    api.ok("PUT", "/c", json!({ "aliases": { "x": {}, "z": {} } })).await;
    let names = |answer: &Value, kind: &str| -> Vec<String> {
        answer[kind].as_array().unwrap().iter().map(|one| one["name"].as_str().unwrap().into()).collect()
    };
    for (mode, indexes, aliases) in [
        ("lookup", &["a"][..], &["x", "y"][..]),
        ("standard", &["c"], &["x", "z"]),
        ("lookup,standard", &["a", "c"], &["x", "y", "z"]),
        ("logsdb", &[], &[]),
    ] {
        let answer = api.get(&format!("/_resolve/index/*?mode={mode}")).await;
        assert_eq!(
            (names(&answer, "indices"), names(&answer, "aliases")),
            (
                indexes.iter().map(|name| name.to_string()).collect(),
                aliases.iter().map(|name| name.to_string()).collect()
            ),
            "{mode}"
        );
    }
    let uuid = api.get("/a/_settings").await["a"]["settings"]["index"]["uuid"].clone();
    let uuid = uuid.as_str().unwrap();
    assert!(
        uuid.len() == 22 && uuid.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)),
        "{uuid}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_choose_templates_for_their_new_fields() {
    let api = Api::new();
    let index = json!({ "mappings": { "dynamic_templates": [
        { "place": { "mapping": { "type": "geo_point" } } },
        { "word": { "mapping": { "type": "keyword" } } },
        { "my": { "match": "my*", "mapping": { "type": "ip" } } },
    ] } });
    api.ok("PUT", "/a", index).await;
    let send = async |lines: &[Value]| -> Vec<Value> {
        let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let answer: Value = serde_json::from_str(&api.text("POST", "/a/_bulk", lines).await.1).unwrap();
        answer["items"]
            .as_array()
            .unwrap_or_else(|| panic!("{answer}"))
            .iter()
            .map(|item| item["index"].clone())
            .collect()
    };
    let choose = |id: &str, chosen: Value| json!({ "index": { "_id": id, "dynamic_templates": chosen } });
    let items = send(&[
        choose("1", json!({ "at": "place" })),
        json!({ "at": "41.12,-71.34", "my_ip": "::1", "other": "text" }),
        choose("2", json!({ "at": "nowhere", "unused": "nowhere" })),
        json!({ "at": "41.12,-71.34" }),
        choose("3", json!({ "new": "nowhere" })),
        json!({ "new": 1 }),
    ])
    .await;
    // A name counts only for a field that is new.
    assert_eq!((&items[0]["status"], &items[1]["status"]), (&json!(201), &json!(201)), "{items:?}");
    let why = "Can't find dynamic template for dynamic template name [nowhere] of field [new]";
    assert_eq!((&items[2]["status"], &items[2]["error"]["reason"]), (&json!(400), &json!(why)));

    // What a later document adds is no help to one before it.
    let items = send(&[
        choose("4", json!({ "o": "word" })),
        json!({ "o.in": "x" }),
        choose("5", json!({ "o.in": "word" })),
        json!({ "o.in": "x" }),
        choose("6", json!({ "o": "word" })),
        json!({ "o.in": "x" }),
    ])
    .await;
    let statuses: Vec<_> = items.iter().map(|item| &item["status"]).collect();
    assert_eq!(statuses, [400, 201, 201]);
    let why = "failed to parse field [o] of type [keyword] in document with id '4'. Preview of field's value: '{in=x}'";
    assert_eq!(items[0]["error"]["reason"], why);

    let fields = api.get("/a/_mapping").await["a"]["mappings"]["properties"].clone();
    // A template that says nothing of what it is for has to be chosen.
    assert_eq!((&fields["at"]["type"], &fields["other"]["type"]), (&json!("geo_point"), &json!("text")));
    assert_eq!(
        (&fields["my_ip"]["type"], &fields["o"]["properties"]["in"]["type"]),
        (&json!("ip"), &json!("keyword"))
    );
    assert!(fields.get("new").is_none(), "{fields}");
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_are_not_values_even_where_malformed_ones_are_ignored() {
    let api = Api::new();
    let field = |kind: &str| json!({ "type": kind, "ignore_malformed": true });
    let index = json!({ "mappings": { "properties": {
        "i": field("ip"), "n": field("long"), "d": field("date"),
        "r": { "type": "long_range", "copy_to": "c" }, "c": { "type": "keyword" },
    } } });
    api.ok("PUT", "/a", index).await;
    for (document, status) in [
        (json!({ "i": { "a": 1 } }), 400),
        (json!({ "n": { "a": 1 } }), 400),
        (json!({ "i": "x", "n": "x" }), 201),
        // Dates overlook that.
        (json!({ "d": { "a": 1 } }), 201),
    ] {
        let (told, answer) = api.call("POST", "/a/_doc", document.clone()).await;
        assert_eq!(told, status, "{document}: {answer}");
    }
    let (_, kind, why) = api.refused("POST", "/a/_doc", json!({ "r": { "gte": 1 } })).await;
    assert_eq!(kind, "document_parsing_exception");
    assert!(why.starts_with("Cannot copy field [r] to fields [c]. Copy-to currently only works"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn routing_is_a_column_for_who_asks_for_one() {
    let api = Api::new();
    api.ok("PUT", "/a", json!({ "mappings": { "_routing": { "doc_values": true } } })).await;
    api.ok("PUT", "/b", Value::Null).await;
    for (index, id, routing) in [("a", 1, "x"), ("a", 2, "y"), ("a", 3, "x"), ("b", 1, "x")] {
        api.ok("PUT", &format!("/{index}/_doc/{id}?routing={routing}"), json!({ "f": 1 })).await;
    }
    let by_routing = json!({ "size": 0, "aggs": { "r": { "terms": { "field": "_routing" } } } });
    let buckets =
        api.ok("POST", "/a/_search", by_routing.clone()).await["aggregations"]["r"]["buckets"].clone();
    assert_eq!(buckets, json!([{ "key": "x", "doc_count": 2 }, { "key": "y", "doc_count": 1 }]));
    assert_eq!(api.call("POST", "/b/_search", by_routing).await.0, 400);
    for (index, aggregatable) in [("a", true), ("b", false)] {
        let told = api.get(&format!("/{index}/_field_caps?fields=_routing")).await;
        assert_eq!(told["fields"]["_routing"]["_routing"]["aggregatable"], aggregatable, "{told}");
    }
    for (change, why) in [
        (json!({ "doc_values": false }), "Cannot update parameter [doc_values] from [true] to [false]"),
        (
            json!({ "doc_values": true, "required": true }),
            "Cannot update parameter [required] from [false] to [true]",
        ),
        (json!({ "path": "f" }), "unknown parameter [path] on metadata field [_routing]"),
    ] {
        let (status, _, told) = api.refused("PUT", "/a/_mapping", json!({ "_routing": change })).await;
        assert!(status == 400 && told.contains(why), "{told}");
    }
    // Saying nothing takes nothing back.
    api.ok("PUT", "/c", json!({ "mappings": { "_routing": { "required": true } } })).await;
    api.ok("PUT", "/c/_mapping", json!({ "_routing": {} })).await;
    assert_eq!(api.refused("PUT", "/c/_doc/1", json!({})).await.1, "routing_missing_exception");
}

#[tokio::test(flavor = "multi_thread")]
async fn named_functions_tell_what_they_give() {
    let api = Api::new();
    api.ok("PUT", "/a/_doc/1", json!({ "f": 1, "n": 5 })).await;
    let is = |value: i64, name: Value| json!({ "term": { "f": { "value": value, "_name": name } } });
    let bare = |value: i64| json!({ "term": { "f": value } });
    for (functions, expected) in [
        (json!([{ "filter": is(1, json!("in")), "weight": 2 }]), json!({ "in": 2.0 })),
        (json!([{ "filter": bare(1), "_name": "w", "weight": 2 }]), json!({ "w": 2.0 })),
        (json!([{ "filter": is(1, json!("in")), "_name": "w", "weight": 2 }]), json!({ "w": 2.0 })),
        (
            json!([{ "filter": { "bool": { "must": is(1, json!("in")) } }, "_name": "w", "weight": 2 }]),
            json!({ "in": 1.0, "w": 2.0 }),
        ),
        (
            json!([
                { "_name": "n", "field_value_factor": { "field": "n" }, "weight": 3 },
                { "filter": bare(2), "_name": "no", "weight": 2 },
            ]),
            json!({ "n": 15.0 }),
        ),
    ] {
        let query = json!({ "query": { "function_score": { "functions": functions } } });
        let answer = api.ok("POST", "/a/_search?include_named_queries_score=true", query).await;
        assert_eq!(answer["hits"]["hits"][0]["matched_queries"], expected, "{functions}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn words_nearby_are_found_in_columns() {
    let api = Api::new();
    let index = json!({ "mappings": { "properties": { "k": { "type": "keyword", "index": false } } } });
    api.ok("PUT", "/a", index).await;
    api.ok("PUT", "/a/_doc/1", json!({ "k": ["kitten", "dog"] })).await;
    api.ok("PUT", "/a/_doc/2", json!({ "k": "cat" })).await;
    for (sought, expected) in [
        (json!("mitten"), &["1"][..]),
        (json!({ "value": "mittes", "fuzziness": 1 }), &[]),
        (json!({ "value": "mittes", "fuzziness": 2 }), &["1"]),
        (json!({ "value": "mitten", "prefix_length": 1 }), &[]),
    ] {
        let answer = api.ok("POST", "/a/_search", json!({ "query": { "fuzzy": { "k": sought } } })).await;
        assert_eq!(ids(&answer), expected, "{sought}");
        assert!(expected.is_empty() || answer["hits"]["max_score"] == 1.0, "{answer}");
    }
    let typed = json!({ "query": { "match": { "k": { "query": "cta", "fuzziness": 1 } } } });
    assert_eq!(ids(&api.ok("POST", "/a/_search", typed).await), ["2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_concerns_several_searches_is_asked_of_all() {
    let api = Api::new();
    api.ok("PUT", "/a/_doc/1", json!({ "f": 1 })).await;
    let as_int = "/_msearch?rest_total_hits_as_int=true";
    let lines = "{\"index\":\"a\"}\n{}\n{\"index\":\"a\"}\n{\"track_total_hits\":10}\n";
    let (status, answer) = api.text("POST", as_int, lines).await;
    assert!(status == 400 && answer.contains("tracking of total hits is not accurate, got 10"), "{answer}");
    let lines = "{\"index\":\"a\"}\n{}\n{\"index\":\"a\"}\n{\"track_total_hits\":false}\n";
    let answer: Value = serde_json::from_str(&api.text("POST", as_int, lines).await.1).unwrap();
    let totals = [0, 1].map(|n| answer["responses"][n]["hits"]["total"].clone());
    assert_eq!(totals, [1, -1], "{answer}");
    // A search that cannot be read is still only its own mishap.
    let lines = "{\"index\":\"a\"}\n{\"size\":-3}\n{\"index\":\"a\"}\n{}\n";
    let answer: Value = serde_json::from_str(&api.text("POST", "/_msearch", lines).await.1).unwrap();
    let statuses = [0, 1].map(|n| answer["responses"][n]["status"].clone());
    assert_eq!(statuses, [400, 200], "{answer}");

    let pit = api.ok("POST", "/a/_pit?keep_alive=1m", Value::Null).await["id"].clone();
    let body = json!({ "pit": { "id": pit } });
    let (status, answer) = api.text("POST", "/_msearch", format!("{{}}\n{body}\n")).await;
    assert_eq!(status, 200, "{answer}");
    let (status, answer) = api.text("POST", "/_msearch", format!("{{\"index\":\"a\"}}\n{body}\n")).await;
    assert!(status == 400 && answer.contains("[indices] cannot be used with point in time"), "{answer}");
    let (_, _, why) = api
        .refused("POST", "/_mget", json!({ "docs": [{ "_index": "a", "_id": "1" }, { "_index": "a" }] }))
        .await;
    assert_eq!(why, "Validation Failed: 1: id is missing for doc 1;");
}

#[tokio::test(flavor = "multi_thread")]
async fn indexes_say_into_how_many_slices_work_is_cut() {
    let api = Api::new();
    for (index, shards) in [("three", 3), ("one", 1)] {
        api.ok("PUT", &format!("/{index}"), json!({ "settings": { "number_of_shards": shards } })).await;
    }
    for id in 0..20 {
        api.ok("PUT", &format!("/three/_doc/{id}"), json!({ "a": 1 })).await;
    }
    for (path, slices) in [
        ("/three/_update_by_query?slices=auto", 3),
        ("/three/_update_by_query?slices=2", 2),
        ("/three,one/_update_by_query?slices=auto", 0),
        ("/three/_update_by_query?slices=auto&max_docs=2", 2),
    ] {
        let answer = api.ok("POST", path, Value::Null).await;
        assert_eq!(answer["slices"].as_array().map_or(0, Vec::len), slices, "{path}: {answer}");
        assert_eq!(answer["updated"], if path.contains("max_docs") { 2 } else { 20 }, "{path}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_said_what_is_known_of_itself() {
    let api = Api::new();
    assert_eq!(api.get("/_capabilities?method=GET&path=/_nope").await["supported"], Value::Null);
    let features = api.get("/_features").await["features"].clone();
    assert_eq!(
        features.as_array().map(|all| all.iter().map(|one| &one["name"]).collect()),
        Some(vec![&json!("synonyms"), &json!("tasks")])
    );
    // Closed indexes are no match, but aliases of open ones are, whatever is
    // said about wildcards.
    api.ok("PUT", "/open", json!({ "aliases": { "x": {} } })).await;
    api.ok("PUT", "/shut", Value::Null).await;
    api.ok("POST", "/shut/_close", Value::Null).await;
    for (asked, matches) in [
        ("o*", true),
        ("shut", false),
        ("s*?expand_wildcards=closed", false),
        ("*?expand_wildcards=closed", true),
    ] {
        let told = api.get(&format!("/_resolve/cluster/{asked}")).await["(local)"].clone();
        assert_eq!(told["matching_indices"], matches, "{asked}: {told}");
    }
    let filter = |side: Value| {
        let mut filter = json!({ "type": "edge_ngram", "side": side });
        filter.as_object_mut().unwrap().retain(|_, value| !value.is_null());
        json!({ "settings": { "analysis": { "filter": { "e": filter } } } })
    };
    let told = api.warnings("PUT", "/b", filter(json!("back")), &[]).await;
    assert!(told.len() == 1 && told[0].starts_with("The [side] parameter is deprecated"), "{told:?}");
    assert!(api.warnings("PUT", "/c", filter(Value::Null), &[]).await.is_empty());
}
