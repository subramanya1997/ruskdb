//! `/_streams`: turning the streams for logs on and off.

use axum::Json;
use axum::extract::{Path, State};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::data_streams::done;
use crate::Node;
use crate::streams::LOGS;

/// `GET /_streams/status`.
pub(super) async fn status(State(node): State<Node>) -> ApiResult {
    let streams = node.log_streams().await?;
    let each = LOGS.iter().map(|name| (name.to_string(), json!({ "enabled": streams.is_enabled(name) })));
    Ok(Json(Value::Object(each.collect::<Map<String, Value>>())))
}

/// `POST /_streams/{name}/_enable`.
pub(super) async fn enable(State(node): State<Node>, Path(name): Path<String>) -> ApiResult {
    node.turn_log_stream(&name, true).await?;
    done()
}

/// `POST /_streams/{name}/_disable`.
pub(super) async fn disable(State(node): State<Node>, Path(name): Path<String>) -> ApiResult {
    node.turn_log_stream(&name, false).await?;
    done()
}
