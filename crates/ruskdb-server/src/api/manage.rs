//! Changing indexes: settings, mappings, blocks, open or closed.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Mapping, Problem};
use ruskdb_metastore::Expand;
use ruskdb_metastore::names::check_plain;
use serde_json::{Map, Value, json};

use super::conditions::validation_failed;
use super::options::{Params, expand, flag};
use super::settings::Update;
use super::{ApiResult, json_body};
use crate::Node;
use crate::manage::Block;
use crate::streams::Goal;
use crate::warnings::about_source_mode;

/// To change something there has to be something.
const CHANGED: Expand = Expand { allow_no_indices: false, ..Expand::INDEXES };
/// Patterns match indexes whether they are open or not.
const OPEN_OR_CLOSED: Expand = Expand { closed: true, ..Expand::INDEXES };
/// The indexes of data streams only by their own names.
const EACH: Expand = Expand { streams: false, ..OPEN_OR_CLOSED };

/// `PUT /{index}/_mapping`: adds fields, and changes what may change.
pub(super) async fn put_mapping(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    if body.is_null() {
        return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
    }
    check_plain(&index)?;
    let mapping = Mapping::from_request(&body)?;
    about_source_mode(&body);
    let expand = expand(&params, CHANGED)?;
    let index = match flag(&params, "write_index_only") {
        true => node.index_to_write(&index, Goal::default(), false).await?.index.into_owned(),
        false => index,
    };
    node.grow_mapping(&index, &expand, &mapping).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `PUT /{index}/_settings`.
pub(super) async fn put_settings(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let update = Update::from_request(&json_body(&body)?)?;
    let how = (flag(&params, "preserve_existing"), flag(&params, "reopen"));
    node.update_settings(&index, &expand(&params, CHANGED)?, &update, how).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `PUT /_settings`: of every index.
pub(super) async fn put_settings_all(state: State<Node>, params: Query<Params>, body: Bytes) -> ApiResult {
    put_settings(state, Path("_all".into()), params, body).await
}

/// Every copy that data has is there, whatever a request wants to wait for.
fn check_waiting(params: &Params) -> Result<(), Error> {
    match params.get("wait_for_active_shards").map(String::as_str) {
        Some("index-setting") => Err(Error::invalid(
            "The 'index-setting' value for parameter 'wait_for_active_shards' is the default behaviour and this \
             configuration value is not supported anymore. Please remove 'wait_for_active_shards=index-setting'",
        )),
        Some(count) if count != "all" && count.parse::<u32>().is_err() => {
            Err(Error::invalid(format!("cannot parse ActiveShardCount[{count}]")))
        }
        _ => Ok(()),
    }
}

pub(super) async fn close(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    check_waiting(&params)?;
    node.require_names(&index).await?;
    let closed = node.set_closed(&index, &expand(&params, EACH)?, true).await?;
    let any = !closed.is_empty();
    let closed: Map<String, Value> =
        closed.into_iter().map(|index| (index, json!({ "closed": true }))).collect();
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": any, "indices": closed })))
}

pub(super) async fn open(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    check_waiting(&params)?;
    node.require_names(&index).await?;
    let opened = node.set_closed(&index, &expand(&params, OPEN_OR_CLOSED)?, false).await?;
    let usable = opened.iter().all(|index| node.is_usable(index));
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": usable })))
}

fn read_block(name: &str) -> Result<Block, Error> {
    match name.to_lowercase().as_str() {
        "metadata" => Ok(Block::Metadata),
        "read" => Ok(Block::Read),
        "read_only" => Ok(Block::ReadOnly),
        "write" => Ok(Block::Write),
        "read_only_allow_delete" => {
            Err(validation_failed(&["read_only_allow_delete block is for internal use only".into()]))
        }
        _ => Err(Error::invalid(format!("No block found with name {name}"))),
    }
}

/// `PUT /{index}/_block/{block}`.
pub(super) async fn add_block(
    State(node): State<Node>,
    Path((index, block)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    let block = read_block(&block)?;
    node.require_names(&index).await?;
    let all = node.set_block(&index, &expand(&params, EACH)?, block, true).await?;
    let new: Vec<Value> = all
        .into_iter()
        .filter(|(_, changed)| *changed)
        .map(|(index, _)| json!({ "name": index, "blocked": true }))
        .collect();
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": !new.is_empty(), "indices": new })))
}

/// `DELETE /{index}/_block/{block}`.
pub(super) async fn remove_block(
    State(node): State<Node>,
    Path((index, block)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult {
    let block = read_block(&block)?;
    node.require_names(&index).await?;
    let all = node.set_block(&index, &expand(&params, EACH)?, block, false).await?;
    let all: Vec<Value> =
        all.into_iter().map(|(index, _)| json!({ "name": index, "unblocked": true })).collect();
    Ok(Json(json!({ "acknowledged": true, "indices": all })))
}
