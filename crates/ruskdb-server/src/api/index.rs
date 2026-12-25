//! Index management endpoints.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{CURRENT_FORMAT, Error, IndexConfig, Mapping, Problem};
use ruskdb_metastore::Manifest;
use serde_json::{Map, Value, json};

use super::{ApiResult, json_body, settings};
use crate::Node;

/// `PUT /{index}` with `{"mappings": ..., "settings": ...}`.
pub(super) async fn create_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    let mut config = IndexConfig { format: CURRENT_FORMAT, name: index.clone(), ..Default::default() };
    for (key, value) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "mappings" => config.mapping = Mapping::from_request(value)?,
            "settings" => settings::apply(&mut config, value)?,
            "aliases" if value.as_object().is_none_or(|aliases| aliases.is_empty()) => {}
            "aliases" => return Err(Error::invalid("[aliases] are not supported yet").into()),
            other => {
                let reason = format!("unknown key [{other}] for create index");
                return Err(Error::from(Problem::bad("parse_exception", reason)).into());
            }
        }
    }
    node.create_index(config).await?;
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": true, "index": index })))
}

/// What `describe` says about each index that `expression` names.
async fn for_each(node: &Node, expression: &str, describe: impl Fn(&Manifest) -> Value) -> ApiResult {
    let mut out = Map::new();
    for name in node.search.resolve(expression).await? {
        let manifest = match node.manifest(&name).await {
            // Deleted since the names were listed.
            Err(Error::NotFound(_)) if name != expression => continue,
            manifest => manifest?,
        };
        out.insert(name, describe(&manifest));
    }
    Ok(Json(Value::Object(out)))
}

pub(super) type Params = HashMap<String, String>;

/// Whether a parameter that is on or off is on. Naming it is enough.
pub(super) fn flag(params: &Params, name: &str) -> bool {
    params.get(name).is_some_and(|value| value != "false")
}

pub(super) async fn get_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let flat = flag(&params, "flat_settings");
    let describe = |manifest: &Manifest| {
        json!({
            "aliases": manifest.config.aliases,
            "mappings": manifest.config.mapping,
            "settings": settings::describe(manifest, flat),
        })
    };
    for_each(&node, &index, describe).await
}

/// `GET /{index}/_mapping`.
pub(super) async fn get_mapping(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    for_each(&node, &index, |manifest| json!({ "mappings": manifest.config.mapping })).await
}

/// `GET /_mapping`: of every index.
pub(super) async fn get_mapping_all(state: State<Node>) -> ApiResult {
    get_mapping(state, Path("_all".into())).await
}

/// `PUT /{index}/_mapping`: adds fields, and changes what may change.
pub(super) async fn put_mapping(
    State(node): State<Node>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    if body.is_null() {
        return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
    }
    let mapping = Mapping::from_request(&body)?;
    node.grow_mapping(&index, &mapping).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `GET /{index}/_settings`.
pub(super) async fn get_settings(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let flat = flag(&params, "flat_settings");
    for_each(&node, &index, |manifest| json!({ "settings": settings::describe(manifest, flat) })).await
}

/// `GET /_settings`: of every index.
pub(super) async fn get_settings_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    get_settings(state, Path("_all".into()), params).await
}

/// `_refresh` and `_flush`. There is nothing to do: what has been
/// acknowledged is in the bucket and found by searches. Other nodes find it
/// a moment later; this one is made to look now.
pub(super) async fn refresh(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    let mut found = 0;
    for name in node.search.resolve(&index).await? {
        match node.metastore.refresh(&name).await {
            Ok(_) => found += 1,
            Err(Error::NotFound(_)) if name != index => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Json(json!({ "_shards": { "total": found, "successful": found, "failed": 0 } })))
}

pub(super) async fn refresh_all(state: State<Node>) -> ApiResult {
    refresh(state, Path("_all".into())).await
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
        "uuid": manifest.uuid,
        "docs": { "count": manifest.num_docs(), "deleted": manifest.num_deleted() },
        "store": { "size_in_bytes": manifest.size_bytes() },
        "splits": { "count": manifest.splits.len(), "retired": manifest.retired.len() },
    })))
}

/// `GET /_cat/indices`. Always JSON; the text table format is not supported.
pub(super) async fn cat_indices(State(node): State<Node>) -> ApiResult {
    let mut rows = Vec::new();
    for name in node.metastore.list_indexes().await? {
        let manifest = match node.manifest(&name).await {
            Ok(manifest) => manifest,
            // An index can vanish between the listing and the read.
            Err(Error::NotFound(_)) => continue,
            Err(error) => {
                rows.push(json!({
                    "health": "red", "status": "open", "index": name, "uuid": null, "docs.count": null,
                    "docs.deleted": null, "store.size": null, "splits": null, "error": error.to_string(),
                }));
                continue;
            }
        };
        rows.push(json!({
            "health": "green",
            "status": "open",
            "index": name,
            "uuid": manifest.uuid,
            "docs.count": manifest.num_docs().to_string(),
            "docs.deleted": manifest.num_deleted().to_string(),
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
    // Seen through even if the caller stops waiting, or a merge that takes
    // longer than the client's patience would never get done.
    let merging = tokio::spawn({
        let (ingest, index) = (node.ingest.clone(), index.clone());
        async move { ingest.force_merge(&index).await }
    });
    let merges = merging.await.map_err(Error::internal)??;
    let manifest = node.metastore.refresh(&index).await?;
    Ok(Json(json!({
        "acknowledged": true,
        "merges": merges.len(),
        "splits": manifest.splits.len(),
    })))
}
