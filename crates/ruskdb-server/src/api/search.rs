//! Search and count endpoints.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use ruskdb_search::SearchRequest;
use serde_json::json;

use super::{ApiResult, json_body};
use crate::Node;

pub(super) async fn search(State(node): State<Node>, Path(index): Path<String>, body: Bytes) -> ApiResult {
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
    Ok(Json(out))
}

pub(super) async fn count(State(node): State<Node>, Path(index): Path<String>, body: Bytes) -> ApiResult {
    let body = json_body(&body)?;
    let count = node.search.count(&index, body.get("query").cloned()).await?;
    Ok(Json(json!({ "count": count })))
}
