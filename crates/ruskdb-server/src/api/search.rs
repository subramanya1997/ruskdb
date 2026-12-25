//! Search and count endpoints.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use ruskdb_common::Error;
use ruskdb_search::SearchRequest;
use serde_json::{Value, json};

use super::{ApiResult, json_body};
use crate::Node;

/// A JSON body already serialized, with whether it came from the cache.
fn json_bytes(body: Bytes, cache: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "application/json"), (X_CACHE, cache)], body).into_response()
}

const X_CACHE: header::HeaderName = header::HeaderName::from_static("x-ruskdb-cache");

pub(super) async fn search(
    State(node): State<Node>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    // The same request against the same versions of the same indexes has
    // the same answer.
    let key = match &node.results {
        Some(_) => Some((index.clone(), node.search.versions(&index).await?, body.clone())),
        None => None,
    };
    if let (Some(results), Some(key)) = (&node.results, &key)
        && let Some(found) = results.get(key)
    {
        return Ok(json_bytes(found, "hit"));
    }
    let request = SearchRequest::from_json(&json_body(&body)?)?;
    let before = node.storage.stats();
    let response = node.search.search(&index, &request).await?;
    let after = node.storage.stats();

    let took_ms = response.took.as_secs_f64() * 1000.0;
    let gets = after.gets - before.gets;
    let get_bytes = after.get_bytes - before.get_bytes;
    let stats = response.stats;
    // Storage counters are node-wide, so under concurrency the per-query
    // figures include other requests' reads. They are exact when idle.
    if response.took >= node.config.slow_query {
        tracing::warn!(
            index, took_ms, total = response.total, splits_searched = stats.splits_searched,
            splits_pruned = stats.splits_pruned, splits_opened = stats.splits_opened, gets, get_bytes,
            query = %String::from_utf8_lossy(&body), "slow search"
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

    let mut out = response.to_json(&index);
    out["_ruskdb"] = json!({ "splits": stats, "storage": { "gets": gets, "get_bytes": get_bytes } });
    let serialized = Bytes::from(serde_json::to_vec(&out).map_err(Error::internal)?);
    if let (Some(results), Some(key)) = (&node.results, key) {
        results.insert(key, serialized.clone());
    }
    Ok(json_bytes(serialized, if node.results.is_some() { "miss" } else { "off" }))
}

pub(super) async fn count(State(node): State<Node>, Path(index): Path<String>, body: Bytes) -> ApiResult {
    let body = json_body(&body)?;
    let count = node.search.count(&index, body.get("query").cloned()).await?;
    Ok(Json(json!({ "count": count })))
}

/// `POST /_search`: every index.
pub(super) async fn search_all(state: State<Node>, body: Bytes) -> ApiResult<Response> {
    search(state, Path("_all".to_string()), body).await
}

/// `POST /_count`: every index.
pub(super) async fn count_all(state: State<Node>, body: Bytes) -> ApiResult {
    count(state, Path("_all".to_string()), body).await
}

/// `POST /_msearch`: several searches in one request.
pub(super) async fn msearch_all(state: State<Node>, body: Bytes) -> ApiResult {
    msearch(state, Path("_all".to_string()), body).await
}

/// What an `_msearch` header may hold besides the index.
const MSEARCH_HINTS: &[&str] = &[
    "allow_no_indices",
    "allowNoIndices",
    "allow_partial_search_results",
    "ccs_minimize_roundtrips",
    "ccsMinimizeRoundtrips",
    "expand_wildcards",
    "expandWildcards",
    "ignore_throttled",
    "ignoreThrottled",
    "ignore_unavailable",
    "ignoreUnavailable",
    "max_concurrent_shard_requests",
    "preference",
    "project_routing",
    "request_cache",
    "requestCache",
    "routing",
    "search_type",
    "searchType",
    "type",
    "types",
];

/// `POST /{index}/_msearch`. The body is pairs of lines: a header naming
/// the index (`{"index": "a,b"}`, or `{}` for the one in the path) and a
/// search body. The searches run at the same time; each gets its own
/// response or error, in order, so one bad search does not fail the rest.
pub(super) async fn msearch(State(node): State<Node>, Path(index): Path<String>, body: Bytes) -> ApiResult {
    let started = std::time::Instant::now();
    let text = std::str::from_utf8(&body).map_err(|_| Error::invalid("the body is not valid UTF-8"))?;
    // A header line may be empty, so blank lines count, except at the end.
    let lines: Vec<&str> = text.trim_end().lines().collect();
    if !lines.len().is_multiple_of(2) {
        return Err(Error::invalid("[_msearch] needs a header line and a body line for each search").into());
    }
    if lines.len() / 2 > MAX_MSEARCH {
        return Err(Error::invalid(format!("[_msearch] takes at most {MAX_MSEARCH} searches")).into());
    }
    let one = |header: &str, search: &str| {
        let node = node.clone();
        let default_index = index.clone();
        let (header, search) = (header.to_string(), search.to_string());
        async move {
            let header = json_body(header.as_bytes())?;
            let mut named = None;
            let fields = match &header {
                Value::Null => None,
                Value::Object(fields) => Some(fields),
                _ => return Err(Error::invalid("a header must be an object")),
            };
            for (key, value) in fields.into_iter().flatten() {
                match key.as_str() {
                    "index" | "indices" => named = Some(value),
                    // Hints that change nothing here.
                    key if MSEARCH_HINTS.contains(&key) => {}
                    // A misspelt [index] would search something else.
                    other => {
                        let reason = format!("key [{other}] is not supported in the metadata section");
                        return Err(Error::invalid(reason));
                    }
                }
            }
            let target = match named {
                None | Some(Value::Null) => default_index,
                Some(Value::String(name)) => name.clone(),
                Some(Value::Array(names)) => {
                    let names: Option<Vec<&str>> = names.iter().map(Value::as_str).collect();
                    names
                        .ok_or_else(|| Error::invalid("[index] must be a name or a list of names"))?
                        .join(",")
                }
                Some(other) => return Err(Error::invalid(format!("[index] must be a name, got {other}"))),
            };
            if search.trim().is_empty() {
                return Err(Error::invalid("the line after a header must hold a search"));
            }
            let request = SearchRequest::from_json(&json_body(search.as_bytes())?)?;
            let response = node.search.search(&target, &request).await?;
            Ok::<_, Error>(response.to_json(&target))
        }
    };
    let searches = lines.chunks(2).map(|pair| one(pair[0], pair[1]));
    let responses: Vec<Value> = futures::future::join_all(searches)
        .await
        .into_iter()
        .map(|result| match result {
            Ok(mut response) => {
                response["status"] = json!(200);
                response
            }
            Err(error) => {
                let (status, kind) = super::error::classify(&error);
                let reason = error.to_string();
                json!({
                    "error": { "type": kind, "reason": reason, "root_cause": [{ "type": kind, "reason": reason }] },
                    "status": status.as_u16(),
                })
            }
        })
        .collect();
    Ok(Json(json!({ "took": started.elapsed().as_millis() as u64, "responses": responses })))
}

/// Searches one `_msearch` request may carry.
pub(super) const MAX_MSEARCH: usize = 100;
