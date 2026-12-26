//! Template endpoints.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Mapping, Problem, Result};
use ruskdb_metastore::Own;
use ruskdb_metastore::names::matches;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::aliases::read_template_aliases;
use super::bulk::token;
use super::lifecycle::{self, LIFECYCLE};
use super::options::{Params, flag};
use super::stream_options::IN_TEMPLATE;
use super::{ApiResult, json_body, settings};
use crate::Node;
use crate::streams::{content_of, prepare};
use crate::templates::{
    ComponentTemplate, Content, IndexTemplate, LegacyTemplate, StreamTemplate, Templates, failed_validation,
    invalid_template, problem,
};
use crate::warnings::{about_source_mode, warn};

/// Reads the members of an object, saying which one is wrong.
struct Reader<'a> {
    what: &'static str,
    key: &'a str,
    value: &'a Value,
}

impl Reader<'_> {
    fn refuse(&self, why: impl std::fmt::Display) -> Error {
        let (what, key) = (self.what, self.key);
        let cause = Problem::bad("illegal_argument_exception", why.to_string());
        let reason = format!("[{what}] failed to parse field [{key}]");
        Problem::bad("x_content_parse_exception", reason).because(cause).into()
    }

    fn unknown(&self, known: &[&str]) -> Error {
        let hint = known.iter().find(|name| name.starts_with(self.key));
        let hint = hint.map(|name| format!(" did you mean [{name}]?")).unwrap_or_default();
        let reason = format!("[{}] unknown field [{}]{hint}", self.what, self.key);
        Problem::bad("x_content_parse_exception", reason).into()
    }

    fn integer(&self) -> Result<i64> {
        let number = match self.value {
            Value::String(text) => text.parse().ok(),
            Value::Number(number) => number.as_i64(),
            _ => None,
        };
        number.ok_or_else(|| self.refuse(format!("For input string: {}", self.value)))
    }

    fn boolean(&self) -> Result<bool> {
        match self.value {
            Value::Bool(value) => Ok(*value),
            Value::String(text) if text == "true" || text == "false" => Ok(text == "true"),
            value => Err(self.refuse(format!("{value} is neither true nor false"))),
        }
    }

    fn object(&self) -> Result<Value> {
        match self.value {
            Value::Object(_) => Ok(self.value.clone()),
            value => Err(self.refuse(format!("{value} is not an object"))),
        }
    }

    /// Names; a single one need not be in a list.
    fn names(&self) -> Result<Vec<String>> {
        let name = |value: &Value| match value {
            Value::String(text) => Ok(text.clone()),
            Value::Number(number) => Ok(number.to_string()),
            value => Err(self.refuse(format!("{value} is not a name"))),
        };
        match self.value {
            Value::Array(names) => names.iter().map(name).collect(),
            single => Ok(vec![name(single)?]),
        }
    }
}

fn required(name: &str) -> Error {
    Error::invalid(format!("Required [{name}]"))
}

fn body_of(body: &[u8]) -> Result<Map<String, Value>> {
    match json_body(body)? {
        Value::Object(body) => Ok(body),
        Value::Null => Err(Problem::bad("parse_exception", "request body is required").into()),
        _ => Err(Problem::bad("parse_exception", "the body of a template must be an object").into()),
    }
}

/// Whether what is read is all that a template says, or goes with what its
/// component templates say. Then the mappings are looked at together.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Whole,
    OneOf,
}

/// `settings`, `mappings` and `aliases`. `None` if it is none of them.
fn read_part(content: &mut Content, key: &str, value: &Value, part: Part) -> Option<Result<()>> {
    let checked = || match value {
        Value::Object(_) if part == Part::OneOf => Ok(()),
        value => Mapping::from_request(value).map(drop),
    };
    let read = match key {
        "settings" => settings::tidy(value).map(|settings| content.settings = Some(settings)),
        "mappings" => checked().map(|()| {
            let unwrapped = match value.get("_doc") {
                Some(inner) if inner.is_object() => inner,
                _ => value,
            };
            about_source_mode(value);
            content.mappings = Some(unwrapped.clone());
        }),
        "aliases" => read_template_aliases(value).map(|aliases| content.aliases = Some(aliases)),
        _ => return None,
    };
    Some(read)
}

