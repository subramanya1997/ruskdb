//! Searches written as Mustache templates, which are filled in with the
//! parameters of a request.

use std::borrow::Cow;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result, StoredScripts, java_text};
use ruskdb_script::{Escape, TEMPLATES, Template};
use ruskdb_search::Params;
use ruskdb_search::request::{failed, read};
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;

use super::asked::Asked;
use super::search::answer;
use super::{ApiResult, scripts, template_body};
use crate::Node;

/// Templates as they have been stored, for a request that calls these. What
/// another node has changed counts once this one asks again, which it does
/// as often as it asks for changed indexes, and for any name that it does
/// not know.
pub(super) async fn library(node: &Node, called: &[&str]) -> Result<Arc<StoredScripts>> {
    if called.is_empty() {
        return Ok(Arc::default());
    }
    let staleness = node.config.search.manifest_staleness;
    let known: Arc<StoredScripts> = node.metastore.registry().read(staleness).await?;
    match called.iter().all(|id| known.scripts.contains_key(*id)) {
        true => Ok(known),
        false => scripts::stored(node).await,
    }
}

/// Where a template is.
#[derive(Clone)]
pub(super) enum Place {
    /// Text, or JSON with text in it to be filled in.
    Here(Value),
    /// Among the stored ones, by this name.
    Stored(String),
}

impl Place {
    pub(super) fn called(&self) -> Option<&str> {
        match self {
            Self::Here(_) => None,
            Self::Stored(id) => Some(id),
        }
    }

    /// The template with these parameters in it.
    pub(super) fn fill(&self, library: &StoredScripts, params: Option<&Value>) -> Result<String> {
        let source = match self {
            Self::Here(Value::String(source)) => Cow::Borrowed(source.as_str()),
            Self::Here(source @ Value::Object(_)) => Cow::Owned(source.to_string()),
            Self::Here(_) => {
                return Err(Error::invalid("the [source] of a template must be a string or an object"));
            }
            Self::Stored(id) => match library.find(id)? {
                script if script.lang == TEMPLATES => Cow::Borrowed(script.source.as_str()),
                script => {
                    let lang = &script.lang;
                    return Err(Error::invalid(format!(
                        "script [{id}] is written in [{lang}], and only one in [{TEMPLATES}] is a template"
                    )));
                }
            },
        };
        match params {
            None | Some(Value::Null | Value::Object(_)) => {}
            Some(_) => return Err(Error::invalid("[params] must be an object")),
        }
        Ok(Template::compile(&source, Escape::Json)?.render(params.unwrap_or(&Value::Null))?)
    }
}

/// The JSON that a template has become.
pub(super) fn parse(filled: &str) -> Result<Value> {
    let not_an_object = || Problem::bad("parsing_exception", "a template must become an object").into();
    let eof = || {
        let last = filled.lines().next_back().unwrap_or_default();
        let place = format!("{}:{}", filled.lines().count().max(1), last.chars().count() + 1);
        Problem::bad("x_content_e_o_f_exception", format!("[{place}] Unexpected end of file")).into()
    };
    match read(filled.as_bytes()) {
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
    pub place: Place,
    params: Option<Value>,
    /// Options of the search that stand next to the template.
    options: Vec<(String, Value)>,
}

impl Templated {
    /// `named` is the template that the URL names, whatever the body says.
    pub(super) fn from_json(body: &Value, named: Option<String>) -> Result<Self> {
        let body = body.as_object().ok_or_else(|| Error::invalid("the body must be an object"))?;
        let (mut source, mut id, mut params, mut options) = (None, None, None, Vec::new());
        for (name, value) in body.iter().filter(|(_, value)| !value.is_null()) {
            match name.as_str() {
                "source" => source = Some(value.clone()),
                "id" => id = Some(java_text(value)),
                "params" => params = Some(value.clone()),
                "explain" | "profile" => options.push((name.clone(), value.clone())),
                other => {
                    let reason = format!("[search_template] unknown field [{other}]");
                    return Err(Problem::bad("x_content_parse_exception", reason).into());
                }
            }
        }
        let place = match (named, source, id) {
            (Some(id), ..) => Place::Stored(id),
            (None, Some(Value::String(source)), _) if source.is_empty() => {
                return Err(failed(&["template is missing"]));
            }
            (None, Some(source), _) => Place::Here(source),
            (None, None, Some(id)) => Place::Stored(id),
            (None, None, None) => {
                return Err(failed(&["template is missing", "template's script type is missing"]));
            }
        };
        Ok(Self { place, params, options })
    }

    /// The JSON that it becomes, which is an object.
    fn fill(&self, library: &StoredScripts) -> Result<(String, Value)> {
        let filled = self.place.fill(library, self.params.as_ref())?;
        let parsed = parse(&filled)?;
        Ok((filled, parsed))
    }

    /// The body of the search that it becomes.
    pub(super) fn search(self, library: &StoredScripts) -> Result<String> {
        let (filled, mut body) = self.fill(library)?;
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
    template_body(&asked.body)
}

/// `POST /_render/template`: what a template becomes.
pub(super) async fn render(State(node): State<Node>, asked: Asked) -> ApiResult<Response> {
    rendered(&node, &asked, None).await
}

/// `POST /_render/template/{id}`.
pub(super) async fn render_named(
    State(node): State<Node>,
    Path(id): Path<String>,
    asked: Asked,
) -> ApiResult<Response> {
    rendered(&node, &asked, Some(id)).await
}

#[derive(Serialize)]
struct Rendered {
    template_output: Box<RawValue>,
}

async fn rendered(node: &Node, asked: &Asked, named: Option<String>) -> ApiResult<Response> {
    asked.allow(&[&["source", "source_content_type"]])?;
    let template = Templated::from_json(&body_of(asked)?, named)?;
    let (filled, _) = template.fill(&*library(node, template.place.called().as_slice()).await?)?;
    // As it was written, in the same order.
    let template_output = RawValue::from_string(filled).map_err(Error::internal)?;
    Ok(Json(Rendered { template_output }).into_response())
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
    let template = Templated::from_json(&body_of(&asked)?, None)?;
    let library = library(&state, template.place.called().as_slice()).await?;
    asked.body = Bytes::from(template.search(&library)?);
    answer(state, named, asked).await
}
