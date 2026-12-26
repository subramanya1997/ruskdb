//! What a client can ask about this server before it relies on it.

use axum::Json;
use axum::extract::Query;
use ruskdb_common::Error;
use serde_json::{Value, json};

use super::ApiResult;
use super::cluster::CLUSTER_NAME;
use super::options::Params;

/// What `/_capabilities` itself can be asked with.
const PARAMETERS: &[&str] = &["method", "path", "parameters", "capabilities", "error_trace"];

/// `GET /_features`: what keeps something of its own next to the indexes. Of
/// these only `synonyms` can be in a snapshot, see `snapshots`.
pub(super) async fn features() -> Json<Value> {
    Json(json!({ "features": [
        { "name": "synonyms", "description": "Keeps sets of synonyms" },
        { "name": "tasks", "description": "Keeps what came of tasks that nobody waited for" },
    ] }))
}

/// `GET /_capabilities`: whether a request with these parameters is known.
/// That is only told of this one. For all others the answer is that it cannot
/// be told, which clients take for a server that does not say.
pub(super) async fn capabilities(Query(params): Query<Params>) -> ApiResult {
    let given = |name: &str| params.get(name).map_or("", String::as_str);
    let names = |name: &str| given(name).split(',').map(str::trim).filter(|name| !name.is_empty());
    let method = params.get("method").map_or("GET", String::as_str);
    if !["GET", "POST", "PUT", "DELETE", "HEAD", "OPTIONS", "PATCH", "TRACE", "CONNECT"].contains(&method) {
        return Err(Error::invalid(format!("[{method}] is not a method")).into());
    }
    let is_this = method == "GET" && given("path").trim_matches('/') == "_capabilities";
    let supported = is_this.then(|| {
        names("parameters").all(|name| PARAMETERS.contains(&name)) && names("capabilities").next().is_none()
    });
    Ok(Json(json!({
        "_nodes": { "total": 1, "successful": 1, "failed": 0 },
        "cluster_name": CLUSTER_NAME,
        "supported": supported,
    })))
}
