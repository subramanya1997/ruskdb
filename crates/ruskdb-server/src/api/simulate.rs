//! `_ingest/_simulate`: what would become of documents if they were written,
//! also with pipelines, templates and mappings that nobody has stored yet.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::Uri;
use axum::response::Response;
use ruskdb_common::{Error, IndexConfig, Mapping, Problem, Result, StoredScripts};
use ruskdb_ingest::{Condition, DocInput, Rehearsal};
use ruskdb_pipeline::{MAX_TIME, MOST_ROOM, Map, Pipeline, Value, write_map, write_text};
use serde_json::json;

use super::ingest::{answer, check_dates, no_body, not_a, object, required};
use super::options::{Params, only_known};
use super::templates::{read_component, read_index_template};
use super::{ApiResult, Operation, check_id, validation_failed};
use crate::Node;
use crate::pipelines::{ANY_VERSION, Arrived, End, Instead, Own, Sent};
use crate::templates::{Templates, overlay_values};

/// Bytes of an answer, which has the mapping with every document. Whoever may
/// read can ask for several at once.
pub(super) const LARGEST_ANSWER: usize = 100 << 20;
/// Indexes of one request, each of which is kept with all its fields.
const MOST_INDEXES: usize = 100;

/// What a request wants to know.
struct Asked {
    /// By the name of the index.
    documents: Vec<(String, DocInput)>,
    pipelines: HashMap<String, Arc<Pipeline>>,
    components: Vec<(String, serde_json::Value)>,
    templates: Vec<(String, serde_json::Value)>,
    /// To be laid over the mapping of every index.
    mapping: Option<serde_json::Value>,
}

fn as_json(value: Value) -> Result<serde_json::Value> {
    let mut text = String::new();
    value.write(&mut text);
    serde_json::from_str(&text).map_err(Error::internal)
}

/// The members of an object that a request may have.
fn members(body: &mut Map, name: &str) -> Result<Vec<(String, Value)>> {
    match body.shift_remove(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Map(members)) => Ok(members.into_iter().collect()),
        Some(other) => Err(not_a("map", name, &other)),
    }
}

fn enough_indexes(count: usize) -> Result<()> {
    match count > MOST_INDEXES {
        true => Err(Error::invalid(format!("the documents are for more than {MOST_INDEXES} indexes"))),
        false => Ok(()),
    }
}

fn read_document(doc: Value, index: Option<&str>) -> Result<(String, DocInput)> {
    let Value::Map(mut doc) = doc else {
        return Err(Error::invalid("malformed [docs] section, should include an inner object"));
    };
    let mut raw = String::new();
    match doc.shift_remove("_source") {
        None | Some(Value::Null) => return Err(required("_source")),
        Some(Value::Map(source)) => write_map(&source, &mut raw),
        Some(other) => return Err(not_a("map", "_source", &other)),
    }
    let mut text = |name: &str| doc.shift_remove(name).filter(|value| !value.is_null()).map(|v| v.show());
    let name = text("_index").or_else(|| index.map(str::to_string));
    let name = name.ok_or_else(|| validation_failed(&["index is missing".to_string()]))?;
    let id = text("_id");
    let mut problems = Vec::new();
    if id.as_ref().is_some_and(|id| !id.is_empty()) {
        check_id(id.as_deref(), Operation::Index, &mut problems)?;
    }
    if !problems.is_empty() {
        return Err(validation_failed(&problems));
    }
    Ok((name, DocInput { id, raw, ..DocInput::default() }))
}

fn read(body: &Bytes, index: Option<&str>, scripts: &StoredScripts) -> Result<Asked> {
    let mut body = object(body)?.ok_or_else(no_body)?;
    let documents = match body.shift_remove("docs") {
        None | Some(Value::Null) => return Err(required("docs")),
        Some(Value::List(docs)) if docs.is_empty() => {
            return Err(Error::invalid("must specify at least one document in [docs]"));
        }
        Some(Value::List(docs)) => {
            docs.into_iter().map(|doc| read_document(doc, index)).collect::<Result<_>>()?
        }
        Some(other) => return Err(not_a("list", "docs", &other)),
    };
    let mut pipelines = HashMap::new();
    let (mut room, until) = (0, Instant::now() + MAX_TIME);
    for (name, config) in members(&mut body, "pipeline_substitutions")? {
        let Value::Map(config) = config else { return Err(not_a("map", &name, &config)) };
        check_dates(&config)?;
        let pipeline = Pipeline::new(&name, &config, scripts)?;
        room += pipeline.room;
        if room > MOST_ROOM || Instant::now() > until {
            return Err(Error::invalid("[pipeline_substitutions] is too large to be compiled"));
        }
        pipelines.insert(name, Arc::new(pipeline));
    }
    let mut json = |name: &str| -> Result<Vec<(String, serde_json::Value)>> {
        let read = |(name, value): (String, Value)| Ok((name, as_json(value)?));
        members(&mut body, name)?.into_iter().map(read).collect()
    };
    let components = json("component_template_substitutions")?;
    let templates = json("index_template_substitutions")?;
    let mapping = json("mapping_addition")?;
    let mapping = (!mapping.is_empty()).then(|| serde_json::Value::Object(mapping.into_iter().collect()));
    Ok(Asked { documents, pipelines, components, templates, mapping })
}

