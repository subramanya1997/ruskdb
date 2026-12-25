//! Stored scripts, and what there is to know about scripts.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result, ScriptSource, StoredScripts};
use ruskdb_ingest::{Action, DocInput, Scripted};
use ruskdb_script::{
    Asked, CONTENT_TYPE, Context, FOR_TEMPLATES, JSON_CONTENT, Lang, MAX_SOURCE, TEMPLATES, check_options,
    check_stored,
};
use ruskdb_search::Trial;
use serde::Serialize;
use serde_json::{Value, json};

use super::bulk::token;
use super::conditions::validation_failed;
use super::options::Params;
use super::tree::{self, Node as Tree};
use super::{ApiResult, json_body};
use crate::Node;

/// The scripts of the cluster as they are right now.
pub(super) async fn stored(node: &Node) -> Result<Arc<StoredScripts>> {
    node.metastore.registry().read(Duration::ZERO).await
}

/// Hands the scripts of the cluster to those updates that call one by its
/// name.
pub(super) async fn supply(node: &Node, inputs: impl Iterator<Item = &mut DocInput>) -> Result<()> {
    let script = |input| match input {
        &mut DocInput { action: Action::Update(ref mut update), .. } => update.script.as_mut(),
        _ => None,
    };
    let calling: Vec<&mut Scripted> =
        inputs.filter_map(script).filter(|update| update.script.is_stored()).collect();
    if calling.is_empty() {
        return Ok(());
    }
    let stored = stored(node).await?;
    calling.into_iter().for_each(|update| update.stored = stored.clone());
    Ok(())
}

fn check_id(id: &str) -> Result<()> {
    if id.contains('#') {
        return Err(validation_failed(&["id cannot contain '#' for stored script".into()]));
    }
    Ok(())
}

/// The line and the column of a place in a text.
fn place(text: &str, at: usize) -> (usize, usize) {
    let before = &text[..at];
    let line = before.matches('\n').count() + 1;
    (line, before.rsplit('\n').next().unwrap_or("").chars().count() + 1)
}

fn unexpected(text: &str, at: usize, reason: String) -> Error {
    let (line, column) = place(text, at);
    Problem::bad("parsing_exception", reason).with("line", line).with("col", column).into()
}

/// Reads the body of a request to store a script.
fn parse_stored(body: &[u8]) -> Result<ScriptSource> {
    let body = std::str::from_utf8(body).map_err(|_| Error::invalid("the script is not UTF-8"))?;
    let value = match json_body(body.as_bytes())? {
        Value::Null => return Err(Problem::bad("parse_exception", "request body is required").into()),
        value => value,
    };
    let start = body.len() - body.trim_start().len();
    if !value.is_object() {
        let reason = format!("unexpected token [{}], expected [{{]", token(&value));
        return Err(unexpected(body, start, reason));
    }
    // The first member has to be the script. Whatever follows is ignored.
    let members = match tree::parse(body) {
        Some(Tree::Object(members)) => members,
        _ => Vec::new(),
    };
    let Some((key, script)) = members.first() else {
        let end = start + 1 + body[start + 1..].find('}').unwrap_or(0);
        return Err(unexpected(body, end, "unexpected token [END_OBJECT, expected [script]".into()));
    };
    let key_at = body.find(key).unwrap_or(start);
    let name = tree::name(key);
    if name != "script" {
        return Err(unexpected(body, key_at, format!("unexpected field [{name}], expected [script]")));
    }
    let Tree::Object(members) = script else {
        let after = key_at + key.len();
        let at =
            body[after..].find(|c: char| c != ':' && !c.is_whitespace()).map_or(after, |more| after + more);
        let reason = format!("unexpected token [{}], expected [{{, <source>]", token(&value["script"]));
        return Err(unexpected(body, at, reason));
    };
    read_stored(members, &value["script"])
}

