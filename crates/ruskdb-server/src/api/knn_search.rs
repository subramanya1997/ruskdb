//! `_knn_search`: how vectors were searched for before `_search` could. Only
//! clients of the version that still had it are answered.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::asked::Asked;
use super::search::answer;
use crate::Node;
use crate::warnings::warn;

/// What a body may have besides its `knn` section, and means the same in a
/// search.
const SHARED: &[&str] = &["_source", "docvalue_fields", "fields", "stored_fields"];

/// As in a search, where the message would be about a query that nobody sent.
const MAX_CANDIDATES: i64 = 10_000;

/// `POST /{index}/_knn_search`.
pub(super) async fn knn_search(
    state: State<Node>,
    Path(index): Path<String>,
    headers: HeaderMap,
    mut asked: Asked,
) -> ApiResult<Response> {
    if !is_of_version_8(&headers) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    warn("The kNN search API has been replaced by the `knn` option in the search API.".into());
    asked.allow(&[&["routing"]])?;
    let search = as_search(asked.search()?)?;
    asked.body = Bytes::from(serde_json::to_vec(&search).map_err(Error::internal)?);
    answer(state, Some(index), asked).await
}

fn is_of_version_8(headers: &HeaderMap) -> bool {
    [header::ACCEPT, header::CONTENT_TYPE]
        .iter()
        .flat_map(|name| headers.get_all(name))
        .any(|value| value.to_str().is_ok_and(|value| value.replace(' ', "").contains("compatible-with=8")))
}

/// All candidates are found, and as many returned as are asked for.
fn as_search(body: Value) -> Result<Value> {
    let missing = || Error::invalid("missing required [knn] section in search body");
    let mut body = match body {
        Value::Object(body) => body,
        _ => return Err(missing()),
    };
    let section = body.remove("knn").ok_or_else(missing)?;
    let filter = body.remove("filter");
    if let Some(name) = body.keys().find(|name| !SHARED.contains(&name.as_str())) {
        return Err(malformed(format!("[knn-search] unknown field [{name}]")));
    }
    let Value::Object(mut section) = section else {
        return Err(malformed("[knn-search] knn doesn't support values of this type".into()));
    };
    const NEEDED: [&str; 4] = ["field", "query_vector", "k", "num_candidates"];
    if let Some(name) = section.keys().find(|name| !NEEDED.contains(&name.as_str())) {
        return Err(malformed(format!("[knn] unknown field [{name}]")));
    }
    let lacking: Vec<&str> = NEEDED.into_iter().filter(|name| !section.contains_key(*name)).collect();
    if !lacking.is_empty() {
        return Err(Error::invalid(format!("Required [{}]", lacking.join(", "))));
    }
    let k = whole(&section, "k")?;
    if k < 1 {
        return Err(Error::invalid("[k] must be greater than 0"));
    }
    let candidates = whole(&section, "num_candidates")?;
    if candidates < k {
        return Err(Error::invalid("[num_candidates] cannot be less than [k]"));
    }
    if candidates > MAX_CANDIDATES {
        return Err(Error::invalid(format!("[num_candidates] cannot exceed [{MAX_CANDIDATES}]")));
    }
    section.insert("k".into(), candidates.into());
    section.extend(filter.map(|filter| ("filter".to_string(), filter)));
    body.insert("query".into(), json!({ "knn": section }));
    body.insert("size".into(), k.into());
    Ok(Value::Object(body))
}

fn whole(section: &Map<String, Value>, name: &str) -> Result<i64> {
    let number = match &section[name] {
        Value::String(text) => text.parse().ok(),
        value => value.as_i64(),
    };
    number.ok_or_else(|| malformed(format!("[knn] failed to parse field [{name}]")))
}

fn malformed(reason: String) -> Error {
    Problem::bad("x_content_parse_exception", reason).into()
}
