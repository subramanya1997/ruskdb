//! Scrolls and points in time.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_search::request::{failed, invalid, time_value};
use ruskdb_search::{Params, SearchRequest, View};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::asked::Asked;
use crate::Node;
use crate::auth::Role;

/// Ids one request may close.
const MAX_IDS: usize = 1000;

/// The error for a key that a body cannot have, or not like this.
fn unknown(key: &str, value: &Value) -> Error {
    let kind = match value {
        Value::Object(_) => "START_OBJECT",
        Value::Array(_) => "START_ARRAY",
        Value::String(_) => "VALUE_STRING",
        Value::Number(_) => "VALUE_NUMBER",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Null => "VALUE_NULL",
    };
    Error::invalid(format!(
        "Unknown parameter [{key}] in request body or parameter is of the wrong type[{kind}] "
    ))
}

fn fields(body: &Value) -> Result<Map<String, Value>> {
    match body {
        Value::Null => Ok(Map::new()),
        Value::Object(fields) => Ok(fields.clone()),
        _ => Err(Error::invalid("Malformed content, must start with an object")),
    }
}

/// The ids in a body, one or many.
fn ids(key: &str, value: &Value) -> Result<Vec<String>> {
    let list = match value {
        Value::Array(list) => list.as_slice(),
        one => std::slice::from_ref(one),
    };
    list.iter().map(|id| id.as_str().map(str::to_owned).ok_or_else(|| unknown(key, id))).collect()
}

/// `GET /_search/scroll`: the next page. The id may be in the body, which
/// counts for more, or in the URL.
pub(super) async fn scroll(node: State<Node>, asked: Asked) -> ApiResult<Response> {
    next_page(node, asked, None).await
}

/// `GET /_search/scroll/{id}`.
pub(super) async fn scroll_by_path(
    node: State<Node>,
    Path(id): Path<String>,
    asked: Asked,
) -> ApiResult<Response> {
    next_page(node, asked, Some(id)).await
}

