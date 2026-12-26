//! Index management endpoints.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Problem};
use ruskdb_metastore::names::aliases_of;
use ruskdb_metastore::{Access, Expand, Manifest};
use serde_json::{Map, Value, json};

use super::aliases::read_aliases;
use super::options::{Params, expand};
use super::settings::View;
use super::{ApiResult, json_body};
use crate::Node;
use crate::templates::Content;

/// `PUT /{index}` with `{"mappings": ..., "settings": ...}`.
pub(super) async fn create_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    let mut request = Content::default();
    for (key, value) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "mappings" => request.mappings = Some(value.clone()),
            "settings" => request.settings = Some(value.clone()),
            "aliases" => request.aliases = Some(read_aliases(value)?),
            other => {
                let reason = format!("unknown key [{other}] for create index");
                return Err(Error::from(Problem::bad("parse_exception", reason)).into());
            }
        }
    }
    let created = node.create_from(&index, &request, false).await?;
    let (index, usable) = (&created.config.name, created.config.unusable.is_none());
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": usable, "index": index })))
}

/// What `describe` says about each index that `expression` names, if
/// anything.
async fn for_each(
    node: &Node,
    expression: &str,
    params: &Params,
    describe: impl Fn(&Manifest) -> Result<Option<Value>, Error>,
) -> ApiResult {
    let expand = expand(params, Expand::INDEXES)?;
    let staleness = node.config.search.manifest_staleness;
    let mut out = Map::new();
    for manifest in node.metastore.find(expression, &expand, staleness).await? {
        manifest.check(Access::ReadMetadata)?;
        if let Some(described) = describe(&manifest)? {
            out.insert(manifest.config.name.clone(), described);
        }
    }
    Ok(Json(Value::Object(out)))
}

pub(super) async fn get_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let features: Vec<&str> = params.get("features").into_iter().flat_map(|names| names.split(',')).collect();
    let unknown: Vec<&str> = features
        .iter()
        .filter(|name| !matches!(**name, "aliases" | "mappings" | "settings"))
        .copied()
        .collect();
    if !unknown.is_empty() {
        return Err(Error::invalid(format!("Invalid features specified [{}]", unknown.join(","))).into());
    }
    let wants = |feature: &str| features.is_empty() || features.contains(&feature);
    let view = View::of(&params);
    let staleness = node.config.search.manifest_staleness;
    let (aliases, streams) = (node.metastore.aliases(staleness), node.metastore.streams(staleness));
    let (aliases, streams) = (aliases.await?, streams.await?);
    let describe = |manifest: &Manifest| {
        let mut out = json!({ "aliases": {}, "mappings": {}, "settings": {} });
        if wants("aliases") {
            out["aliases"] = json!(aliases_of(&aliases, manifest));
        }
        if wants("mappings") {
            out["mappings"] = json!(manifest.config.mapping);
        }
        if wants("settings") {
            let (settings, defaults) = view.show(manifest)?;
            out["settings"] = settings;
            if let Some(defaults) = defaults {
                out["defaults"] = defaults;
            }
        }
        if let Some((stream, _)) = streams.of(&manifest.config.name) {
            out["data_stream"] = stream.into();
        }
        Ok(Some(out))
    };
    for_each(&node, &index, &params, describe).await
}

/// `GET /{index}/_mapping`.
pub(super) async fn get_mapping(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let describe = |manifest: &Manifest| Ok(Some(json!({ "mappings": manifest.config.mapping })));
    for_each(&node, &index, &params, describe).await
}

/// `GET /_mapping`: of every index.
pub(super) async fn get_mapping_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    get_mapping(state, Path("_all".into()), params).await
}

/// `GET /{index}/_settings/{names}`: only some of them.
pub(super) async fn get_some_settings(
    State(node): State<Node>,
    Path((index, names)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    let view = View { only: Some(names.split(',').map(str::to_string).collect()), ..View::of(&params) };
    show_settings(&node, &index, &params, &view).await
}

pub(super) async fn get_some_settings_all(
    state: State<Node>,
    Path(names): Path<String>,
    params: Query<Params>,
) -> ApiResult {
    get_some_settings(state, Path(("_all".into(), names)), params).await
}

/// `GET /{index}/_settings`.
pub(super) async fn get_settings(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    show_settings(&node, &index, &params, &View::of(&params)).await
}

async fn show_settings(node: &Node, index: &str, params: &Params, view: &View) -> ApiResult {
    let is_empty = |value: &Value| value.as_object().is_some_and(Map::is_empty);
    let describe = |manifest: &Manifest| {
        let (settings, defaults) = view.show(manifest)?;
        if is_empty(&settings) && defaults.as_ref().is_none_or(is_empty) {
            return Ok(None);
        }
        let mut out = json!({ "settings": settings });
        if let Some(defaults) = defaults {
            out["defaults"] = defaults;
        }
        Ok(Some(out))
    };
    for_each(node, index, params, describe).await
}

/// `GET /_settings`: of every index.
pub(super) async fn get_settings_all(state: State<Node>, params: Query<Params>) -> ApiResult {
    get_settings(state, Path("_all".into()), params).await
}

/// `DELETE /{index}`: one or several, each by its own name.
pub(super) async fn delete_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    node.require_names(&index).await?;
    let exactly = Expand { allow_no_indices: true, ..Expand::EXACTLY };
    let targets = node.metastore.resolve(&index, &expand(&params, exactly)?, Duration::ZERO).await?;
    if targets.len() > 1 {
        // Because of a block or a snapshot all of them are refused, or none.
        let all: Vec<String> = targets.iter().map(|target| target.index.clone()).collect();
        node.check_deletable(&all).await?;
    }
    for target in targets {
        match node.delete_index(&target.index).await {
            Err(Error::NotFound(_)) if !target.named => {}
            result => result?,
        }
    }
    Ok(Json(json!({ "acknowledged": true })))
}