fn read_content(value: &Value, part: Part) -> Result<Content> {
    let mut content = Content::default();
    for (key, value) in value.as_object().into_iter().flatten() {
        match read_part(&mut content, key, value, part) {
            Some(read) => read?,
            None if key == "data_stream_options" => {
                content.data_stream_options = Some(read_stream_options(value)?);
            }
            None if key == LIFECYCLE => {
                content.lifecycle = Some(lifecycle::IN_TEMPLATE.read_field("template", key, value)?);
            }
            None => {
                let known = &["settings", "mappings", "aliases", "data_stream_options", LIFECYCLE];
                let unknown = Reader { what: "template", key, value }.unknown(known);
                let reason = "failed to parse field [template]";
                return Err(match unknown {
                    Error::Problem(cause) => {
                        Problem::bad("x_content_parse_exception", reason).because(*cause).into()
                    }
                    other => other,
                });
            }
        }
    }
    Ok(content)
}

fn read_stream_options(value: &Value) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    if !value.is_object() {
        let found = token(value);
        let reason = format!("[template] data_stream_options doesn't support values of type: {found}");
        return Err(Problem::bad("x_content_parse_exception", reason).into());
    }
    IN_TEMPLATE.read(value).map_err(|error| match error {
        Error::Problem(cause) if cause.kind == "x_content_parse_exception" => {
            let reason = "[template] failed to parse field [data_stream_options]";
            Problem::bad("x_content_parse_exception", reason).because(*cause).into()
        }
        error => error,
    })
}

fn managed(key: &str) -> Error {
    let reason = format!("Provided a template property which is managed by the system: {key}");
    Problem::bad("action_request_validation_exception", failed_validation(&[reason])).into()
}

pub(super) fn read_index_template(name: &str, body: &Map<String, Value>) -> Result<IndexTemplate> {
    let mut template = IndexTemplate::default();
    let mut patterns = None;
    for (key, value) in body {
        let read = Reader { what: "index_template", key, value };
        match key.as_str() {
            "index_patterns" => patterns = Some(read.names()?),
            "template" => template.template = Some(read_content(&read.object()?, Part::OneOf)?),
            "composed_of" => template.composed_of = read.names()?,
            "priority" => {
                let priority = u64::try_from(read.integer()?).map_err(|_| {
                    let reason = failed_validation(&["index template priority must be >= 0".into()]);
                    Error::from(Problem::bad("action_request_validation_exception", reason))
                })?;
                template.priority = Some(priority);
            }
            "version" => template.version = Some(read.integer()?),
            "_meta" => template.meta = Some(read.object()?),
            "allow_auto_create" => template.allow_auto_create = Some(read.boolean()?),
            "ignore_missing_component_templates" => {
                template.ignore_missing_component_templates = Some(read.names()?);
            }
            "deprecated" => template.deprecated = Some(read.boolean()?),
            "registry_installed" => {
                let reason = "[registry_installed] is a system-managed field and cannot be set by a user";
                return Err(Error::invalid(reason));
            }
            "data_stream" => template.data_stream = Some(read_stream_template(value)?),
            "created_date_millis" | "modified_date_millis" => {
                let property = key.trim_end_matches("_millis");
                let why = format!("provided a template property which is managed by the system: {property}");
                return Err(invalid_template(name, why));
            }
            _ => return Err(read.unknown(&["created_date_millis", "modified_date_millis"])),
        }
    }
    template.index_patterns = patterns.ok_or_else(|| required("index_patterns"))?;
    if template.index_patterns.is_empty() {
        return Err(Error::invalid("There must be at least one pattern, zero given"));
    }
    Ok(template)
}

