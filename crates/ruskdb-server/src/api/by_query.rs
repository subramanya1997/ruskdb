//! `_delete_by_query`, `_update_by_query` and `_reindex`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::Expand;
use serde_json::json;

use super::ApiResult;
use super::asked::{Asked, expand};
use crate::Node;
use crate::by_query::{self, Kind, Request};

/// What the client calls its request.
pub(super) fn opaque_id(headers: &HeaderMap) -> Option<String> {
    headers.get("x-opaque-id").and_then(|id| id.to_str().ok()).map(str::to_owned)
}

async fn run(node: &Node, request: Request, headers: &HeaderMap) -> ApiResult<Response> {
    let (kind, waits) = (request.kind.clone(), request.options.wait);
    let (id, running) = by_query::start(node, request, opaque_id(headers))?;
    if !waits {
        return Ok(Json(json!({ "task": id })).into_response());
    }
    // It goes on if the client does not wait that long.
    let response = running.await.map_err(Error::internal)??;
    let status = StatusCode::from_u16(response.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    Ok((status, Json(response.describe(Some(&kind)))).into_response())
}

fn read(kind: Kind, index: &str, asked: &Asked) -> Result<Request> {
    let expand = expand(&asked.params, Expand::DOCUMENTS)?;
    Request::read(kind, &asked.path, index, expand, &asked.params, asked.json()?)
}

/// `POST /{index}/_delete_by_query`.
pub(super) async fn delete(
    State(node): State<Node>,
    Path(index): Path<String>,
    headers: HeaderMap,
    asked: Asked,
) -> ApiResult<Response> {
    run(&node, read(Kind::Delete, &index, &asked)?, &headers).await
}

/// `POST /{index}/_update_by_query`.
pub(super) async fn update(
    State(node): State<Node>,
    Path(index): Path<String>,
    headers: HeaderMap,
    asked: Asked,
) -> ApiResult<Response> {
    run(&node, read(Kind::Update, &index, &asked)?, &headers).await
}
