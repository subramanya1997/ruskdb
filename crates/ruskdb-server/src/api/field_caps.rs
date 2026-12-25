//! Which fields there are and what can be done with them.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_search::request::failed;
use ruskdb_search::{FieldsAsked, Params};
use serde_json::Value;

use super::ApiResult;
use super::asked::Asked;
use super::bulk::token;
use crate::Node;

fn list(text: Option<&str>) -> Vec<String> {
    let names = text.unwrap_or_default().split(',');
    names.filter(|name| !name.is_empty()).map(str::to_string).collect()
}

fn fields_asked(asked: &Asked) -> Result<FieldsAsked> {
    let flag = |name: &str| asked.params.flag(name);
    let in_url = asked.params.get("fields").is_some();
    let mut fields = FieldsAsked {
        runtime_mappings: None,
        names: list(asked.params.text("fields")),
        filters: list(asked.params.text("filters")),
        types: list(asked.params.text("types")),
        only_filled: flag("include_empty_fields")? == Some(false),
        unmapped: flag("include_unmapped")? == Some(true),
        index_filter: None,
    };
    let wrong = |reason: String| -> Error {
        Problem::bad("x_content_parse_exception", format!("[1:2] [field_caps_request] {reason}")).into()
    };
    let mut in_body = false;
    match asked.json()? {
        Value::Null => {}
        Value::Object(body) => {
            for (key, value) in body {
                match (key.as_str(), value) {
                    ("fields", Value::Array(names)) => {
                        fields.names = names.iter().map(java_text).collect();
                        in_body = true;
                    }
                    ("fields", value @ (Value::String(_) | Value::Number(_))) => {
                        fields.names = vec![java_text(&value)];
                        in_body = true;
                    }
                    ("index_filter", filter @ Value::Object(_)) => fields.index_filter = Some(filter),
                    ("fields" | "index_filter", value) => {
                        return Err(wrong(format!(
                            "{key} doesn't support values of type: {}",
                            token(&value)
                        )));
                    }
                    ("runtime_mappings", Value::Object(runtime)) => {
                        fields.runtime_mappings = Some(Arc::new(runtime)).filter(|fields| !fields.is_empty());
                    }
                    (key, _) => return Err(wrong(format!("unknown field [{key}]"))),
                }
            }
        }
        other => return Err(wrong(format!("Expected START_OBJECT but was: {}", token(&other)))),
    }
    if in_url && in_body {
        return Err(Error::invalid(
            "can't specify a request body and [fields] request parameter, either specify a request body or the \
             [fields] request parameter",
        ));
    }
    if fields.names.is_empty() {
        return Err(match in_url || in_body {
            true => Error::invalid("specified fields can't be null or empty"),
            false => failed(&["no fields specified"]),
        });
    }
    Ok(fields)
}

/// `GET /_field_caps`: of every index.
pub(super) async fn of_all(state: State<Node>, asked: Asked) -> ApiResult {
    of(state, Path("_all".to_string()), asked).await
}

/// `GET /{index}/_field_caps`.
pub(super) async fn of(State(node): State<Node>, Path(index): Path<String>, asked: Asked) -> ApiResult {
    const OPTIONS: &[&str] = &[
        "fields",
        "filters",
        "include_empty_fields",
        "include_unmapped",
        "source",
        "source_content_type",
        "types",
    ];
    asked.allow(&[Params::INDICES, OPTIONS])?;
    let fields = fields_asked(&asked)?;
    Ok(Json(node.search.field_capabilities(asked.scope(&index)?, &fields).await?))
}
