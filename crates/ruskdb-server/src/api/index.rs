//! Index management endpoints.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use ruskdb_common::{Error, IndexConfig, Mapping};
use serde_json::{Value, json};

use super::{ApiResult, json_body};
use crate::Node;

/// `PUT /{index}` with `{"mappings": {"properties": ...}, "settings": {"timestamp_field": ..., "analysis": ...}}`.
pub(super) async fn create_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    let mapping: Mapping = match body.get("mappings") {
        Some(mappings) => serde_json::from_value(mappings.clone())
            .map_err(|e| Error::invalid(format!("invalid mappings: {e}")))?,
        None => Mapping::default(),
    };
    let timestamp_field = match body.pointer("/settings/timestamp_field") {
        None | Some(Value::Null) => None,
        Some(Value::String(field)) => Some(field.clone()),
        Some(other) => {
            return Err(
                Error::invalid(format!("settings.timestamp_field must be a string, got {other}")).into()
            );
        }
    };
    // Elasticsearch nests it under `index`; both places are accepted.
    let analysis =
        match body.pointer("/settings/analysis").or_else(|| body.pointer("/settings/index/analysis")) {
            None | Some(Value::Null) => Default::default(),
            Some(analysis) => serde_json::from_value(analysis.clone())
                .map_err(|e| Error::invalid(format!("invalid settings.analysis: {e}")))?,
        };
    let format = ruskdb_common::CURRENT_FORMAT;
    node.create_index(IndexConfig { name: index.clone(), mapping, timestamp_field, format, analysis })
        .await?;
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": true, "index": index })))
}

pub(super) async fn get_index(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    let manifest = node.manifest(&index).await?;
    Ok(Json(json!({
        index: {
            "mappings": manifest.config.mapping,
            "settings": {
                "timestamp_field": manifest.config.timestamp_field,
                "analysis": manifest.config.analysis,
            },
        }
    })))
}

pub(super) async fn delete_index(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    node.delete_index(&index).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

pub(super) async fn index_stats(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    let manifest = node.manifest(&index).await?;
    Ok(Json(json!({
        "index": index,
        "manifest_version": manifest.version,
        "docs": { "count": manifest.num_docs() },
        "store": { "size_in_bytes": manifest.size_bytes() },
        "splits": { "count": manifest.splits.len(), "retired": manifest.retired.len() },
    })))
}

/// `GET /_cat/indices`. Always JSON; the text table format is not supported.
pub(super) async fn cat_indices(State(node): State<Node>) -> ApiResult {
    let mut rows = Vec::new();
    for name in node.metastore.list_indexes().await? {
        // An index can vanish between the listing and the read.
        let Ok(manifest) = node.manifest(&name).await else { continue };
        rows.push(json!({
            "health": "green",
            "status": "open",
            "index": name,
            "docs.count": manifest.num_docs().to_string(),
            "store.size": manifest.size_bytes().to_string(),
            "splits": manifest.splits.len().to_string(),
        }));
    }
    Ok(Json(Value::Array(rows)))
}

/// Merges the index's splits into as few as possible, now. Fewer splits
/// means less work per search.
pub(super) async fn force_merge(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    node.manifest(&index).await?;
    let mut merges = node.ingest.compact(&index).await?;
    merges.extend(node.ingest.force_merge(&index).await?);
    let manifest = node.metastore.refresh(&index).await?;
    Ok(Json(json!({
        "acknowledged": true,
        "merges": merges.len(),
        "splits": manifest.splits.len(),
    })))
}