/// The templates there are, with others in their place.
fn with_others(
    mut all: Templates,
    components: Vec<(String, serde_json::Value)>,
    templates: Vec<(String, serde_json::Value)>,
) -> Result<Templates> {
    let none = serde_json::Map::new();
    for (name, body) in components {
        let template = read_component(body.as_object().unwrap_or(&none))?;
        all.component.insert(name, template);
    }
    for (name, body) in templates {
        let template = read_index_template(&name, body.as_object().unwrap_or(&none))?;
        all.index.insert(name, template);
    }
    Ok(all)
}

/// An index that documents would be written to.
struct Target {
    /// Its mapping, as part of the answer.
    mapping: String,
    rehearsal: Result<Rehearsal>,
}

impl Target {
    fn new(index: Result<IndexConfig>, addition: Option<&serde_json::Value>) -> Self {
        let nothing = || "{}".to_string();
        let mut config = match index {
            Ok(config) => config,
            Err(error) => return Self { mapping: nothing(), rehearsal: Err(error) },
        };
        let mut mapping = json!(config.mapping);
        let mut changed = Ok(());
        if let Some(addition) = addition {
            overlay_values(&mut mapping, addition.clone());
            changed = Mapping::from_request(&mapping).map(|mapping| config.mapping = mapping);
            config.mapping.settle_elements(config.mode().element());
        }
        let is_empty = mapping.as_object().is_none_or(serde_json::Map::is_empty);
        let mapping = if is_empty { nothing() } else { json!({ "_doc": mapping }).to_string() };
        Self { mapping, rehearsal: changed.and_then(|()| Rehearsal::new(config)) }
    }
}

fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    write_text(text, &mut out);
    out
}

/// An error as it is told of one document.
fn explained(error: &Error) -> Result<String> {
    serde_json::to_string(&super::describe(error)).map_err(Error::internal)
}

