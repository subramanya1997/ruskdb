//! API key management and the suggest endpoint.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use ruskdb_common::Error;
use serde_json::{Value, json};

use super::{ApiResult, json_body};
use crate::Node;
use crate::auth::{KeyStore, Role};

fn store(node: &Node) -> Result<&KeyStore, Error> {
    node.auth.as_deref().ok_or_else(|| {
        Error::invalid("API keys are disabled: start the node with --admin-key (or RUSKDB_ADMIN_KEY)")
    })
}

pub(super) async fn list_keys(State(node): State<Node>) -> ApiResult {
    Ok(Json(json!({ "keys": store(&node)?.list().await? })))
}

/// `POST /_ruskdb/keys` with `{"name": "...", "role": "read" | "write" | "admin"}`.
pub(super) async fn create_key(State(node): State<Node>, body: Bytes) -> ApiResult {
    let body = json_body(&body)?;
    // A restriction that is not understood must not look as if it held.
    if let Some(other) =
        body.as_object().and_then(|o| o.keys().find(|k| !matches!(k.as_str(), "name" | "role")))
    {
        return Err(
            Error::invalid(format!("[{other}] is not supported: a key has a [name] and a [role]")).into()
        );
    }
    let name =
        body.get("name").and_then(Value::as_str).ok_or_else(|| Error::invalid("[name] is required"))?;
    let role: Role = match body.get("role") {
        None => Role::Read,
        Some(role) => serde_json::from_value(role.clone())
            .map_err(|_| Error::invalid("[role] must be read, write or admin"))?,
    };
    let (record, key) = store(&node)?.create(name, role).await?;
    // The only time the key itself is returned.
    Ok(Json(json!({ "key": key, "record": record })))
}

pub(super) async fn delete_key(State(node): State<Node>, Path(id): Path<String>) -> ApiResult {
    store(&node)?.delete(&id).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `GET /{index}/_disk_usage`: bytes per field and kind of data.
pub(super) async fn disk_usage(State(node): State<Node>, Path(index): Path<String>) -> ApiResult {
    Ok(Json(node.search.disk_usage(&index).await?))
}

/// `POST /{index}/_suggest` with `{"field": "...", "text": "...", "size": 5}`.
pub(super) async fn suggest(State(node): State<Node>, Path(index): Path<String>, body: Bytes) -> ApiResult {
    let body = json_body(&body)?;
    let field =
        body.get("field").and_then(Value::as_str).ok_or_else(|| Error::invalid("[field] is required"))?;
    let text =
        body.get("text").and_then(Value::as_str).ok_or_else(|| Error::invalid("[text] is required"))?;
    let size = match body.get("size") {
        None => 5,
        Some(size) => {
            size.as_u64().ok_or_else(|| Error::invalid("[size] must be a positive integer"))? as usize
        }
    };
    let response = node.search.suggest(&index, field, text, size).await?;
    Ok(Json(serde_json::to_value(response).map_err(Error::internal)?))
}
