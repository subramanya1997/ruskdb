//! Sets of synonyms: the API, and what searches make of them.

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{Api, node_on};
use ruskdb_metastore::synonyms::Change;
use serde_json::{Value, json};

fn set(rules: &[(&str, &str)]) -> Value {
    let rules = rules.iter().map(|(id, synonyms)| json!({ "id": id, "synonyms": synonyms }));
    json!({ "synonyms_set": rules.collect::<Vec<_>>() })
}

/// An index whose field `t` is searched with the synonyms of these sets.
fn index_with(sets: Value, more: Value) -> Value {
    let mut filter = json!({ "type": "synonym_graph", "synonyms_set": sets, "updateable": true });
    for (name, value) in more.as_object().into_iter().flatten() {
        filter[name] = value.clone();
    }
    json!({
        "settings": { "analysis": {
            "filter": { "same": filter, "stop": { "type": "stop", "stopwords": ["the"] } },
            "analyzer": { "search": { "tokenizer": "standard", "filter": ["lowercase", "stop", "same"] } },
        } },
        "mappings": { "properties": { "t": { "type": "text", "search_analyzer": "search" } } },
    })
}

async fn put_words(api: &Api, index: &str) {
    for word in ["car", "auto", "bike", "sweet potato"] {
        let id = word.replace(' ', "-");
        api.ok("PUT", &format!("/{index}/_doc/{id}?refresh=true"), json!({ "t": word })).await;
    }
}

/// The ids of what a search finds in an answer.
fn ids(answer: &Value) -> Vec<&str> {
    let hits = answer["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{answer}"));
    let mut ids: Vec<&str> = hits.iter().map(|hit| hit["_id"].as_str().unwrap()).collect();
    ids.sort_unstable();
    ids
}

async fn found(api: &Api, index: &str, text: &str) -> String {
    let query = json!({ "query": { "match": { "t": text } } });
    ids(&api.ok("POST", &format!("/{index}/_search"), query).await).join(" ")
}

#[tokio::test]
async fn sets_and_rules_are_kept() {
    let api = Api::new();
    let (status, answer) = api.call("PUT", "/_synonyms/a", set(&[("2", "a, b"), ("1", "c => d")])).await;
    assert_eq!((status, &answer["result"]), (201, &json!("created")));
    assert_eq!(
        answer["reload_analyzers_details"],
        json!({ "_shards": { "total": 0, "successful": 0, "failed": 0 }, "reload_details": [] })
    );
    assert_eq!(
        api.get("/_synonyms/a").await["synonyms_set"],
        set(&[("1", "c => d"), ("2", "a, b")])["synonyms_set"]
    );
    // All of it is replaced, or some of it added.
    let (status, answer) = api.call("PUT", "/_synonyms/a?refresh=false", set(&[("3", "x, y")])).await;
    assert_eq!((status, answer), (200, json!({ "result": "updated" })));
    api.ok("PUT", "/_synonyms/a?append=true", set(&[("1", "p, q"), ("3", "x, z")])).await;
    assert_eq!(
        api.get("/_synonyms/a").await["synonyms_set"],
        set(&[("1", "p, q"), ("3", "x, z")])["synonyms_set"]
    );

    assert_eq!(api.call("PUT", "/_synonyms/a/4", json!({ "synonyms": "r, s" })).await.0, 201);
    assert_eq!(api.call("PUT", "/_synonyms/a/4", json!({ "synonyms": "r, t" })).await.0, 200);
    assert_eq!(api.get("/_synonyms/a/4").await, json!({ "id": "4", "synonyms": "r, t" }));
    assert_eq!(api.ok("DELETE", "/_synonyms/a/4", Value::Null).await["result"], "deleted");
    for (method, path, body, reason) in [
        ("GET", "/_synonyms/a/4", Value::Null, "synonym rule [4] not found"),
        ("DELETE", "/_synonyms/a/4", Value::Null, "synonym rule [4] not found on synonyms set [a]"),
        ("GET", "/_synonyms/b/4", Value::Null, "synonyms set [b] not found"),
        ("GET", "/_synonyms/b", Value::Null, "synonyms set [b] not found"),
        ("DELETE", "/_synonyms/b", Value::Null, "synonyms set [b] not found"),
        ("PUT", "/_synonyms/b/1", json!({ "synonyms": "a, b" }), "synonyms set [b] not found"),
    ] {
        let refused = api.refused(method, path, body).await;
        assert_eq!(refused, (404, "resource_not_found_exception".into(), reason.into()), "{method} {path}");
    }

    // Rules without ids get some that keep them in their order.
    let rules: Vec<Value> = (0..30).map(|n| json!({ "synonyms": format!("w{n}, v{n}") })).collect();
    api.ok("PUT", "/_synonyms/long", json!({ "synonyms_set": rules })).await;
    let page = api.get("/_synonyms/long?from=28&size=5").await;
    assert_eq!((&page["count"], page["synonyms_set"].as_array().unwrap().len()), (&json!(30), 2));
    assert_eq!(page["synonyms_set"][1]["synonyms"], "w29, v29");
    let after = page["synonyms_set"][0]["id"].as_str().unwrap();
    let rest = api.get(&format!("/_synonyms/long?search_after={after}")).await;
    assert_eq!(rest["synonyms_set"].as_array().unwrap(), &page["synonyms_set"].as_array().unwrap()[1..]);
    assert_eq!(api.get("/_synonyms/long").await["synonyms_set"].as_array().unwrap().len(), 10);

    assert_eq!(api.ok("DELETE", "/_synonyms/a", Value::Null).await, json!({ "acknowledged": true }));
    let left = json!({ "count": 1, "results": [{ "synonyms_set": "long", "count": 30 }] });
    assert_eq!(api.get("/_synonyms").await, left);
    assert_eq!(api.get("/_synonyms?from=1").await, json!({ "count": 1, "results": [] }));
}

