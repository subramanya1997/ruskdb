//! What the one shard of each index is made of, and where it came from.

use axum::Json;
use axum::extract::{Path, Query, State};
use ruskdb_common::Error;
use ruskdb_metastore::Expand;
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::maintain::shards;
use super::options::{Params, expand, flag};
use super::stats::routing;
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

/// `GET /{index}/_recovery`. A shard is there as soon as its manifest can be
/// read; nothing is copied to a node before it can answer.
pub(super) async fn recovery(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let expand = expand(&params, Expand::INDEXES)?;
    let found = node.metastore.find(&index, &expand, node.config.search.manifest_staleness).await?;
    if flag(&params, "active_only") {
        return Ok(Json(json!({})));
    }
    let who = &node.identity;
    let mut out = Map::new();
    for manifest in &found {
        let created = manifest.config.created_at_ms;
        let nothing = json!({ "total": 0, "reused": 0, "recovered": 0, "percent": "0.0%" });
        let mut files = nothing.clone();
        if flag(&params, "detailed") {
            files["details"] = json!([]);
        }
        let shard = json!({
            "id": 0,
            "type": if manifest.splits.is_empty() { "EMPTY_STORE" } else { "EXISTING_STORE" },
            "stage": "DONE",
            "primary": true,
            "start_time_in_millis": created,
            "stop_time_in_millis": created,
            "total_time_in_millis": 0,
            "source": {},
            "target": { "id": who.id, "host": who.host, "transport_address": who.http_address, "ip": who.ip(),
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
        out.insert(manifest.config.name.clone(), json!({ "shards": [shard] }));
    }
    let mut out = Value::Object(out);
    if flag(&params, "human") {
        add_readable(&mut out);
    }
    Ok(Json(out))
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
    let expand = expand(&params, Expand::INDEXES)?;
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
            who.id.as_str(): { "name": who.name, "transport_address": who.http_address, "attributes": {} },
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