fn read_stream_template(value: &Value) -> Result<StreamTemplate> {
    let Value::Object(options) = value else {
        let reason = format!("[index_template] data_stream doesn't support values of type: {}", token(value));
        return Err(Problem::bad("x_content_parse_exception", reason).into());
    };
    let mut template = StreamTemplate::default();
    let mut read = |(key, value): (&String, &Value)| {
        let read = Reader { what: "data_stream_template", key, value };
        match key.as_str() {
            "hidden" => template.hidden = read.boolean()?,
            "allow_custom_routing" => template.allow_custom_routing = read.boolean()?,
            // From before there were `data_stream_options` in templates.
            // Elasticsearch drops it, too.
            "failure_store" => drop(read.boolean()?),
            _ => return Err(read.unknown(&[])),
        }
        Ok(())
    };
    options.iter().try_for_each(&mut read).map_err(|cause| {
        let reason = "[index_template] failed to parse field [data_stream]";
        Problem::bad("x_content_parse_exception", reason).because(problem(cause))
    })?;
    Ok(template)
}

pub(super) fn read_component(body: &Map<String, Value>) -> Result<ComponentTemplate> {
    let mut template = ComponentTemplate::default();
    let mut content = None;
    for (key, value) in body {
        let read = Reader { what: "component_template", key, value };
        match key.as_str() {
            "template" => content = Some(read_content(&read.object()?, Part::Whole)?),
            "version" => template.version = Some(read.integer()?),
            "_meta" => template.meta = Some(read.object()?),
            "deprecated" => template.deprecated = Some(read.boolean()?),
            "created_date_millis" | "modified_date_millis" => return Err(managed(key)),
            _ => return Err(read.unknown(&["created_date_millis", "modified_date_millis"])),
        }
    }
    template.template = content.ok_or_else(|| required("template"))?;
    Ok(template)
}

fn read_legacy(body: &Map<String, Value>) -> Result<LegacyTemplate> {
    let mut template = LegacyTemplate::default();
    for (key, value) in body {
        let read = Reader { what: "template", key, value };
        match key.as_str() {
            "index_patterns" => template.index_patterns = read.names()?,
            "order" => template.order = read.integer()?,
            "version" => template.version = Some(read.integer()?),
            "mappings" if value.get("_doc").is_some_and(Value::is_object) => {
                return Err(Error::invalid("The mapping definition cannot be nested under a type [_doc]."));
            }
            key => read_part(&mut template.content, key, value, Part::Whole).ok_or_else(|| {
                let reason = format!("unknown key [{key}] in the template ");
                Error::from(Problem::bad("parse_exception", reason))
            })??,
        }
    }
    if template.index_patterns.is_empty() {
        let reason = failed_validation(&["index patterns are missing".into()]);
        return Err(Problem::bad("action_request_validation_exception", reason).into());
    }
    Ok(template)
}

fn acknowledged() -> ApiResult {
    Ok(Json(json!({ "acknowledged": true })))
}

/// How to write templates down.
struct Style {
    flat: bool,
    human: bool,
    defaults: bool,
}

impl Style {
    fn of(params: &Params) -> Self {
        Self {
            flat: flag(params, "flat_settings"),
            human: flag(params, "human"),
            defaults: flag(params, "include_defaults"),
        }
    }

    fn write(&self, template: &impl Serialize) -> Result<Value> {
        let mut out = serde_json::to_value(template).map_err(Error::internal)?;
        let inner = if out.get("template").is_some() { &mut out["template"] } else { &mut out };
        if self.flat
            && let Some(settings) = inner.get_mut("settings")
        {
            *settings = settings::by_full_name(settings);
        }
        if self.defaults
            && let Some(lifecycle) = inner.get_mut(LIFECYCLE)
        {
            lifecycle::add_defaults(lifecycle)?;
        }
        if self.human {
            for name in ["created_date", "modified_date"] {
                if let Some(millis) = out[format!("{name}_millis")].as_u64() {
                    out[name] = settings::date_text(millis)?.into();
                }
            }
        }
        Ok(out)
    }
}

