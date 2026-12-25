//! Search and count endpoints.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use ruskdb_common::Error;
use ruskdb_metastore::Expand;
use ruskdb_search::{Scope, SearchRequest};
use serde_json::{Value, json};

use super::options::{Params, expand};
use super::{ApiResult, json_body};
use crate::Node;
use crate::counters::Count;

/// A JSON body already serialized, with whether it came from the cache.
fn json_bytes(body: Bytes, cache: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "application/json"), (X_CACHE, cache)], body).into_response()
}

const X_CACHE: header::HeaderName = header::HeaderName::from_static("x-ruskdb-cache");

pub(super) async fn search(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    let scope = Scope { expression: &index, expand: expand(&params, Expand::DOCUMENTS)? };
    // The same request against the same versions of the same indexes has
    // the same answer.
    let doing = node.searching(scope).await;
    let mut key = match &node.results {
        Some(_) => {
            let versions = node.search.versions(scope).await?;
            versions.map(|versions| (index.clone(), versions, body.clone()))
        }
        None => None,
    };
    if let (Some(results), Some(key)) = (&node.results, &key)
        && let Some(found) = results.get(key)
    {
        doing.searched(true, false, &[]);
        doing.count(Count::CacheHits, 1);
        return Ok(json_bytes(found, "hit"));
    }
    let parsed = json_body(&body)?;
    if ruskdb_search::changes_with_time(&parsed) {
        key = None;
    }
    let request = SearchRequest::from_json(&parsed)?;
    if !request.groups.is_empty() {
        // Answered from the cache, it would not be counted in them.
        key = None;
    }
    let before = node.storage.stats();
    let result = node.search.search(scope, &request).await;
    doing.searched(result.is_ok(), request.size > 0, &request.groups);
    let response = result?;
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
        doing.count(Count::CacheMisses, 1);
    }
    Ok(json_bytes(serialized, if node.results.is_some() { "miss" } else { "off" }))
}

pub(super) async fn count(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let scope = Scope { expression: &index, expand: expand(&params, Expand::DOCUMENTS)? };
    let body = json_body(&body)?;
    let doing = node.searching(scope).await;
    let count = node.search.count(scope, body.get("query").cloned()).await;
    doing.searched(count.is_ok(), false, &[]);
    let count = count?;
    Ok(Json(json!({ "count": count })))
}

/// `POST /_search`: every index.
pub(super) async fn search_all(
    state: State<Node>,
    params: Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    search(state, Path("_all".to_string()), params, body).await
}

/// `POST /_count`: every index.
pub(super) async fn count_all(state: State<Node>, params: Query<Params>, body: Bytes) -> ApiResult {
    count(state, Path("_all".to_string()), params, body).await
}

/// `POST /_msearch`: several searches in one request.
pub(super) async fn msearch_all(state: State<Node>, params: Query<Params>, body: Bytes) -> ApiResult {
    msearch(state, Path("_all".to_string()), params, body).await
}

/// What an `_msearch` header may hold besides the index.
const MSEARCH_HINTS: &[&str] = &[
    "allow_partial_search_results",
    "ccs_minimize_roundtrips",
    "ccsMinimizeRoundtrips",
    "ignore_throttled",
    "ignoreThrottled",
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

/// What an `_msearch` header may say about the index, under each of its
/// names and under that of the parameter.
const MSEARCH_EXPAND: &[(&str, &str)] = &[
    ("allow_no_indices", "allow_no_indices"),
    ("allowNoIndices", "allow_no_indices"),
    ("expand_wildcards", "expand_wildcards"),
    ("expandWildcards", "expand_wildcards"),
    ("ignore_unavailable", "ignore_unavailable"),
    ("ignoreUnavailable", "ignore_unavailable"),
];

/// A value from a header the way a parameter has it.
fn as_param(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(list) => list.iter().map(as_param).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// `POST /{index}/_msearch`. The body is pairs of lines: a header naming
/// the index (`{"index": "a,b"}`, or `{}` for the one in the path) and a
/// search body. The searches run at the same time; each gets its own
/// response or error, in order, so one bad search does not fail the rest.
pub(super) async fn msearch(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let started = std::time::Instant::now();
    let usual = expand(&params, Expand::DOCUMENTS)?;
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
            let (mut named, mut options) = (None, Params::new());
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
                    other => {
                        if let Some((_, param)) = MSEARCH_EXPAND.iter().find(|(name, _)| *name == other) {
                            options.insert(param.to_string(), as_param(value));
                            continue;
                        }
                        // A misspelt [index] would search something else.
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
            let scope = Scope { expression: &target, expand: expand(&options, usual)? };
            let doing = node.searching(scope).await;
            let result = node.search.search(scope, &request).await;
            doing.searched(result.is_ok(), request.size > 0, &request.groups);
            let response = result?;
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
                let status = super::error::classify(&error).0.as_u16();
                json!({ "error": super::error::error_body(&error), "status": status })
            }
        })
        .collect();
    Ok(Json(json!({ "took": started.elapsed().as_millis() as u64, "responses": responses })))
}

/// Searches one `_msearch` request may carry.
pub(super) const MAX_MSEARCH: usize = 100;
