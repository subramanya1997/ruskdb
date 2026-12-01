//! The query suite. Every query is plain Elasticsearch DSL, so the same
//! suite can run against Elasticsearch or OpenSearch for comparison.

use ruskdb_testkit::LogGenerator;
use serde_json::{Value, json};

pub struct NamedQuery {
    pub name: &'static str,
    pub what: &'static str,
    pub body: Value,
}

/// `newest_ms` is the largest timestamp in the index; "recent" queries cover
/// the final 2% of the indexed time span.
pub fn suite(vocabulary: usize, oldest_ms: i64, newest_ms: i64, exact_totals: bool) -> Vec<NamedQuery> {
    let words = LogGenerator::with_vocabulary(0, vocabulary);
    let word = |rank: usize| words.word(rank.min(vocabulary - 1)).to_owned();
    let recent = newest_ms - (newest_ms - oldest_ms) / 50;
    // Exact hit counts unless told otherwise. Both engines stop counting at
    // 10,000 by default, which lets top-hit queries skip work; asking for
    // exact totals makes every query do all of it.
    let q = |name, what, mut body: Value| {
        if exact_totals {
            body["track_total_hits"] = true.into();
        }
        NamedQuery { name, what, body }
    };
    vec![
        q("term_rare", "one rare word, top 10", json!({ "query": { "match": { "message": word(15_000) } } })),
        q(
            "term_mid",
            "one mid-frequency word, top 10",
            json!({ "query": { "match": { "message": word(200) } } }),
        ),
        q(
            "term_common",
            "one very common word, top 10",
            json!({ "query": { "match": { "message": word(1) } } }),
        ),
        q(
            "and_2",
            "two words, both required, top 10",
            json!({ "query": { "match": { "message": { "query": format!("{} {}", word(20), word(60)), "operator": "and" } } } }),
        ),
        q(
            "or_3",
            "three words, any, top 10",
            json!({ "query": { "match": { "message": format!("{} {} {}", word(30), word(300), word(3000)) } } }),
        ),
        q(
            "phrase",
            "two-word phrase, top 10",
            json!({ "query": { "match_phrase": { "message": format!("{} {}", word(0), word(1)) } } }),
        ),
        q(
            "recent_errors",
            "errors in the newest 2% of time, newest first",
            json!({
                "query": { "bool": { "filter": [
                    { "term": { "level": "error" } },
                    { "range": { "ts": { "gte": recent } } },
                ] } },
                "sort": [{ "ts": "desc" }],
            }),
        ),
        q(
            "recent_search",
            "word search within the newest 2% of time",
            json!({ "query": { "bool": {
                "must": [{ "match": { "message": word(200) } }],
                "filter": [{ "range": { "ts": { "gte": recent } } }],
            } } }),
        ),
        q("newest_10", "the ten newest documents", json!({ "sort": [{ "ts": "desc" }] })),
        q(
            "count_filter",
            "count of documents with status 500 or 503",
            json!({ "size": 0, "query": { "terms": { "status": [500, 503] } } }),
        ),
        q(
            "agg_terms_recent",
            "documents per service in the newest 2% of time",
            json!({
                "size": 0,
                "query": { "range": { "ts": { "gte": recent } } },
                "aggs": { "services": { "terms": { "field": "service" } } },
            }),
        ),
        q(
            "agg_terms_all",
            "documents per service over everything",
            json!({ "size": 0, "aggs": { "services": { "terms": { "field": "service" } } } }),
        ),
        q(
            "agg_stats_filtered",
            "latency stats for one service",
            json!({
                "size": 0,
                "query": { "term": { "service": "checkout" } },
                "aggs": { "latency": { "stats": { "field": "latency_ms" } } },
            }),
        ),
    ]
}