/// Reads a script from its members, given both as they were written and as
/// what they mean.
fn read_stored(members: &[(&str, Tree<'_>)], values: &Value) -> Result<ScriptSource> {
    let wrong_type = |name: &str| {
        let kind = token(&values[name]);
        let reason = format!("[stored script source] {name} doesn't support values of type: {kind}");
        Error::from(Problem::bad("x_content_parse_exception", reason))
    };
    let text = |name: &str| match &values[name] {
        Value::String(text) => Ok(Some(text.clone())),
        Value::Null if values.get(name).is_none() => Ok(None),
        _ => Err(wrong_type(name)),
    };
    let mut script = ScriptSource::default();
    match values.get("options") {
        None => {}
        Some(Value::Object(options)) => {
            let options = options.iter().map(|(name, value)| (name.clone(), ruskdb_common::java_text(value)));
            script.options = options.collect();
        }
        Some(_) => return Err(wrong_type("options")),
    }
    // A template may be written as the JSON it makes, whose order counts.
    let written = members.iter().rev().find(|(key, _)| tree::name(key) == "source");
    let source = match written {
        Some((_, object @ Tree::Object(_))) => {
            let mut source = String::new();
            object.compact(&mut source);
            script.options.insert(CONTENT_TYPE.into(), JSON_CONTENT.into());
            Some(source)
        }
        _ => text("source")?,
    };
    let missing = |what: &str| Error::invalid(format!("must specify {what} for stored script"));
    script.lang = text("lang")?.ok_or_else(|| missing("lang"))?;
    script.source = source.ok_or_else(|| missing("source"))?;
    if script.source.is_empty() {
        return Err(Error::invalid("source cannot be empty"));
    }
    check_options(&script)?;
    Ok(script)
}

async fn store(node: &Node, id: String, context: Option<String>, body: &[u8]) -> ApiResult {
    check_id(&id)?;
    let script = parse_stored(body)?;
    if Lang::named(&script.lang).is_none() && script.lang != TEMPLATES {
        let reason = format!("unable to put stored script with unsupported lang [{}]", script.lang);
        return Err(Error::invalid(reason).into());
    }
    if script.source.len() > MAX_SOURCE {
        let reason = format!(
            "exceeded max allowed stored script size in bytes [{MAX_SOURCE}] with size [{}] for script [{id}]",
            script.source.len()
        );
        return Err(Error::invalid(reason).into());
    }
    if let Some(context) = context {
        let (id, script) = (id.clone(), script.clone());
        let check = move || check_stored(&id, &script, &context).map_err(Error::from);
        tokio::task::spawn_blocking(check).await.map_err(Error::internal)??;
    }
    let add = |all: &mut StoredScripts| {
        all.scripts.insert(id.clone(), script.clone());
        Ok(())
    };
    node.metastore.registry().update(add).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `PUT /_scripts/{id}`. With a `context` the script is compiled for that
/// first; without, what is wrong with it shows when it is used.
pub(super) async fn put(
    State(node): State<Node>,
    Path(id): Path<String>,
    Query(mut params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    store(&node, id, params.remove("context"), &body).await
}

/// `PUT /_scripts/{id}/{context}`.
pub(super) async fn put_for(
    State(node): State<Node>,
    Path((id, context)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult {
    store(&node, id, Some(context), &body).await
}

/// `GET /_scripts/{id}`.
pub(super) async fn get(State(node): State<Node>, Path(id): Path<String>) -> ApiResult<Response> {
    #[derive(Serialize)]
    struct Found<'a> {
        #[serde(rename = "_id")]
        id: &'a str,
        found: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        script: Option<&'a ScriptSource>,
    }
    check_id(&id)?;
    let stored = stored(&node).await?;
    let script = stored.scripts.get(&id);
    let status = if script.is_some() { StatusCode::OK } else { StatusCode::NOT_FOUND };
    Ok((status, Json(Found { id: &id, found: script.is_some(), script })).into_response())
}

/// `DELETE /_scripts/{id}`.
pub(super) async fn delete(State(node): State<Node>, Path(id): Path<String>) -> ApiResult {
    check_id(&id)?;
    let remove = |all: &mut StoredScripts| match all.scripts.remove(&id) {
        Some(_) => Ok(()),
        None => {
            let reason = format!("stored script [{id}] does not exist and cannot be deleted");
            Err(Problem::new(404, "resource_not_found_exception", reason).into())
        }
    };
    node.metastore.registry().update(remove).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// Every context with the methods its scripts have, in lines like
/// `name: type method(type name, …); …`. The first method runs the script,
/// the others stand for its variables.
const CONTEXTS: &str = include_str!("script_contexts.txt");

/// `GET /_script_context`.
pub(super) async fn contexts() -> Json<Value> {
    // `type name`
    let pair = |text: &str| text.rsplit_once(' ').map(|(kind, name)| (kind.to_string(), name.to_string()));
    let method = |text: &str| {
        let (head, params) = text.trim_end_matches(')').split_once('(')?;
        let (kind, name) = pair(head)?;
        let params = params.split(", ").filter_map(pair);
        let params: Vec<Value> = params.map(|(kind, name)| json!({ "type": kind, "name": name })).collect();
        Some(json!({ "name": name, "return_type": kind, "params": params }))
    };
    let context = |line: &str| {
        let (name, methods) = line.split_once(": ")?;
        let methods: Vec<Value> = methods.split("; ").filter_map(method).collect();
        Some(json!({ "name": name, "methods": methods }))
    };
    Json(json!({ "contexts": CONTEXTS.lines().filter_map(context).collect::<Vec<_>>() }))
}

/// `GET /_script_language`.
pub(super) async fn languages() -> Json<Value> {
    let language = |name: &str, mut contexts: Vec<&str>| {
        contexts.sort_unstable();
        json!({ "language": name, "contexts": contexts })
    };
    let engine = |lang: Lang| language(lang.name(), lang.contexts().map(Context::name).collect());
    Json(json!({
        "types_allowed": ["inline", "stored"],
        "language_contexts": [
            engine(Lang::Expression),
            language(TEMPLATES, FOR_TEMPLATES.to_vec()),
            engine(Lang::Painless),
        ],
    }))
}

/// What a script may be tried out for.
const TO_TRY: [Context; 11] = [
    Context::PainlessTest,
    Context::Filter,
    Context::Score,
    Context::BooleanField,
    Context::DateField,
    Context::DoubleField,
    Context::GeoPointField,
    Context::IpField,
    Context::KeywordField,
    Context::LongField,
    Context::CompositeField,
];

/// What a script is tried out on.
#[derive(Default)]
struct Setup {
    index: Option<String>,
    document: Option<Value>,
    query: Option<Value>,
}

impl Setup {
    fn read(body: &Value) -> Result<Self, Problem> {
        const PARSER: &str = "execute_script_context";
        let refuse = |reason: String| Err(Problem::bad("x_content_parse_exception", reason));
        let mut setup = Self::default();
        for (name, value) in body.as_object().into_iter().flatten() {
            match (name.as_str(), value) {
                ("index", Value::String(index)) => setup.index = Some(index.clone()),
                ("document", Value::Object(_)) => setup.document = Some(value.clone()),
                ("query", Value::Object(_)) => setup.query = Some(value.clone()),
                ("index" | "document" | "query", _) => {
                    let kind = token(value);
                    return refuse(format!("[{PARSER}] {name} doesn't support values of type: {kind}"));
                }
                _ => return refuse(format!("[{PARSER}] unknown field [{name}]")),
            }
        }
        Ok(setup)
    }
}

/// `POST /_scripts/painless/_execute`: tries a script out.
pub(super) async fn execute(State(node): State<Node>, body: Bytes) -> ApiResult {
    const PARSER: &str = "painless_execute_request";
    let refuse = |reason: String| Error::from(Problem::bad("x_content_parse_exception", reason));
    let body = json_body(&body)?;
    let (mut script, mut context) = (None, Context::PainlessTest.name().to_string());
    let mut setup = None;
    for (name, value) in body.as_object().into_iter().flatten() {
        match name.as_str() {
            // Here it has to be an object.
            "script" if value.is_object() => {
                script = Some(Asked::read_field(PARSER, name, value).map_err(Error::from)?);
            }
            "context" if value.is_string() => context = ruskdb_common::java_text(value),
            "context_setup" if value.is_object() => {
                let failed = format!("[{PARSER}] failed to parse field [{name}]");
                let read = Setup::read(value);
                setup = Some(read.map_err(|why| {
                    Error::from(Problem::bad("x_content_parse_exception", failed).because(why))
                })?);
            }
            "script" | "context" | "context_setup" => {
                let kind = token(value);
                return Err(
                    refuse(format!("[{PARSER}] {name} doesn't support values of type: {kind}")).into()
                );
            }
            _ => return Err(refuse(format!("[{PARSER}] unknown field [{name}]")).into()),
        }
    }
    let script = script.ok_or_else(|| Error::invalid("Required [script]"))?;
    if script.is_stored() {
        return Err(validation_failed(&["only inline scripts are supported".into()]).into());
    }
    let Some(context) = TO_TRY.into_iter().find(|known| known.name() == context) else {
        let unknown = Problem::bad(
            "unsupported_operation_exception",
            format!("unsupported script context name [{context}]"),
        );
        let failed = format!("Failed to build [{PARSER}] after last required field arrived");
        return Err(Error::from(Problem::bad("x_content_parse_exception", failed).because(unknown)).into());
    };
    let staleness = node.config.search.manifest_staleness;
    if context != Context::PainlessTest {
        let missing =
            |what: &str| validation_failed(&[format!("{what} is a required parameter for current context")]);
        let setup = setup.ok_or_else(|| missing("context_setup"))?;
        let index = setup.index.ok_or_else(|| missing("index"))?;
        let document = setup.document.ok_or_else(|| missing("document"))?;
        let index = node.metastore.index_to_read(&index, staleness).await?;
        let trial = Trial { script, context, document, query: setup.query };
        return Ok(Json(
            json!({ "result": node.search.try_script(&index, trial, &node.config.ingest.data_dir).await? }),
        ));
    }
    if let Some(index) = setup.and_then(|setup| setup.index) {
        // It makes no difference, but has to be there.
        let index = node.metastore.index_to_read(&index, staleness).await?;
        node.metastore.manifest(&index, staleness).await?;
    }
    let run = move || -> Result<Value> {
        let compiled = script.compile(&StoredScripts::default(), Context::PainlessTest)?;
        let result = compiled.env(&script.params).run_text()?;
        Ok(json!({ "result": result.as_deref().unwrap_or("null") }))
    };
    Ok(Json(tokio::task::spawn_blocking(run).await.map_err(Error::internal)??))
}