/// Writes down what has become of one document.
fn write_outcome(document: Arrived, targets: &HashMap<String, Target>, out: &mut String) -> Result<()> {
    let Arrived { name, input, executed, end } = document;
    let index = quoted(&name);
    let id = |without: &str| quoted(input.id.as_deref().unwrap_or(without));
    match end {
        End::Drop => {
            let id = id("auto-generated");
            let _ = write!(
                out,
                r#"{{"_index":{index},"_id":{id},"_version":{ANY_VERSION},"result":"noop","_shards":{{"total":0,"successful":0,"failed":0}},"_seq_no":-2,"_primary_term":0}}"#
            );
        }
        End::Fail(failure) => {
            let _ = write!(out, r#"{{"_id":{},"_index":{index},"error":"#, id("auto-generated"));
            out.push_str(&explained(&failure.error)?);
            out.push('}');
        }
        End::Write => {
            let version = match input.condition {
                Some(Condition::Current(version) | Condition::External { version, .. }) => version as i64,
                _ => ANY_VERSION,
            };
            let raw = &input.raw;
            let executed: Vec<String> = executed.iter().map(|name| quoted(name)).collect();
            let _ = write!(
                out,
                r#"{{"_id":{},"_index":{index},"_version":{version},"_source":{raw},"executed_pipelines":[{}]"#,
                id("<n/a>"),
                executed.join(",")
            );
            let target = targets.get(&name).ok_or_else(|| Error::internal("an index was lost"))?;
            let written = match &target.rehearsal {
                Ok(_) if input.id.as_deref() == Some("") => {
                    let why = Problem::bad("illegal_argument_exception", "Ids can't be empty");
                    let reason = format!("failed to parse: {}", why.reason);
                    Err(Problem::bad("document_parsing_exception", reason).because(why).into())
                }
                Ok(index) => index.write(input.id.as_deref(), raw, &input.templates),
                Err(error) => Err(error.clone()),
            };
            match written {
                Ok(ignored) if ignored.is_empty() => {}
                Ok(ignored) => {
                    let ignored: Vec<String> =
                        ignored.iter().map(|field| format!(r#"{{"field":{}}}"#, quoted(field))).collect();
                    let _ = write!(out, r#","ignored_fields":[{}]"#, ignored.join(","));
                }
                Err(error) => {
                    out.push_str(r#","error":"#);
                    out.push_str(&explained(&error)?);
                }
            }
            let _ = write!(out, r#","effective_mapping":{}}}"#, target.mapping);
        }
    }
    Ok(())
}

fn write_all(documents: Vec<Arrived>, targets: &HashMap<String, Target>, until: Instant) -> Result<String> {
    let mut out = String::from(r#"{"docs":["#);
    for (at, document) in documents.into_iter().enumerate() {
        if Instant::now() > until {
            let most = MAX_TIME.as_secs();
            return Err(Error::invalid(format!("this takes more than {most} seconds; send fewer documents")));
        }
        out.push_str(if at == 0 { r#"{"doc":"# } else { r#",{"doc":"# });
        write_outcome(document, targets, &mut out)?;
        out.push('}');
        if out.len() > LARGEST_ANSWER {
            let most = LARGEST_ANSWER >> 20;
            return Err(Error::invalid(format!(
                "the answer would take more than {most} MB; send fewer documents"
            )));
        }
    }
    Ok(out + "]}")
}

async fn try_out(
    node: Node,
    uri: Uri,
    index: Option<String>,
    params: Params,
    body: Bytes,
) -> ApiResult<Response> {
    only_known(uri.path(), &params, &["pipeline", "merge_type"])?;
    // Both come to the same: what is added goes over what is there.
    if let Some(other) =
        params.get("merge_type").filter(|kind| !["index", "template"].contains(&kind.as_str()))
    {
        let reason = format!("Unsupported merge type '{other}'. Valid values are 'index' and 'template'.");
        return Err(Error::invalid(reason).into());
    }
    let staleness = node.config.search.manifest_staleness;
    let scripts: Arc<StoredScripts> = node.metastore.registry().read(staleness).await?;
    let read = move || read(&body, index.as_deref(), &scripts);
    let asked = tokio::task::spawn_blocking(read).await.map_err(Error::internal)??;
    let templates = match asked.components.is_empty() && asked.templates.is_empty() {
        true => None,
        false => {
            let all = (*node.templates().await?).clone();
            Some(with_others(all, asked.components, asked.templates)?)
        }
    };
    let instead = Instead { pipelines: asked.pipelines.into(), templates };

    let until = Instant::now() + MAX_TIME;
    let pipeline = params.get("pipeline").map(String::as_str);
    let mut known = HashMap::new();
    let mut sent = Vec::with_capacity(asked.documents.len());
    for (name, input) in asked.documents {
        if !known.contains_key(&name) {
            // What is wrong with an index is told with its documents.
            let own = node.destination(&name, instead.templates.as_ref(), Own::of).await.unwrap_or_default();
            known.insert(name.clone(), own);
            enough_indexes(known.len())?;
        }
        let plan = known[&name].plan(pipeline, &input);
        sent.push(Sent { name, input, plan });
    }
    let arrived = node.through_pipelines_with(sent, &instead).await?;
    let mut indexes = HashMap::new();
    for document in &arrived {
        if matches!(document.end, End::Write) && !indexes.contains_key(&document.name) {
            let config = |config: &IndexConfig| config.clone();
            let index = node.destination(&document.name, instead.templates.as_ref(), config).await;
            indexes.insert(document.name.clone(), index);
            enough_indexes(indexes.len())?;
        }
    }
    let mapping = asked.mapping;
    let work = move || {
        let target = |(name, index)| (name, Target::new(index, mapping.as_ref()));
        let targets: HashMap<String, Target> = indexes.into_iter().map(target).collect();
        write_all(arrived, &targets, until)
    };
    Ok(answer(tokio::task::spawn_blocking(work).await.map_err(Error::internal)??))
}

/// `POST /_ingest/_simulate`.
pub(super) async fn simulate(
    State(node): State<Node>,
    uri: Uri,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    try_out(node, uri, None, params, body).await
}

/// `POST /_ingest/{index}/_simulate`.
pub(super) async fn simulate_into(
    State(node): State<Node>,
    uri: Uri,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    try_out(node, uri, Some(index), params, body).await
}
