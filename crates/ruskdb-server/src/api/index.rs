//! Index management endpoints.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{CURRENT_FORMAT, Error, IndexConfig, Mapping, Problem};
use ruskdb_metastore::names::{aliases_of, date_name};
use ruskdb_metastore::{Access, Expand, Manifest, now_ms};
use serde_json::{Map, Value, json};

use super::aliases::read_aliases;
use super::options::{Params, expand, flag, refuse_patterns};
use super::{ApiResult, json_body, settings};
use crate::Node;

/// `PUT /{index}` with `{"mappings": ..., "settings": ...}`.
pub(super) async fn create_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    let index = date_name(&index, now_ms())?.into_owned();
    let mut config = IndexConfig { format: CURRENT_FORMAT, name: index.clone(), ..Default::default() };
    let mut aliases = BTreeMap::new();
    for (key, value) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "mappings" => config.mapping = Mapping::from_request(value)?,
            "settings" => settings::apply(&mut config, value)?,
            "aliases" => aliases = read_aliases(value)?,
            other => {
                let reason = format!("unknown key [{other}] for create index");
                return Err(Error::from(Problem::bad("parse_exception", reason)).into());
            }
        }
    }
    node.create_index_with(config, aliases).await?;
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": true, "index": index })))
}

/// What `describe` says about each index that `expression` names.
async fn for_each(
    node: &Node,
    expression: &str,
    params: &Params,
    describe: impl Fn(&Manifest) -> Value,
) -> ApiResult {
    let expand = expand(params, Expand::INDEXES)?;
    let staleness = node.config.search.manifest_staleness;
    let mut out = Map::new();
    for manifest in node.metastore.find(expression, &expand, staleness).await? {
        manifest.check(Access::ReadMetadata)?;
        out.insert(manifest.config.name.clone(), describe(&manifest));
    }
    Ok(Json(Value::Object(out)))
}

pub(super) async fn get_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let flat = flag(&params, "flat_settings");
    let aliases = node.metastore.aliases(node.config.search.manifest_staleness).await?;
    let describe = |manifest: &Manifest| {
        json!({
            "aliases": aliases_of(&aliases, manifest),
            "mappings": manifest.config.mapping,
            "settings": settings::describe(manifest, flat),
        })
    };
    for_each(&node, &index, &params, describe).await
}

/// `GET /{index}/_mapping`.
pub(super) async fn get_mapping(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    for_each(&node, &index, &params, |manifest| json!({ "mappings": manifest.config.mapping })).await
}

/// `GET /_mapping`: of every index.
pub(super) async fn get_mapping_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    get_mapping(state, Path("_all".into()), params).await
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
    for_each(&node, &index, &params, |manifest| json!({ "settings": settings::describe(manifest, flat) }))
        .await
}

/// `GET /_settings`: of every index.
pub(super) async fn get_settings_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    get_settings(state, Path("_all".into()), params).await
}

/// `_refresh` and `_flush`. There is nothing to do: what has been
/// acknowledged is in the bucket and found by searches. Other nodes find it
/// a moment later; this one is made to look now.
pub(super) async fn refresh(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let expand = expand(&params, Expand::DOCUMENTS)?;
    let found = node.metastore.find(&index, &expand, Duration::ZERO).await?.len();
    Ok(Json(json!({ "_shards": { "total": found, "successful": found, "failed": 0 } })))
}

pub(super) async fn refresh_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    refresh(state, Path("_all".into()), params).await
}

/// `DELETE /{index}`: one or several, each by its own name.
pub(super) async fn delete_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    refuse_patterns(&index)?;
    let exactly = Expand { allow_no_indices: true, ..Expand::EXACTLY };
    let targets = node.metastore.resolve(&index, &expand(&params, exactly)?, Duration::ZERO).await?;
    for target in targets {
        match node.delete_index(&target.index).await {
            Err(Error::NotFound(_)) if !target.named => {}
            result => result?,
        }
    }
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
