//! Keeping indexes in shape: refresh, flush, merge, and emptying caches.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Problem};
use ruskdb_metastore::{Expand, Manifest};
use serde_json::{Map, Value, json};

use super::conditions::validation_failed;
use super::options::{Params, expand, flag, strict_flag};
use super::{ApiResult, json_body, settings};
use crate::Node;
use crate::counters::Count;

/// On how many copies something was done. How many copies the bucket keeps is
/// not known here, so only one is said to have been reached.
pub(super) fn shards(indexes: &[Arc<Manifest>]) -> Value {
    let total: u64 = indexes.iter().map(|manifest| 1 + settings::replicas(&manifest.config)).sum();
    json!({ "total": total, "successful": indexes.len(), "failed": 0 })
}

/// There is nothing to do: what has been acknowledged is in the bucket and
/// found by searches. Other nodes find it a moment later; this one is made to
/// look now.
pub(super) async fn refresh(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    look_again(&node, &index, &params, (Count::Refreshes, Count::RefreshMicros)).await
}

async fn look_again(node: &Node, index: &str, params: &Params, counted: (Count, Count)) -> ApiResult {
    let started = Instant::now();
    let expand = expand(params, Expand::DOCUMENTS)?;
    let found = node.metastore.find(index, &expand, Duration::ZERO).await?;
    for manifest in &found {
        node.doing_since(started, &manifest.config.name).done(counted.0, counted.1, 1);
    }
    Ok(Json(json!({ "_shards": shards(&found) })))
}

pub(super) async fn refresh_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    refresh(state, Path("_all".into()), params).await
}

pub(super) async fn flush(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let waits = strict_flag(&params, "wait_if_ongoing")?.unwrap_or(true);
    if strict_flag(&params, "force")?.unwrap_or(false) && !waits {
        return Err(validation_failed(&["wait_if_ongoing must be true for a force flush".into()]).into());
    }
    look_again(&node, &index, &params, (Count::Flushes, Count::FlushMicros)).await
}

pub(super) async fn flush_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    flush(state, Path("_all".into()), params).await
}

/// `POST /{index}/_cache/clear`. Of the caches it is about, there is the one
/// of whole responses. It is emptied for all indexes at once.
pub(super) async fn clear_cache(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let expand = expand(&params, Expand::DOCUMENTS)?;
    let found = node.metastore.find(&index, &expand, node.config.search.manifest_staleness).await?;
    let only_others = ["query", "fielddata"].iter().any(|name| flag(&params, name));
    if strict_flag(&params, "request")?.unwrap_or(!only_others)
        && let Some(results) = &node.results
    {
        results.invalidate_all();
    }
    Ok(Json(json!({ "_shards": shards(&found) })))
}

pub(super) async fn clear_cache_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    clear_cache(state, Path("_all".into()), params).await
}

/// `POST /{index}/_forcemerge`: merges the splits of indexes into as few as
/// possible, now. Fewer splits means less work per search.
pub(super) async fn force_merge(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    // Our own tools have always sent an empty object.
    if !json_body(&body)?.as_object().is_none_or(Map::is_empty) {
        let reason = format!("request [POST /{index}/_forcemerge] does not support having a body");
        return Err(Error::invalid(reason).into());
    }
    let expunge = strict_flag(&params, "only_expunge_deletes")?.unwrap_or(false);
    if let Some(most) = params.get("max_num_segments") {
        let most: i64 = most.parse().map_err(|_| {
            let reason = format!("Failed to parse int parameter [max_num_segments] with value [{most}]");
            let cause = Problem::bad("number_format_exception", format!("For input string: \"{most}\""));
            Error::from(Problem::bad("illegal_argument_exception", reason).because(cause))
        })?;
        if expunge && most > 0 {
            let reason = "cannot set only_expunge_deletes and max_num_segments at the same time, those two \
                          parameters are mutually exclusive";
            return Err(validation_failed(&[reason.into()]).into());
        }
    }
    if !strict_flag(&params, "wait_for_completion")?.unwrap_or(true) {
        return Err(Error::invalid("[wait_for_completion=false] is not supported yet").into());
    }
    let found = node.metastore.find(&index, &expand(&params, Expand::DOCUMENTS)?, Duration::ZERO).await?;
    // Seen through even if the caller stops waiting, or a merge that takes
    // longer than the client's patience would never get done.
    let merging = tokio::spawn({
        let (node, found) = (node.clone(), found.clone());
        async move {
            let (mut merges, mut splits) = (0, 0);
            for known in found {
                let name = &known.config.name;
                if !expunge || known.num_deleted() > 0 {
                    merges += node.ingest.force_merge(name).await?.len();
                }
                splits += node.metastore.refresh(name).await?.splits.len();
            }
            Ok::<_, Error>((merges, splits))
        }
    });
    let (merges, splits) = merging.await.map_err(Error::internal)??;
    let shards = shards(&found);
    Ok(Json(json!({ "acknowledged": true, "_shards": shards, "merges": merges, "splits": splits })))
}

pub(super) async fn force_merge_all(state: State<Node>, params: Query<Params>, body: Bytes) -> ApiResult {
    force_merge(state, Path("_all".into()), params, body).await
}
