//! Searches written as Mustache templates, which are filled in with the
//! parameters of a request.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_script::{Escape, ScriptError, Template};
use ruskdb_search::Params;
use ruskdb_search::request::failed;
use serde_json::{Value, json};

use super::ApiResult;
use super::asked::Asked;
use super::search::answer;
use crate::Node;

fn malformed(error: &ScriptError) -> Error {
    const CAUSES: &[&str] = &["mustache_exception", "illegal_argument_exception"];
    let mut problem = Problem::bad(error.kind, error.reason.clone());
    if error.kind == "script_exception" {
        problem = problem
            .with("script_stack", json!(error.script_stack))
            .with("script", error.script.clone())
            .with("lang", error.lang);
    }
    let kind = CAUSES.iter().find(|kind| **kind == error.cause.kind).unwrap_or(&"runtime_exception");
    let reason = error.cause.reason.clone().unwrap_or_else(|| error.reason.clone());
    problem.because(Problem::bad(kind, reason)).into()
}

/// Fills in a template: text, or JSON with text in it to be filled in.
pub(super) fn fill(source: &Value, params: Option<&Value>) -> Result<String> {
    let source = match source {
        Value::String(source) => source.clone(),
        Value::Object(_) => source.to_string(),
        _ => return Err(Error::invalid("the [source] of a template must be a string or an object")),
    };
    match params {
        None | Some(Value::Null | Value::Object(_)) => {}
        Some(_) => return Err(Error::invalid("[params] must be an object")),
    }
    let template = Template::compile(&source, Escape::Json).map_err(|error| malformed(&error))?;
    template.render(params.unwrap_or(&Value::Null)).map_err(|error| malformed(&error))
}

/// The JSON that a template has become.
pub(super) fn parse(filled: &str) -> Result<Value> {
    let not_an_object = || Problem::bad("parsing_exception", "a template must become an object").into();
    let eof = || {
        let last = filled.lines().next_back().unwrap_or_default();
        let place = format!("{}:{}", filled.lines().count().max(1), last.chars().count() + 1);
        Problem::bad("x_content_e_o_f_exception", format!("[{place}] Unexpected end of file")).into()
    };
    match serde_json::from_str(filled) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(not_an_object()),
        Err(_) if filled.trim().is_empty() => Err(not_an_object()),
        Err(error) if error.is_eof() => Err(eof()),
        Err(error) => {
            let reason = format!("the template does not become JSON: {error}");
            Err(Problem::bad("parsing_exception", reason).into())
        }
    }
}

/// A template as a request gives or names it.
pub(super) struct Templated {
    /// `None` if it is one that has been stored, by name.
    source: Option<Value>,
    id: Option<String>,
    params: Option<Value>,
    /// Options of the search that stand next to the template.
    options: Vec<(String, Value)>,
}

impl Templated {
    /// `id` is the template that is meant if the body has none.
    pub(super) fn from_json(body: &Value, id: Option<String>) -> Result<Self> {
        let body = body.as_object().ok_or_else(|| Error::invalid("the body must be an object"))?;
        let mut templated = Self { source: None, id, params: None, options: Vec::new() };
        for (name, value) in body.iter().filter(|(_, value)| !value.is_null()) {
            match name.as_str() {
                "source" => templated.source = Some(value.clone()),
                "id" => templated.id = Some(java_text(value)),
                "params" => templated.params = Some(value.clone()),
                "explain" | "profile" => templated.options.push((name.clone(), value.clone())),
                other => {
                    let reason = format!("[search_template] unknown field [{other}]");
                    return Err(Problem::bad("x_content_parse_exception", reason).into());
                }
            }
        }
        match (&templated.source, &templated.id) {
            (Some(Value::String(source)), _) if source.is_empty() => Err(failed(&["template is missing"])),
            (None, None) => Err(failed(&["template is missing", "template's script type is missing"])),
            _ => Ok(templated),
        }
    }

    /// The JSON that it becomes, which is an object.
    fn fill(&self) -> Result<(String, Value)> {
        let Some(source) = &self.source else {
            let reason = format!(
                "unable to find script [{}] in cluster state",
                self.id.as_deref().unwrap_or_default()
            );
            return Err(Problem::new(404, "resource_not_found_exception", reason).into());
        };
        let filled = fill(source, self.params.as_ref())?;
        let parsed = parse(&filled)?;
        Ok((filled, parsed))
    }

    /// The body of the search that it becomes.
    pub(super) fn search(self) -> Result<String> {
        let (filled, mut body) = self.fill()?;
        if self.options.is_empty() {
            return Ok(filled);
        }
        for (name, value) in self.options {
            body[name] = value;
        }
        Ok(body.to_string())
    }
}

fn body_of(asked: &Asked) -> Result<Value> {
    if asked.body.is_empty() {
        let reason = "request body or source parameter is required";
        return Err(Problem::bad("parse_exception", reason).into());
    }
    asked.json()
}

/// `POST /_render/template`: what a template becomes.
pub(super) async fn render(asked: Asked) -> ApiResult {
    rendered(&asked, None)
}

/// `POST /_render/template/{id}`.
pub(super) async fn render_named(Path(id): Path<String>, asked: Asked) -> ApiResult {
    rendered(&asked, Some(id))
}

fn rendered(asked: &Asked, named: Option<String>) -> ApiResult {
    asked.allow(&[&["source", "source_content_type"]])?;
    let (_, filled) = Templated::from_json(&body_of(asked)?, named)?.fill()?;
    Ok(Json(json!({ "template_output": filled })))
}

/// `POST /_search/template`: every index.
pub(super) async fn search_all(state: State<Node>, asked: Asked) -> ApiResult<Response> {
    search_filled(state, None, asked).await
}

/// `POST /{index}/_search/template`.
pub(super) async fn search(
    state: State<Node>,
    Path(index): Path<String>,
    asked: Asked,
) -> ApiResult<Response> {
    search_filled(state, Some(index), asked).await
}

async fn search_filled(state: State<Node>, named: Option<String>, mut asked: Asked) -> ApiResult<Response> {
    const OPTIONS: &[&str] = &[
        "ccs_minimize_roundtrips",
        "explain",
        "preference",
        "rest_total_hits_as_int",
        "routing",
        "scroll",
        "search_type",
        "source",
        "source_content_type",
        "typed_keys",
    ];
    asked.allow(&[Params::INDICES, OPTIONS])?;
    asked.body = Bytes::from(Templated::from_json(&body_of(&asked)?, None)?.search()?);
    answer(state, named, asked).await
}
