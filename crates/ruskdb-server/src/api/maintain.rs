//! Keeping indexes in shape: refresh, flush, merge, and emptying caches.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use ruskdb_common::{Error, Problem};
use ruskdb_metastore::names::matches;
use ruskdb_metastore::{Expand, Manifest};
use serde_json::{Map, Value, json};

use super::conditions::validation_failed;
use super::options::{Params, expand, flag, strict_flag};
use super::tasks::opaque_id;
use super::{ApiResult, json_body, settings};
use crate::Node;
use crate::counters::Count;
use crate::tasks::{About, Silent};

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

/// `POST /{index}/_cache/clear`. Of the caches it is about, there are the one
/// of whole responses, which is emptied for all indexes at once, and the words
/// of texts in memory.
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
    if strict_flag(&params, "fielddata")?
        .unwrap_or(!["query", "request"].iter().any(|name| flag(&params, name)))
    {
        let fields = params.get("fields").or_else(|| params.get("fielddata_fields"));
        let is_meant =
            |name: &str| fields.is_none_or(|fields| fields.split(',').any(|pattern| matches(pattern, name)));
        found.iter().for_each(|manifest| node.search.clear_fielddata(manifest, is_meant));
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
    headers: HeaderMap,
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
    let waits = strict_flag(&params, "wait_for_completion")?.unwrap_or(true);
    let found = node.metastore.find(&index, &expand(&params, Expand::DOCUMENTS)?, Duration::ZERO).await?;
    // Seen through even if the caller stops waiting, or a merge that takes
    // longer than the client's patience would never get done.
    let names = found.iter().map(|known| known.config.name.as_str()).collect::<Vec<_>>().join(", ");
    let about = About {
        action: "indices:admin/forcemerge",
        description: format!("force-merge [{names}]"),
        cancellable: false,
        opaque_id: opaque_id(&headers),
    };
    let task = node.tasks.begin(&node.identity.id, about, Arc::new(Silent))?;
    let shards = shards(&found);
    let merging = {
        let node = node.clone();
        async move {
            let (mut merges, mut splits) = (0, 0);
            for known in found {
                let name = &known.config.name;
                if !expunge || known.num_deleted() > 0 {
                    merges += node.ingest.force_merge(name).await?.len();
                }
                splits += node.metastore.refresh(name).await?.splits.len();
            }
            Ok(json!({ "acknowledged": true, "_shards": shards, "merges": merges, "splits": splits }))
        }
    };
    if !waits {
        return Ok(Json(json!({ "task": node.in_background(task, merging).await? })));
    }
    let merging = tokio::spawn(async move {
        let _task = task;
        merging.await
    });
    Ok(Json(merging.await.map_err(Error::internal)??))
}

pub(super) async fn force_merge_all(
    state: State<Node>,
    params: Query<Params>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    force_merge(state, Path("_all".into()), params, headers, body).await
}