/// Every node answers from the registry, and always has.
fn about_local(params: &Params) {
    if params.contains_key("local") {
        let text = "the [?local] query parameter to this API has no effect, is now deprecated, and will be \
                    removed in a future version";
        warn(text.into());
    }
}

/// `{"kinds": [{"name": ..., "kind": ...}]}` with those that `name` matches.
fn listed<T: Serialize>(
    all: &BTreeMap<String, T>,
    kind: &str,
    name: Option<&str>,
    params: &Params,
) -> ApiResult<Response> {
    let style = Style::of(params);
    about_local(params);
    if name.is_some_and(|name| name.contains(',')) {
        return Err(Error::invalid("template name may not contain ','").into());
    }
    let mut out = Vec::new();
    for (known, template) in all.iter().filter(|(known, _)| name.is_none_or(|name| matches(name, known))) {
        out.push(json!({ "name": known, kind: style.write(template)? }));
    }
    let status = match name {
        Some(name) if out.is_empty() && !name.contains('*') => {
            let reason = format!("{} matching [{name}] not found", kind.replace('_', " "));
            return Err(Error::from(Problem::new(404, "resource_not_found_exception", reason)).into());
        }
        Some(name) if out.is_empty() && name != "*" => StatusCode::NOT_FOUND,
        _ => StatusCode::OK,
    };
    Ok((status, Json(json!({ format!("{kind}s"): out }))).into_response())
}

pub(super) async fn put_index_template(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let template = read_index_template(&name, &body_of(&body)?)?;
    node.put_index_template(&name, template, flag(&params, "create")).await?;
    acknowledged()
}

pub(super) async fn get_index_template(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    listed(&node.templates().await?.index, "index_template", Some(&name), &params)
}

pub(super) async fn get_index_templates(
    State(node): State<Node>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    listed(&node.templates().await?.index, "index_template", None, &params)
}

pub(super) async fn delete_index_template(State(node): State<Node>, Path(name): Path<String>) -> ApiResult {
    node.delete_index_templates(&name).await?;
    acknowledged()
}

pub(super) async fn put_component_template(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let template = read_component(&body_of(&body)?)?;
    node.put_component_template(&name, template, flag(&params, "create")).await?;
    acknowledged()
}

pub(super) async fn get_component_template(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    listed(&node.templates().await?.component, "component_template", Some(&name), &params)
}

pub(super) async fn get_component_templates(
    State(node): State<Node>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    listed(&node.templates().await?.component, "component_template", None, &params)
}

pub(super) async fn delete_component_template(
    State(node): State<Node>,
    Path(name): Path<String>,
) -> ApiResult {
    node.delete_component_templates(&name).await?;
    acknowledged()
}

pub(super) async fn put_legacy_template(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let mut template = read_legacy(&body_of(&body)?)?;
    if let Some(order) = params.get("order") {
        template.order = order.parse().map_err(|_| {
            Error::invalid(format!("Failed to parse int parameter [order] with value [{order}]"))
        })?;
    }
    node.put_legacy_template(&name, template, flag(&params, "create")).await?;
    acknowledged()
}

pub(super) async fn get_legacy_template(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    about_local(&params);
    let (style, templates) = (Style::of(&params), node.templates().await?);
    let mut out = Map::new();
    for (name, template) in &templates.legacy {
        if names.split(',').any(|pattern| matches(pattern, name)) {
            let mut template = style.write(template)?;
            for part in ["settings", "mappings", "aliases"] {
                if template.get(part).is_none() {
                    template[part] = json!({});
                }
            }
            out.insert(name.clone(), template);
        }
    }
    let status = match out.is_empty() && names != "*" {
        true => StatusCode::NOT_FOUND,
        false => StatusCode::OK,
    };
    Ok((status, Json(Value::Object(out))).into_response())
}