async fn next_page(State(node): State<Node>, asked: Asked, id: Option<String>) -> ApiResult<Response> {
    asked.allow(&[&["rest_total_hits_as_int", "scroll", "scroll_id", "source", "source_content_type"]])?;
    let mut id = id.or_else(|| asked.params.text("scroll_id").map(str::to_owned));
    let mut keep_alive = asked.params.get("scroll").map(str::to_owned);
    for (key, value) in &fields(&asked.json()?)? {
        match (key.as_str(), value) {
            ("scroll_id", Value::String(given)) => id = Some(given.clone()),
            ("scroll", Value::String(time)) => keep_alive = Some(time.clone()),
            _ => return Err(unknown(key, value).into()),
        }
    }
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return Err(failed(&["scrollId is missing"]).into());
    };
    let keep_alive = keep_alive.map(|time| time_value("scroll", &time)).transpose()?;
    let doing = node.searching_held(&id).await;
    let result = node.search.scroll(&id, keep_alive).await;
    doing.searched(result.is_ok(), true, &[]);
    let mut response = result?;
    response.total_as_int = asked.params.flag("rest_total_hits_as_int")? == Some(true);
    let body = serde_json::to_vec(&response.viewed(&View::default())).map_err(Error::internal)?;
    Ok(([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response())
}

/// `DELETE /_search/scroll`.
pub(super) async fn clear_scroll(node: State<Node>, role: Role, asked: Asked) -> ApiResult<Response> {
    clear(node, role, asked, None).await
}

/// `DELETE /_search/scroll/{ids}`.
pub(super) async fn clear_scroll_by_path(
    node: State<Node>,
    Path(id): Path<String>,
    role: Role,
    asked: Asked,
) -> ApiResult<Response> {
    clear(node, role, asked, Some(id)).await
}

async fn clear(
    State(node): State<Node>,
    role: Role,
    asked: Asked,
    id: Option<String>,
) -> ApiResult<Response> {
    asked.allow(&[&["scroll_id", "source", "source_content_type"]])?;
    let in_url = id.or_else(|| asked.params.text("scroll_id").map(str::to_owned)).unwrap_or_default();
    let mut found: Vec<String> = in_url.split(',').filter(|id| !id.is_empty()).map(str::to_owned).collect();
    let body = fields(&asked.json()?)?;
    if !body.is_empty() {
        found.clear();
    }
    for (key, value) in &body {
        match key.as_str() {
            "scroll_id" => found.extend(ids(key, value)?),
            _ => return Err(unknown(key, value).into()),
        }
    }
    if found.is_empty() {
        invalid(&["no scroll ids specified"])?;
    }
    if found.len() > MAX_IDS {
        return Err(Error::invalid(format!("at most {MAX_IDS} scrolls can be cleared at once")).into());
    }
    let all = found.iter().any(|id| id == "_all");
    // An id is known to whoever was given it. This is about everybody's.
    if all && role < Role::Admin {
        return Err(Error::Forbidden("ending all scrolls needs the Admin role".into()).into());
    }
    let ids: Vec<&str> = found.iter().map(String::as_str).filter(|id| *id != "_all").collect();
    let mut freed = node.search.close_scrolls(&ids).await?;
    if all {
        freed += node.search.close_every_scroll().await;
    }
    Ok(closed(true, freed))
}

fn closed(succeeded: bool, freed: usize) -> Response {
    let status = if freed > 0 { StatusCode::OK } else { StatusCode::NOT_FOUND };
    (status, Json(json!({ "succeeded": succeeded, "num_freed": freed }))).into_response()
}

/// `POST /_pit`, which needs an index.
pub(super) async fn open_without_index() -> ApiResult {
    Err(failed(&["[index] is not specified"]).into())
}

/// `POST /{index}/_pit`.
pub(super) async fn open(State(node): State<Node>, Path(index): Path<String>, asked: Asked) -> ApiResult {
    const OPTIONS: &[&str] = &[
        "allow_partial_search_results",
        "keep_alive",
        "max_concurrent_shard_requests",
        "preference",
        "project_routing",
        "routing",
    ];
    asked.allow(&[Params::INDICES, OPTIONS])?;
    let Some(keep_alive) = asked.params.get("keep_alive") else {
        return Err(failed(&["[keep_alive] is not specified"]).into());
    };
    let keep_alive = time_value("keep_alive", keep_alive)?;
    let mut filter = None;
    for (key, value) in fields(&asked.json()?)? {
        match key.as_str() {
            "index_filter" => filter = Some(value),
            _ => {
                let reason = format!("[1:2] [open_point_in_time_request] unknown field [{key}]");
                return Err(Error::from(Problem::bad("x_content_parse_exception", reason)).into());
            }
        }
    }
    let (id, indexes) =
        node.search.open_point_in_time(asked.scope(&index)?, keep_alive, filter.as_ref()).await?;
    let shards = json!({ "total": indexes, "successful": indexes, "skipped": 0, "failed": 0 });
    Ok(Json(json!({ "id": id, "_shards": shards })))
}

/// `DELETE /_pit`.
pub(super) async fn close(State(node): State<Node>, asked: Asked) -> ApiResult<Response> {
    asked.allow(&[&[]])?;
    if asked.body.is_empty() {
        let reason = "request body or source parameter is required";
        return Err(Error::from(Problem::bad("parse_exception", reason)).into());
    }
    let mut id = None;
    for (key, value) in &fields(&asked.json()?)? {
        match (key.as_str(), value) {
            ("id", Value::String(given)) => id = Some(given.clone()),
            _ => return Err(unknown(key, value).into()),
        }
    }
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return Err(Error::invalid("search context id is is not provided").into());
    };
    let freed = node.search.close_point_in_time(&id).await?;
    Ok(closed(freed > 0, freed))
}

/// Refuses what a search of a point in time cannot have: its indexes are
/// settled. `index` is what the request names.
pub(super) fn check_point_in_time(
    request: &SearchRequest,
    index: Option<&str>,
    params: &Params,
) -> Result<()> {
    invalid(&wrong_with_point_in_time(request, index, params))
}

/// The same as a list of what is wrong.
pub(super) fn wrong_with_point_in_time(
    request: &SearchRequest,
    index: Option<&str>,
    params: &Params,
) -> Vec<&'static str> {
    if request.point_in_time.is_none() {
        return Vec::new();
    }
    let mut wrong = Vec::new();
    if index.is_some() {
        wrong.push(
            "[indices] cannot be used with point in time. Do not specify any index with point in time.",
        );
    }
    if Params::INDICES.iter().any(|name| params.get(name).is_some()) {
        wrong.push("[indicesOptions] cannot be used with point in time");
    }
    if params.get("routing").is_some() {
        wrong.push("[routing] cannot be used with point in time");
    }
    if params.get("preference").is_some() {
        wrong.push("[preference] cannot be used with point in time");
    }
    wrong
}
