//! `_delete_by_query`, `_update_by_query` and `_reindex`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Result};
use ruskdb_metastore::Expand;
use serde_json::{Value, json};

use super::ApiResult;
use super::asked::{Asked, expand};
use super::tasks::opaque_id;
use crate::Node;
use crate::auth::MayCreate;
use crate::by_query::{self, Begun, Kind, Request};

async fn run(node: &Node, request: Request, headers: &HeaderMap) -> ApiResult<Response> {
    let kind = request.kind.clone();
    let response = match by_query::start(node, request, opaque_id(headers)).await? {
        Begun::InBackground(id) => return Ok(Json(json!({ "task": id })).into_response()),
        Begun::Awaited(running) => running.await.map_err(Error::internal)??,
    };
    let status = StatusCode::from_u16(response.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    Ok((status, Json(response.describe(Some(&kind)))).into_response())
}

fn read(kind: Kind, index: &str, asked: &Asked) -> Result<Request> {
    let expand = expand(&asked.params, Expand::DOCUMENTS)?;
    Request::read(kind, &asked.path, index, expand, &asked.params, asked.search()?)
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

/// `POST /_reindex`.
pub(super) async fn copy(
    State(node): State<Node>,
    MayCreate(may_create): MayCreate,
    headers: HeaderMap,
    asked: Asked,
) -> ApiResult<Response> {
    let body = if asked.body.is_empty() { Value::Null } else { asked.search()? };
    run(&node, Request::read_copy(&asked.path, &asked.params, body, may_create)?, &headers).await
}