#[tokio::test]
async fn what_cannot_be_a_set() {
    let api = Api::new();
    let long = "x".repeat(600);
    for (path, body, kind, reason) in [
        ("/_synonyms/a", "", "illegal_argument_exception", "Failed to parse: "),
        ("/_synonyms/a", "{\"synonyms_set\": 1}", "illegal_argument_exception", "Failed to parse: {\"syn"),
        ("/_synonyms/a", "{\"synonyms_set\": [1]}", "illegal_argument_exception", "Failed to parse: {\"syn"),
        ("/_synonyms/a", "{\"x\": 1}", "illegal_argument_exception", "Failed to parse: {\"x"),
        ("/_synonyms/a/b", "{\"id\": \"b\"}", "illegal_argument_exception", "Failed to parse: {\"id"),
        (
            "/_synonyms/a",
            "{\"synonyms_set\": [{\"synonyms\": \"\"}, {\"synonyms\": \"a => b => c\"}]}",
            "action_request_validation_exception",
            "Validation Failed: 1: [synonyms] field can't be empty;2: More than one explicit mapping",
        ),
        ("/_synonyms/a?refresh=maybe", "{}", "illegal_argument_exception", "Failed to parse value [maybe]"),
        ("/_synonyms/a?nope=1", "{}", "illegal_argument_exception", "request [/_synonyms/a] contains unrec"),
        (
            &format!("/_synonyms/{long}"),
            "{\"synonyms_set\": []}",
            "action_request_validation_exception",
            "Validation Failed: 1: id [xxx",
        ),
    ] {
        let (status, answer) = api.text("PUT", path, body).await;
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!((status, &answer["error"]["type"]), (400, &json!(kind)), "{path} {body}");
        assert!(answer["error"]["reason"].as_str().unwrap().starts_with(reason), "{answer}");
    }
    for (query, reason) in [
        ("from=-1", "Validation Failed: 1: [from] must be a positive integer;"),
        ("size=1x", "Failed to parse int parameter [size] with value [1x]"),
        ("from=1&search_after=a", "[from] and [search_after] cannot be used together"),
        (
            "from=9999&size=2",
            "Validation Failed: 1: Too many results to retrieve. [from] + [size] must be less than or equal to \
             10000;",
        ),
    ] {
        assert_eq!(api.refused("GET", &format!("/_synonyms/a?{query}"), Value::Null).await.2, reason);
    }
}

