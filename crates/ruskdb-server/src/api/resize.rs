//! `_clone`, `_shrink` and `_split`.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use ruskdb_common::{Error, Problem};
use ruskdb_metastore::names::date_name;
use ruskdb_metastore::now_ms;
use serde_json::{Value, json};

use super::aliases::read_aliases;
use super::{ApiResult, json_body};
use crate::Node;
use crate::resize::Resize;

type Names = Path<(String, String)>;

pub(super) async fn clone(state: State<Node>, names: Names, body: Bytes) -> ApiResult {
    make(state, Resize::Clone, names, &body).await
}

pub(super) async fn shrink(state: State<Node>, names: Names, body: Bytes) -> ApiResult {
    make(state, Resize::Shrink, names, &body).await
}

pub(super) async fn split(state: State<Node>, names: Names, body: Bytes) -> ApiResult {
    make(state, Resize::Split, names, &body).await
}

async fn make(
    State(node): State<Node>,
    how: Resize,
    Path((source, target)): Names,
    body: &Bytes,
) -> ApiResult {
    let body = json_body(body)?;
    let (mut settings, mut aliases) = (Value::Null, Default::default());
    for (key, value) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "settings" => settings = value.clone(),
            "aliases" => aliases = read_aliases(value)?,
            "max_primary_shard_size" => {
                let reason = format!("[{key}] is not supported: an index is one shard, however large it is");
                return Err(Error::invalid(reason).into());
            }
            other => {
                let reason = format!("[resize_request] unknown field [{other}]");
                return Err(Error::from(Problem::bad("x_content_parse_exception", reason)).into());
            }
        }
    }
    let target = date_name(&target, now_ms())?;
    let made = node.resize(how, &source, &target, &settings, aliases).await?;
    let usable = made.config.unusable.is_none();
    Ok(Json(json!({ "acknowledged": true, "shards_acknowledged": usable, "index": target })))
}
