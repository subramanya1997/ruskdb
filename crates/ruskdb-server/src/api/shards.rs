//! What the one shard of each index is made of, and where it came from.

use axum::Json;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Expand, Manifest};
use serde_json::{Map, Value, json};

use super::maintain::shards;
use super::options::{Params, expand, flag};
use super::stats::routing;
use super::{ApiResult, settings};
use crate::Node;
use crate::units::add_readable;

/// `GET /{index}/_segments`: the splits of indexes.
pub(super) async fn segments(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let expand = expand(&params, Expand::DOCUMENTS)?;
    let found = node.metastore.find(&index, &expand, node.config.search.manifest_staleness).await?;
    let mut indexes = Map::new();
    for manifest in &found {
        let splits: Map<String, Value> = manifest
            .splits
            .iter()
            .enumerate()
            .map(|(generation, split)| {
                let deleted = split.deletes.as_ref().map_or(0, |deletes| deletes.count);
                let described = json!({
                    "generation": generation,
                    "num_docs": split.num_docs,
                    "deleted_docs": deleted,
                    "size_in_bytes": split.size_bytes,
                    "committed": true,
                    "search": true,
                    "compound": true,
                    "attributes": {},
                });
                (split.id.clone(), described)
            })
            .collect();
        let shard = json!({
            "routing": routing(&node),
            "num_committed_segments": splits.len(),
            "num_search_segments": splits.len(),
            "segments": splits,
        });
        indexes.insert(manifest.config.name.clone(), json!({ "shards": { "0": [shard] } }));
    }
    let mut out = json!({ "_shards": shards(&found), "indices": indexes });
    if flag(&params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
}

pub(super) async fn segments_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    segments(state, Path("_all".into()), params).await
}

/// How the one shard of an index came to be here. It is there as soon as its
/// manifest can be read; nothing is copied to a node before it can answer.
fn recovered(node: &Node, manifest: &Manifest, detailed: bool, human: bool) -> Result<Value> {
    let who = &node.identity;
    let created = manifest.config.created_at_ms;
    let mut files = json!({ "total": 0, "reused": 0, "recovered": 0, "percent": "0.0%" });
    if detailed {
        files["details"] = json!([]);
    }
    let is_new = manifest.splits.is_empty() && !manifest.config.closed;
    let mut shard = json!({
        "id": 0,
        "type": if is_new { "EMPTY_STORE" } else { "EXISTING_STORE" },
        "stage": "DONE",
        "local_retries": 0,
        "primary": true,
        "start_time_in_millis": created,
        "stop_time_in_millis": created,
        "total_time_in_millis": 0,
        "source": {},
        "target": { "id": who.id, "host": who.host, "transport_address": who.address(), "ip": who.ip(),
            "name": who.name },
        "index": {
            "size": { "total_in_bytes": 0, "reused_in_bytes": 0, "recovered_in_bytes": 0, "percent": "0.0%" },
            "files": files,
            "total_time_in_millis": 0,
            "source_throttle_time_in_millis": 0,
            "target_throttle_time_in_millis": 0,
        },
        "translog": { "recovered": 0, "total": 0, "percent": "100.0%", "total_on_start": 0,
            "total_time_in_millis": 0 },
        "verify_index": { "check_index_time_in_millis": 0, "total_time_in_millis": 0 },
    });
    if human {
        // These are moments, not durations.
        shard["start_time"] = settings::date_text(created)?.into();
        shard["stop_time"] = shard["start_time"].clone();
        add_readable(&mut shard);
    }
    Ok(shard)
}

/// The shards of indexes as `recovered` describes them, unless only those are
/// wanted that are still on their way.
pub(super) async fn recoveries(node: &Node, index: &str, params: &Params) -> Result<Vec<(String, Value)>> {
    let expand = expand(params, Expand { closed: true, ..Expand::INDEXES })?;
    let found = node.metastore.find(index, &expand, node.config.search.manifest_staleness).await?;
    let (detailed, human) = (flag(params, "detailed"), flag(params, "human"));
    let wanted = found.iter().filter(|m| m.config.unusable.is_none() && !flag(params, "active_only"));
    wanted.map(|m| Ok((m.config.name.clone(), recovered(node, m, detailed, human)?))).collect()
}

/// `GET /{index}/_recovery`.
pub(super) async fn recovery(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let shards = recoveries(&node, &index, &params).await?.into_iter();
    Ok(Json(shards.map(|(name, shard)| (name, json!({ "shards": [shard] }))).collect::<Map<_, _>>().into()))
}

pub(super) async fn recovery_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    recovery(state, Path("_all".into()), params).await
}

/// `GET /{index}/_shard_stores`: where copies are kept, by default of shards
/// that lack some. None ever does.
pub(super) async fn shard_stores(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let expand = expand(&params, Expand::EVERYTHING)?;
    let found = node.metastore.find(&index, &expand, node.config.search.manifest_staleness).await?;
    let mut healthy = false;
    for status in params.get("status").map_or("yellow,red", String::as_str).split(',') {
        match status {
            "green" | "all" => healthy = true,
            "yellow" | "red" => {}
            _ => return Err(Error::invalid(format!("unknown cluster health status [{status}]")).into()),
        }
    }
    let who = &node.identity;
    let mut indexes = Map::new();
    for manifest in found.iter().filter(|_| healthy) {
        let store = json!({
            who.id.as_str(): { "name": who.name, "transport_address": who.address(), "attributes": {} },
            "allocation_id": manifest.uuid,
            "allocation": "primary",
        });
        let shard = json!({ "shards": { "0": { "stores": [store] } } });
        indexes.insert(manifest.config.name.clone(), shard);
    }
    Ok(Json(json!({ "indices": indexes })))
}

pub(super) async fn shard_stores_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    shard_stores(state, Path("_all".into()), params).await
}