/// Names of sets are those of nothing else: whatever they are like, they
/// neither get in the way of each other nor out of their place.
#[tokio::test]
async fn any_name_is_only_a_name() {
    let bucket = tempfile::tempdir().unwrap();
    let place = bucket.path().join("inside");
    std::fs::create_dir(&place).unwrap();
    let api = node_on(place.to_str().unwrap(), |_| {});
    let names = ["..%2F..%2Fout", "..", "a%2Fb", "%2A", "%00", "a%20b", "%F0%9F%9A%97", "indexes%2Fx"];
    for (n, name) in names.iter().enumerate() {
        let path = format!("/_synonyms/{name}");
        api.ok("PUT", &path, set(&[("..%2Fx", &format!("w{n}, v{n}"))])).await;
        api.ok("PUT", &format!("{path}/..%2F{name}"), json!({ "synonyms": "a, b" })).await;
    }
    assert_eq!(api.get("/_synonyms").await["count"], names.len());
    for (n, name) in names.iter().enumerate() {
        let rules = api.get(&format!("/_synonyms/{name}")).await["synonyms_set"].take();
        let texts: BTreeSet<&str> =
            rules.as_array().unwrap().iter().map(|rule| rule["synonyms"].as_str().unwrap()).collect();
        assert_eq!(texts, ["a, b", &format!("w{n}, v{n}")].into(), "{name}");
    }
    let outside: Vec<_> =
        std::fs::read_dir(bucket.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(outside, ["inside"]);
}

/// Everything that keeps something of an earlier search, or of what it takes
/// to search an index, has to notice that the synonyms are others.
#[tokio::test]
async fn a_change_shows_in_every_search_at_once() {
    let api = Api::new();
    api.ok("PUT", "/_synonyms/s", set(&[("1", "vehicle => car")])).await;
    api.ok("PUT", "/a", index_with(json!("s"), Value::Null)).await;
    api.ok("PUT", "/b", index_with(json!(["other", "s"]), json!({ "type": "synonym" }))).await;
    put_words(&api, "a").await;
    put_words(&api, "b").await;
    api.ok("POST", "/_aliases", json!({ "actions": [{ "add": { "index": "a", "alias": "alias" } }] })).await;
    let query = json!({ "match": { "t": "vehicle" } });
    api.ok(
        "PUT",
        "/_scripts/stored",
        json!({ "script": { "lang": "mustache", "source": { "query": { "match": { "t": "{{word}}" } } } } }),
    )
    .await;
    let pit = api.ok("POST", "/a/_pit?keep_alive=1m", Value::Null).await["id"].take();

    let look = async || {
        let mut seen = Vec::new();
        for path in ["/a/_search", "/b/_search", "/alias/_search", "/_search?preference=x"] {
            seen.push(ids(&api.ok("POST", path, json!({ "query": query })).await).join(" "));
        }
        let template = json!({ "id": "stored", "params": { "word": "vehicle" } });
        seen.push(ids(&api.ok("POST", "/a/_search/template", template).await).join(" "));
        let several = format!("{{\"index\":\"a\"}}\n{}\n", json!({ "query": query }));
        let answer: Value = serde_json::from_str(&api.text("POST", "/_msearch", several).await.1).unwrap();
        seen.push(ids(&answer["responses"][0]).join(" "));
        // The counts of whole indexes are kept as well, by the words.
        let counting = json!({ "size": 0, "query": query, "aggs": {
            "all": { "filter": query },
            "every": { "global": {}, "aggs": { "of": { "filters": { "filters": { "v": query } } } } },
        } });
        let counts = api.ok("POST", "/a/_search?request_cache=true", counting).await["aggregations"].take();
        seen.push(format!(
            "{} {}",
            counts["all"]["doc_count"], counts["every"]["of"]["buckets"]["v"]["doc_count"]
        ));
        seen.push(api.ok("POST", "/a/_count", json!({ "query": query })).await["count"].to_string());
        // Those of splits are kept as well, for a request about all documents.
        let all = json!({ "size": 0, "aggs": { "v": { "filter": query } } });
        let counts = api.ok("POST", "/a/_search?request_cache=false", all).await["aggregations"].take();
        seen.push(counts["v"]["doc_count"].to_string());
        let shown = json!({ "analyzer": "search", "text": "vehicle" });
        let shown = api.ok("POST", "/a/_analyze", shown).await;
        let tokens = shown["tokens"].as_array().unwrap().iter();
        let mut tokens: Vec<&str> = tokens.map(|token| token["token"].as_str().unwrap()).collect();
        tokens.sort_unstable();
        seen.push(tokens.join(" "));
        seen
    };
    // Asked twice, so that whatever is kept is kept.
    for _ in 0..2 {
        assert_eq!(look().await, ["car", "car", "car", "car car", "car", "car", "1 1", "1", "1", "car"]);
    }
    let changed = api.ok("PUT", "/_synonyms/s/1", json!({ "synonyms": "vehicle => auto, bike" })).await;
    let id = &api.node.identity.id;
    let details =
        |index: &str| json!({ "index": index, "reloaded_analyzers": ["search"], "reloaded_node_ids": [id] });
    assert_eq!(
        changed["reload_analyzers_details"],
        json!({
            "_shards": { "total": 2, "successful": 2, "failed": 0 },
            "reload_details": [details("a"), details("b")],
        })
    );
    let both = "auto bike";
    for _ in 0..2 {
        let expected = [both, both, both, "auto auto bike bike", both, both, "2 2", "2", "2", both];
        assert_eq!(look().await, expected);
    }
    // A point in time is one for the synonyms as well.
    let then = json!({ "pit": { "id": pit }, "query": query });
    assert_eq!(ids(&api.ok("POST", "/_search", then).await), ["car"]);
    api.ok("DELETE", "/_synonyms/s/1", Value::Null).await;
    assert_eq!(found(&api, "a", "vehicle").await, "");
    // The set that was not there when the index was made.
    api.ok("PUT", "/_synonyms/other", set(&[("1", "yam, sweet potato")])).await;
    assert_eq!(
        (found(&api, "a", "yam").await, found(&api, "b", "yam").await),
        ("".into(), "sweet-potato".into())
    );
}

#[tokio::test]
async fn a_change_shows_in_nested_objects_and_in_what_is_marked() {
    let api = Api::new();
    api.ok("PUT", "/_synonyms/s", set(&[("1", "vehicle => car")])).await;
    let mut body = index_with(json!("s"), Value::Null);
    let text = json!({ "type": "text", "search_analyzer": "search" });
    body["mappings"] = json!({ "properties": {
        "t": text,
        "parts": { "type": "nested", "properties": { "t": text } },
    } });
    api.ok("PUT", "/a", body).await;
    for word in ["car", "bike"] {
        let parts = json!([{ "t": word }, { "t": "wheel" }]);
        let path = format!("/a/_doc/{word}?refresh=true");
        api.ok("PUT", &path, json!({ "t": format!("a red {word}"), "parts": parts })).await;
    }
    let look = async || {
        let of = |field: &str| json!({ "match": { field: "vehicle" } });
        let marks = json!({ "fields": { "t": {} } });
        let nested = json!({ "nested": { "path": "parts", "query": of("parts.t"), "inner_hits": {} } });
        let inside = api.ok("POST", "/a/_search", json!({ "query": nested })).await;
        let marked = api.ok("POST", "/a/_search", json!({ "query": of("t"), "highlight": marks })).await;
        let retriever = json!({ "retriever": { "rrf": { "retrievers": [
            { "standard": { "query": of("t") } }, { "standard": { "query": nested } },
        ] } } });
        let fused = api.ok("POST", "/a/_search", retriever).await;
        assert_eq!(ids(&fused), ids(&marked));
        let inner = &inside["hits"]["hits"][0]["inner_hits"]["parts"]["hits"]["hits"][0];
        let marked = &marked["hits"]["hits"][0]["highlight"]["t"][0];
        [ids(&inside).join(" "), inner["_source"]["t"].to_string(), marked.to_string()]
    };
    for _ in 0..2 {
        assert_eq!(look().await, ["car", "\"car\"", "\"a red <em>car</em>\""]);
    }
    api.ok("PUT", "/_synonyms/s/1", json!({ "synonyms": "vehicle => bike" })).await;
    for _ in 0..2 {
        assert_eq!(look().await, ["bike", "\"bike\"", "\"a red <em>bike</em>\""]);
    }
}

#[tokio::test]
async fn indexes_follow_when_they_are_told_to() {
    let api = Api::new();
    api.ok("PUT", "/_synonyms/s", set(&[("1", "vehicle => car")])).await;
    let body = index_with(json!("s"), Value::Null);
    for index in ["a", "b", "c", "plain"] {
        api.ok("PUT", &format!("/{index}"), if index == "plain" { Value::Null } else { body.clone() }).await;
        put_words(&api, index).await;
    }
    api.ok("POST", "/c/_close", Value::Null).await;
    api.ok("PUT", "/_synonyms/s/1?refresh=false", json!({ "synonyms": "vehicle => bike" })).await;
    assert_eq!(
        (found(&api, "a", "vehicle").await, found(&api, "b", "vehicle").await),
        ("car".into(), "car".into())
    );
    // Not even by the round that looks for those that were left behind.
    api.node.sweep().await.unwrap();
    assert_eq!(found(&api, "a", "vehicle").await, "car");

    let none = json!({ "_shards": { "total": 1, "successful": 1, "failed": 0 }, "reload_details": [] });
    assert_eq!(api.get("/a/_reload_search_analyzers?resource=other").await, none);
    assert_eq!(api.get("/plain/_reload_search_analyzers").await, none);
    assert_eq!(found(&api, "a", "vehicle").await, "car");
    let answer = api.ok("POST", "/a/_reload_search_analyzers?resource=s", Value::Null).await;
    assert_eq!(answer["reload_details"][0]["reloaded_analyzers"], json!(["search"]));
    assert_eq!(
        (found(&api, "a", "vehicle").await, found(&api, "b", "vehicle").await),
        ("bike".into(), "car".into())
    );
    let refused = api.refused("POST", "/c/_reload_search_analyzers", Value::Null).await;
    assert_eq!((refused.0, refused.1.as_str()), (400, "index_closed_exception"));
    assert_eq!(api.refused("POST", "/nope/_reload_search_analyzers", Value::Null).await.0, 404);

    // Whoever opens or copies an index gets the newest.
    api.ok("POST", "/c/_open", Value::Null).await;
    assert_eq!(found(&api, "c", "vehicle").await, "bike");
    api.ok("PUT", "/b/_settings", json!({ "index.blocks.write": true })).await;
    assert_eq!(found(&api, "b", "vehicle").await, "car");
    api.ok("PUT", "/b/_clone/copy", Value::Null).await;
    assert_eq!(
        (found(&api, "b", "vehicle").await, found(&api, "copy", "vehicle").await),
        ("car".into(), "bike".into())
    );

    // A set is not deleted from under an open index.
    let refused = api.refused("DELETE", "/_synonyms/s", Value::Null).await;
    let reason = "synonyms set [s] cannot be deleted as it is used in the following indices: a, b, c, copy";
    assert_eq!(refused, (400, "illegal_argument_exception".into(), reason.into()));
    for index in ["a", "b", "copy"] {
        api.ok("DELETE", &format!("/{index}"), Value::Null).await;
    }
    api.ok("POST", "/c/_close", Value::Null).await;
    api.ok("DELETE", "/_synonyms/s", Value::Null).await;
    api.ok("POST", "/c/_open", Value::Null).await;
    assert_eq!(found(&api, "c", "vehicle car").await, "car");
    // Nor do the settings of an index have to be those it was made with.
    api.ok("PUT", "/_synonyms/t", set(&[("1", "vehicle => auto")])).await;
    let change = json!({ "analysis": { "filter": { "same": {
        "type": "synonym", "synonyms_set": "t", "updateable": true,
    } } } });
    api.ok("PUT", "/c/_settings?reopen=true", change).await;
    assert_eq!(found(&api, "c", "vehicle").await, "auto");
}

#[tokio::test]
async fn an_index_that_is_not_lenient_needs_its_sets() {
    let api = Api::new();
    let strict = index_with(json!("s"), json!({ "lenient": false }));
    let made = api.ok("PUT", "/a", strict).await;
    assert_eq!((&made["acknowledged"], &made["shards_acknowledged"]), (&json!(true), &json!(false)));
    let health = api.get("/_cluster/health/a?timeout=0s&level=indices").await;
    assert_eq!((&health["status"], &health["indices"]["a"]["status"]), (&json!("red"), &json!("red")));
    assert_eq!(api.get("/_cluster/stats").await["status"], "red");
    assert_eq!(api.get("/a/_stats").await["indices"], json!({}));
    let told = api.get("/_cluster/allocation/explain").await["unassigned_info"]["details"].take();
    assert!(told.as_str().unwrap().contains("synonyms sets [s] not found"), "{told}");
    let search = api.refused("POST", "/a/_search", Value::Null).await;
    assert_eq!((search.0, search.1.as_str()), (503, "search_phase_execution_exception"), "{search:?}");
    let write = api.refused("PUT", "/a/_doc/1", json!({ "t": "car" })).await;
    assert_eq!((write.0, write.1.as_str()), (503, "no_shard_available_action_exception"));
    // Trying again does not help as long as nothing has changed.
    api.ok("POST", "/_cluster/reroute?retry_failed=true", Value::Null).await;
    assert_eq!(api.get("/_cluster/health").await["status"], "red");

    api.ok("PUT", "/_synonyms/s?refresh=false", set(&[("1", "vehicle => car")])).await;
    assert_eq!(api.get("/_cluster/health").await["status"], "red");
    api.ok("POST", "/_cluster/reroute?retry_failed=true", Value::Null).await;
    assert_eq!(api.get("/_cluster/health").await["status"], "green");
    put_words(&api, "a").await;
    assert_eq!(found(&api, "a", "vehicle").await, "car");

    // A rule that means nothing here: the index goes on with those it has,
    // and says so. Another one takes what it can use.
    api.ok("PUT", "/b", index_with(json!("s"), Value::Null)).await;
    put_words(&api, "b").await;
    let answer = api.ok("PUT", "/_synonyms/s", set(&[("1", "vehicle => bike"), ("2", "the, a")])).await;
    let details = &answer["reload_analyzers_details"];
    let shards = &details["_shards"];
    assert_eq!(
        (&shards["total"], &shards["successful"], &shards["failed"]),
        (&json!(2), &json!(1), &json!(1))
    );
    assert_eq!(
        (&shards["failures"][0]["index"], &shards["failures"][0]["status"]),
        (&json!("a"), &json!("BAD_REQUEST"))
    );
    assert_eq!(details["reload_details"].as_array().unwrap().len(), 1);
    assert_eq!(
        (found(&api, "a", "vehicle").await, found(&api, "b", "vehicle").await),
        ("car".into(), "bike".into())
    );
    // It cannot begin with them.
    api.ok("POST", "/a/_close", Value::Null).await;
    assert_eq!(api.ok("POST", "/a/_open", Value::Null).await["shards_acknowledged"], false);
    assert_eq!(api.refused("POST", "/a/_search", Value::Null).await.0, 503);
    api.ok("DELETE", "/_synonyms/s/2", Value::Null).await;
    assert_eq!(found(&api, "a", "vehicle").await, "bike");
}

#[tokio::test]
async fn documents_are_not_indexed_with_what_may_change() {
    let api = Api::new();
    // What a filter says is read even if there is no such set yet.
    for wrong in [json!({ "updateable": false }), json!({ "lenient": "x" }), json!({ "expand": "x" })] {
        assert_eq!(api.refused("PUT", "/a", index_with(json!("s"), wrong)).await.0, 400);
    }
    let mut body = index_with(json!("s"), Value::Null);
    body["mappings"] = json!({ "properties": { "t": { "type": "text", "analyzer": "search" } } });
    let (status, kind, reason) = api.refused("PUT", "/a", body.clone()).await;
    assert_eq!((status, kind.as_str()), (400, "mapper_parsing_exception"));
    assert!(reason.contains("not allowed to run in index time mode"), "{reason}");
    let inside = body["mappings"].take();
    body["mappings"] =
        json!({ "properties": { "o": { "type": "nested", "properties": inside["properties"] } } });
    assert_eq!(api.refused("PUT", "/a", body.clone()).await.0, 400);
    body.as_object_mut().unwrap().remove("mappings");
    api.ok("PUT", "/a", body.clone()).await;
    let field = json!({ "properties": { "t": { "type": "text", "analyzer": "search" } } });
    assert_eq!(api.refused("PUT", "/a/_mapping", field).await.0, 400);
    assert_eq!(
        api.refused(
            "PUT",
            "/_index_template/x",
            json!({
                "index_patterns": ["x*"],
                "template": { "settings": body["settings"], "mappings": { "properties": { "t": {
                    "type": "text", "analyzer": "search",
                } } } },
            })
        )
        .await
        .0,
        400
    );
    body["settings"]["analysis"]["filter"]["same"]["updateable"] = false.into();
    let reason = api.refused("PUT", "/b", body).await.2;
    assert!(reason.contains("supported only for search time synonyms"), "{reason}");
}

#[tokio::test]
async fn words_may_be_counted_with_what_may_change() {
    let api = Api::new();
    api.ok("PUT", "/_synonyms/s", set(&[("1", "car, auto")])).await;
    let counted = json!({ "type": "token_count", "analyzer": "search" });
    let mut body = index_with(json!("s"), Value::Null);
    body["mappings"]["properties"]["t"]["fields"] = json!({ "n": counted });
    let template = json!({ "index_patterns": ["a*"], "template": body });
    api.ok("PUT", "/_index_template/a", template).await;
    api.ok("PUT", "/a", Value::Null).await;
    api.ok("PUT", "/a/_mapping", json!({ "properties": { "m": counted } })).await;
    api.ok("PUT", "/a/_doc/1?refresh=true", json!({ "t": "a red car", "m": "bike" })).await;
    let answer = api.ok("POST", "/a/_search", json!({ "docvalue_fields": ["t.n", "m"] })).await;
    // The other name of the car stands in the same place, and places count.
    assert_eq!(answer["hits"]["hits"][0]["fields"], json!({ "t.n": [3], "m": [1] }));
}

#[tokio::test]
async fn sets_have_a_limit() {
    let api = Api::new();
    let limit = |most: Value| json!({ "persistent": { "synonyms.max_synonym_rules": most } });
    api.ok("PUT", "/_cluster/settings", limit(2.into())).await;
    let reason = "The number of synonym rules in a synonym set cannot exceed 2";
    let three = set(&[("1", "a, b"), ("2", "a, b"), ("3", "a, b")]);
    assert_eq!(api.refused("PUT", "/_synonyms/s", three.clone()).await.2, reason);
    api.ok("PUT", "/_synonyms/s", set(&[("1", "a, b"), ("2", "a, b")])).await;
    assert_eq!(api.refused("PUT", "/_synonyms/s/3", json!({ "synonyms": "a, b" })).await.2, reason);
    assert_eq!(api.refused("PUT", "/_synonyms/s?append=true", set(&[("3", "a, b")])).await.2, reason);
    api.ok("PUT", "/_synonyms/s/2", json!({ "synonyms": "a, c" })).await;
    api.ok("PUT", "/_cluster/settings", limit(Value::Null)).await;
    api.ok("PUT", "/_synonyms/s", three).await;
    assert_eq!(api.refused("PUT", "/_cluster/settings", limit((-1).into())).await.0, 400);

    // Together the sets of an index may not be larger than what it takes to
    // search it.
    let rule = "x".repeat(15 << 20);
    for name in ["x", "y", "z"] {
        api.ok("PUT", &format!("/_synonyms/{name}"), set(&[("1", &rule)])).await;
    }
    let refused = api.refused("PUT", "/_synonyms/x/2", json!({ "synonyms": "y".repeat(2 << 20) })).await;
    assert!(refused.0 == 400 && refused.2.contains("too long"), "{}", refused.2);
    let refused = api.refused("PUT", "/a", index_with(json!(["x", "y", "z"]), Value::Null)).await;
    assert!(refused.0 == 400 && refused.2.contains("too large"), "{}", refused.2);
    api.ok("PUT", "/a", index_with(json!(["x", "y"]), Value::Null)).await;
}

/// Two nodes change one set and make indexes that use it, all at the same
/// time. No rule gets lost, and in the end each index has all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nodes_do_not_undo_what_others_do() {
    let bucket = tempfile::tempdir().unwrap();
    let uri = bucket.path().to_str().unwrap();
    let nodes = [
        node_on(uri, |_| {}),
        node_on(uri, |config| {
            config.search.manifest_staleness = Duration::from_secs(60);
        }),
    ];
    let [a, b] = &nodes;
    a.ok("PUT", "/_synonyms/s", set(&[])).await;
    a.ok("PUT", "/first", index_with(json!("s"), Value::Null)).await;
    let changing = async |node: &Api, name: &str| {
        for n in 0..12 {
            let rule = json!({ "synonyms": format!("{name}{n} => car") });
            node.ok("PUT", &format!("/_synonyms/s/{name}{n}"), rule).await;
        }
    };
    let making = async |node: &Api, name: &str| {
        for n in 0..6 {
            node.ok("PUT", &format!("/{name}{n}"), index_with(json!("s"), Value::Null)).await;
            node.ok("POST", &format!("/{name}{n}/_close"), Value::Null).await;
            node.ok("POST", &format!("/{name}{n}/_open"), Value::Null).await;
        }
    };
    tokio::join!(changing(a, "x"), changing(b, "y"), making(a, "i"), making(b, "j"));
    let rules = a.get("/_synonyms/s?size=100").await;
    assert_eq!(rules["count"], 24, "{rules}");
    let sets = a.node.metastore.synonym_sets(Duration::ZERO).await.unwrap();
    let newest = &sets.sets["s"].newest;
    for index in a.node.metastore.list_names().await.unwrap() {
        let manifest = a.node.metastore.refresh(&index).await.unwrap();
        assert_eq!(&manifest.config.synonym_sets["s"], newest, "{index}");
    }
}