pub(super) async fn get_legacy_templates(state: State<Node>, params: Query<Params>) -> ApiResult<Response> {
    get_legacy_template(state, Path("*".into()), params).await
}

pub(super) async fn delete_legacy_template(State(node): State<Node>, Path(name): Path<String>) -> ApiResult {
    node.delete_legacy_templates(&name).await?;
    acknowledged()
}

/// What an index would be like, with what the data stream of that name says
/// itself if there is one, and which other templates match some of the same
/// names.
fn simulated(all: &Templates, name: &str, index: &str, own: Option<&Own>, params: &Params) -> Result<Value> {
    let template = &all.index[name];
    let style = Style::of(params);
    // Names of aliases that depend on the index are shown as they are in
    // the template.
    let own = own.map(content_of);
    let mut design = all.compose(index, template, &own.iter().collect::<Vec<_>>())?;
    if template.data_stream.is_some() {
        prepare(&mut design.config, None)?;
    }
    ruskdb_split::complete(&mut design.config);
    let components = template.composed_of.iter().filter_map(|name| all.component.get(name));
    let contents = components.map(|component| &component.template).chain(&template.template);
    let mut aliases = BTreeMap::new();
    contents.for_each(|content| aliases.extend(content.aliases.iter().flatten()));
    let mut out = json!({
        "settings": settings::describe_given(&design.config, style.flat, style.defaults),
        "aliases": aliases,
    });
    if design.config.mapping != Mapping::default() {
        out["mappings"] = json!(design.config.mapping);
    }
    if let Some(options) = design.options {
        out["data_stream_options"] = options;
    }
    if let Some(mut lifecycle) = design.lifecycle {
        if style.defaults {
            lifecycle::add_defaults(&mut lifecycle)?;
        }
        out[LIFECYCLE] = lifecycle;
    }
    let others = all.overlapping(Some(name), &template.index_patterns);
    let others =
        others.into_iter().map(|(name, patterns)| json!({ "name": name, "index_patterns": patterns }));
    Ok(json!({ "template": out, "overlapping": others.collect::<Vec<_>>() }))
}

/// The name of a template that only exists while it is tried out.
const TRIED: &str = "simulate_index_template";

/// `POST /_index_template/_simulate_index/{index}`: what an index of this
/// name would get, possibly from one more template in the body.
pub(super) async fn simulate_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let mut templates = node.templates().await?;
    if !json_body(&body)?.is_null() {
        let template = read_index_template(TRIED, &body_of(&body)?)?;
        templates = node.with_template(&templates, TRIED, template).await?.into();
    }
    let streams = node.metastore.streams(Duration::ZERO).await?;
    let own = streams.get(&index).map(|stream| &stream.own);
    Ok(Json(match templates.matching(&index, false) {
        Some((name, _)) => simulated(&templates, name, &index, own, &params)?,
        None => json!({}),
    }))
}

/// `POST /_index_template/_simulate/{name}`: a template that is there, or
/// one in the body.
pub(super) async fn simulate_template(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let mut templates = node.templates().await?;
    if !json_body(&body)?.is_null() {
        let template = read_index_template(&name, &body_of(&body)?)?;
        templates = node.with_template(&templates, &name, template).await?.into();
    } else if name == TRIED {
        let what = "either index name or index template body must be specified for simulation";
        let reason = failed_validation(&[what.into()]);
        return Err(Error::from(Problem::bad("action_request_validation_exception", reason)).into());
    } else if !templates.index.contains_key(&name) {
        let reason = format!("unable to simulate template [{name}] that does not exist");
        return Err(Error::invalid(reason).into());
    }
    Ok(Json(simulated(&templates, &name, "simulated", None, &params)?))
}

pub(super) async fn simulate_new_template(
    state: State<Node>,
    params: Query<Params>,
    body: Bytes,
) -> ApiResult {
    simulate_template(state, Path(TRIED.into()), params, body).await
}
