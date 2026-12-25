//! Search and count endpoints.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_search::{Params, SearchRequest, SearchResponse, TrackTotal, View, changes_with_time};
use serde_json::{Value, json};

use super::ApiResult;
use super::asked::Asked;
use super::contexts::check_point_in_time;
use crate::Node;
use crate::counters::Count;

/// A JSON body already serialized, with whether it came from the cache.
fn json_bytes(body: Bytes, cache: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "application/json"), (X_CACHE, cache)], body).into_response()
}

const X_CACHE: header::HeaderName = header::HeaderName::from_static("x-ruskdb-cache");

/// `POST /_search`: every index.
pub(super) async fn search_all(state: State<Node>, asked: Asked) -> ApiResult<Response> {
    answer(state, None, asked).await
}

/// `POST /{index}/_search`.
pub(super) async fn search(
    state: State<Node>,
    Path(index): Path<String>,
    asked: Asked,
) -> ApiResult<Response> {
    answer(state, Some(index), asked).await
}

/// Whether a search is of indexes as they were, or will be. A mention is
/// enough.
fn goes_on(asked: &Asked) -> bool {
    asked.params.get("scroll").is_some() || asked.body.windows(5).any(|word| word == b"\"pit\"")
}

/// Runs the search in the body of a request.
pub(super) async fn answer(
    State(node): State<Node>,
    named: Option<String>,
    asked: Asked,
) -> ApiResult<Response> {
    asked.allow(&[Params::INDICES, Params::URI_QUERY, Params::SEARCH])?;
    let index = named.as_deref().unwrap_or("_all");
    let scope = asked.scope(index)?;
    // The same request against the same versions of the same indexes has
    // the same answer.
    let doing = node.searching(scope).await;
    let options = asked.params.key();
    let unwanted = asked.params.flag("request_cache")? == Some(false);
    let mut key = match &node.results {
        Some(_) if !unwanted && !goes_on(&asked) => {
            let versions = node.search.versions(scope).await?;
            versions.map(|versions| (format!("{index}\n{options}"), versions, asked.body.clone()))
        }
        _ => None,
    };
    if let (Some(results), Some(key)) = (&node.results, &key)
        && let Some(found) = results.get(key)
    {
        doing.searched(true, false, &[]);
        doing.count(Count::CacheHits, 1);
        return Ok(json_bytes(found, "hit"));
    }
    let mut body = asked.search()?;
    let mut request = SearchRequest::from_json(&body)?;
    // The versions are of the indexes that are searched, and vectors or terms
    // may be taken from others. With these in it the request says all that
    // its answer depends on.
    let mut looked_up = false;
    if let Some((.., asked)) = &mut key
        && let Some(filled) = node.search.body_looked_up(&body, scope.expand).await?
    {
        *asked = serde_json::to_vec(&filled).map_err(Error::internal)?.into();
        (request, body, looked_up) = (SearchRequest::from_json(&filled)?, filled, true);
    }
    if changes_with_time(&body) || changes_with_time(&Value::String(options)) {
        key = None;
    }
    if !asked.params.is_empty() {
        request.apply(&asked.params)?;
    }
    if !request.groups.is_empty() || request.profile {
        // Answered from the cache, it would not be counted in them, and take
        // no time.
        key = None;
    }
    if key.is_some() && !request.indices_boost.is_empty() {
        // Another name may come to stand for another index.
        let searched = node.search.resolve(scope).await?;
        let is_searched = |name: &str| searched.iter().any(|target| *target.index == *name);
        if !request.indices_boost.iter().all(|(name, _)| is_searched(name)) {
            key = None;
        }
    }
    check_point_in_time(&request, named.as_deref(), &asked.params)?;
    if looked_up
        && let (Some(results), Some(key)) = (&node.results, &key)
        && let Some(found) = results.get(key)
    {
        doing.searched(true, false, &[]);
        doing.count(Count::CacheHits, 1);
        return Ok(json_bytes(found, "hit"));
    }
    let doing = match &request.point_in_time {
        Some(pit) => node.searching_held(&pit.id).await,
        None => doing,
    };
    let before = node.storage.stats();
    let result = match request.scroll {
        Some(_) => node.search.open_scroll(scope, &request, &body, &asked.params).await,
        None => node.search.search(scope, &request).await,
    };
    doing.searched(result.is_ok(), request.size > 0, &request.groups);
    let response = result?;
    let after = node.storage.stats();
    let (gets, get_bytes) = (after.gets - before.gets, after.get_bytes - before.get_bytes);
    log(&node, index, &asked.body, &response, (gets, get_bytes));

    let stats = json!({ "splits": response.stats, "storage": { "gets": gets, "get_bytes": get_bytes } });
    let view = View { more: vec![("_ruskdb", stats)] };
    let serialized = Bytes::from(serde_json::to_vec(&response.viewed(&view)).map_err(Error::internal)?);
    if let (Some(results), Some(key)) = (&node.results, key)
        && !response.timed_out
        && response.failures.is_empty()
    {
        results.insert(key, serialized.clone());
        doing.count(Count::CacheMisses, 1);
    }
    Ok(json_bytes(serialized, if node.results.is_some() { "miss" } else { "off" }))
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
    asked.allow(&[Params::INDICES, asked.uri_query(), OPTIONS])?;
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
    let scope = asked.scope(&index)?;
    let doing = node.searching(scope).await;
    let result = node.search.search(scope, &request).await;
    doing.searched(result.is_ok(), false, &request.groups);
    let response = result?;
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