/// What a node finds with a set that another one has changed: what was before
/// for as long as it goes by the manifest it has, and no longer.
#[tokio::test]
async fn other_nodes_follow_with_the_manifest() {
    let bucket = tempfile::tempdir().unwrap();
    let uri = bucket.path().to_str().unwrap();
    let a = node_on(uri, |_| {});
    let b = node_on(uri, |config| config.search.manifest_staleness = Duration::from_millis(1500));
    a.ok("PUT", "/_synonyms/s", set(&[("1", "vehicle => car")])).await;
    a.ok("PUT", "/a", index_with(json!("s"), Value::Null)).await;
    put_words(&a, "a").await;
    assert_eq!(found(&b, "a", "vehicle").await, "car");
    let changed = std::time::Instant::now();
    a.ok("PUT", "/_synonyms/s/1", json!({ "synonyms": "vehicle => bike" })).await;
    assert_eq!(found(&a, "a", "vehicle").await, "bike");
    let before = found(&b, "a", "vehicle").await;
    assert!(before == "car" || changed.elapsed() > Duration::from_millis(1400), "{before}");
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert_eq!(found(&b, "a", "vehicle").await, "bike");
    // The API itself always looks.
    assert_eq!(b.get("/_synonyms/s/1").await["synonyms"], "vehicle => bike");
}

/// A node may be gone after it has changed a set and before the indexes have
/// it. The next round of any node makes up for that.
#[tokio::test]
async fn what_was_left_half_done_is_finished() {
    let api = Api::new();
    api.ok("PUT", "/_synonyms/s", set(&[("1", "vehicle => car")])).await;
    api.ok("PUT", "/a", index_with(json!("s"), Value::Null)).await;
    put_words(&api, "a").await;
    let rules = std::collections::BTreeMap::from([("1".to_string(), "vehicle => bike".to_string())]);
    let change = Change { reads: false, due: true };
    api.node.metastore.change_synonyms("s", change, move |_| Ok((Some(rules.clone()), ()))).await.unwrap();
    assert_eq!(found(&api, "a", "vehicle").await, "car");
    api.node.sweep().await.unwrap();
    assert_eq!(found(&api, "a", "vehicle").await, "bike");
}
