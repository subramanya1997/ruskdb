//! Search and count endpoints.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_search::{Params, SearchRequest, SearchResponse, TrackTotal, View};
use serde_json::{Value, json};

use super::ApiResult;
use super::asked::Asked;
use crate::Node;

/// A JSON body already serialized, with whether it came from the cache.
fn json_bytes(body: Bytes, cache: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "application/json"), (X_CACHE, cache)], body).into_response()
}

const X_CACHE: header::HeaderName = header::HeaderName::from_static("x-ruskdb-cache");

/// `POST /_search`: every index.
pub(super) async fn search_all(state: State<Node>, asked: Asked) -> ApiResult<Response> {
    search(state, Path("_all".to_string()), asked).await
}

/// `POST /{index}/_search`.
pub(super) async fn search(
    State(node): State<Node>,
    Path(index): Path<String>,
    asked: Asked,
) -> ApiResult<Response> {
    asked.allow(&[Params::INDICES, Params::URI_QUERY, Params::SEARCH])?;
    // The same request against the same versions of the same indexes has
    // the same answer.
    let key = match &node.results {
        Some(_) if repeats(&asked)? => {
            let versions = node.search.versions(&index).await?;
            Some((format!("{index}\n{}", asked.params.key()), versions, asked.body.clone()))
        }
        _ => None,
    };
    if let (Some(results), Some(key)) = (&node.results, &key)
        && let Some(found) = results.get(key)
    {
        return Ok(json_bytes(found, "hit"));
    }
    let mut request = SearchRequest::from_json(&asked.json()?)?;
    if !asked.params.is_empty() {
        request.apply(&asked.params)?;
    }
    let before = node.storage.stats();
    let response = node.search.search(&index, &request).await?;
    let after = node.storage.stats();
    let (gets, get_bytes) = (after.gets - before.gets, after.get_bytes - before.get_bytes);
    log(&node, &index, &asked.body, &response, (gets, get_bytes));

    let stats = json!({ "splits": response.stats, "storage": { "gets": gets, "get_bytes": get_bytes } });
    let view = View {
        total_as_int: asked.params.flag("rest_total_hits_as_int")? == Some(true),
        more: vec![("_ruskdb", stats)],
    };
    let serialized = Bytes::from(serde_json::to_vec(&response.viewed(&view)).map_err(Error::internal)?);
    if let (Some(results), Some(key)) = (&node.results, key)
        && !response.timed_out
        && response.failures.is_empty()
    {
        results.insert(key, serialized.clone());
    }
    Ok(json_bytes(serialized, if node.results.is_some() { "miss" } else { "off" }))
}

/// Whether asking again would give the same answer, for as long as the
/// indexes stay the same.
fn repeats(asked: &Asked) -> Result<bool> {
    if asked.params.is_empty() {
        return Ok(!tells_time(&asked.body));
    }
    let unwanted = asked.params.flag("request_cache")? == Some(false);
    Ok(!unwanted && !tells_time(&asked.body) && !tells_time(asked.params.key().as_bytes()))
}

/// Whether a request may have to do with the current time: it has a date
/// like `now-1d/d`. Better to run some searches for the word "now" again
/// than to answer with yesterday's documents.
fn tells_time(text: &[u8]) -> bool {
    let is_letter = |at: Option<usize>| at.and_then(|at| text.get(at)).is_some_and(u8::is_ascii_alphanumeric);
    text.windows(3)
        .enumerate()
        .any(|(at, word)| word == b"now" && !is_letter(at.checked_sub(1)) && !is_letter(Some(at + 3)))
}

fn log(node: &Node, index: &str, body: &Bytes, response: &SearchResponse, (gets, get_bytes): (u64, u64)) {
    let took_ms = response.took.as_secs_f64() * 1000.0;
    let stats = response.stats;
    // Storage counters are node-wide, so under concurrency the per-query
    // figures include other requests' reads. They are exact when idle.
    if response.took >= node.config.slow_query {
        tracing::warn!(
            index, took_ms, total = response.total, splits_searched = stats.splits_searched,
            splits_pruned = stats.splits_pruned, splits_opened = stats.splits_opened, gets, get_bytes,
            query = %String::from_utf8_lossy(body), "slow search"
        );
    } else {
        tracing::debug!(
            index,
            took_ms,
            total = response.total,
            splits_searched = stats.splits_searched,
            splits_pruned = stats.splits_pruned,
            splits_opened = stats.splits_opened,
            gets,
            get_bytes,
            "search"
        );
    }
}

/// `POST /_count`: every index.
pub(super) async fn count_all(state: State<Node>, asked: Asked) -> ApiResult {
    count(state, Path("_all".to_string()), asked).await
}

/// `POST /{index}/_count`.
pub(super) async fn count(State(node): State<Node>, Path(index): Path<String>, asked: Asked) -> ApiResult {
    const OPTIONS: &[&str] = &["min_score", "preference", "routing", "source", "stats", "terminate_after"];
    asked.allow(&[Params::INDICES, Params::URI_QUERY, OPTIONS])?;
    let mut request = SearchRequest { query: only_query(&asked.json()?)?, size: 0, ..Default::default() };
    if !asked.params.is_empty() {
        request.apply(&asked.params)?;
        if let Some(score) = asked.params.text("min_score") {
            let score = score.parse().map_err(|_| {
                Error::invalid(format!("Failed to parse float parameter [min_score] with value [{score}]"))
            })?;
            request.min_score = Some(score);
        }
    }
    request.track_total = TrackTotal::Exact;
    let response = node.search.search(&index, &request).await?;
    let mut out = json!({ "count": response.total, "_shards": response.shards() });
    if let Some(early) = response.terminated_early {
        out["terminated_early"] = json!(early);
    }
    Ok(Json(out))
}

/// The query in a body that may hold nothing else.
pub(super) fn only_query(body: &Value) -> Result<Option<Value>> {
    let Some(body) = body.as_object() else { return Ok(None) };
    match body.iter().find(|(key, value)| *key != "query" || !value.is_object()) {
        Some((key, _)) => {
            let reason = format!("request does not support [{key}]");
            Err(Problem::bad("parsing_exception", reason).into())
        }
        None => Ok(body.get("query").cloned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_about_the_time() {
        for text in [r#"{"gte":"now"}"#, r#"{"gte":"now-1d/d"}"#, "q=date:>now\n", "[now TO *]"] {
            assert!(tells_time(text.as_bytes()), "{text}");
        }
        for text in [r#"{"query":"snow"}"#, r#"{"query":"know nowhere"}"#, ""] {
            assert!(!tells_time(text.as_bytes()), "{text}");
        }
    }
}
