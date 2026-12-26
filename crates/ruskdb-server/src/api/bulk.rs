//! `_bulk`: writing, deleting and updating many documents in one request.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Problem, flag as flag_value, java_text};
use ruskdb_ingest::{Action, ChosenTemplates, DocInput, NewRouting, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::ApiResult;
use super::conditions::{check_pipeline, validation_failed};
use super::documents::{Params, Source, Telling, Written, add_options, forces_refresh, no_id};
use super::options::strict_flag;
use super::scripts;
use super::update_body::{UpdateBody, parse_update};
use crate::Node;
use crate::auth::MayCreate;
use crate::pipelines::{Arrived, End, Failure, Own, Plan, Sent};
use crate::streams::{Goal, Kept, Purpose, Refused, admit, may_be_logs};

/// One parsed bulk action, or why it could not be accepted.
struct Item {
    op: &'static str,
    index: String,
    goal: Goal,
    /// How much to return of the document an update leaves.
    source: Source,
    /// The one to run over the document, in place of that of its index.
    pipeline: Option<String>,
    /// Whether to say which pipelines ran.
    tells_pipelines: bool,
    /// Those that ran.
    executed: Vec<String>,
    /// Taken when the document is handed to its index.
    input: Option<Result<DocInput, Written>>,
}

/// The option that chooses dynamic templates for new fields.
const TEMPLATES: &str = "dynamic_templates";

/// What the actions of a bulk request may say about a document. Some of it
/// means nothing here.
const BULK_OPTIONS: &[&str] = &[
    "_id",
    "_if_primary_term",
    "_if_seq_no",
    "_index",
    "_routing",
    "_source",
    "_type",
    "_version",
    "_version_type",
    TEMPLATES,
    "if_primary_term",
    "if_seq_no",
    "list_executed_pipelines",
    "op_type",
    "pipeline",
    "require_alias",
    "require_data_stream",
    "retry_on_conflict",
    "routing",
    "version",
    "version_type",
];

/// Spellings that Elasticsearch has given up. For the actions that have been
/// here longer they are put up with.
const FORMER_OPTIONS: &[&str] = &["_if_primary_term", "_if_seq_no", "_routing", "_version", "_version_type"];

/// The `_id` of an action line as it was written. Numbers are taken digit by
/// digit: two that differ must not become the same id by being rounded.
fn id_as_written(line: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Meta<'a> {
        #[serde(borrow, rename = "_id")]
        id: Option<&'a RawValue>,
    }
    let action: HashMap<std::borrow::Cow<'_, str>, Meta<'_>> = serde_json::from_str(line).ok()?;
    action.into_values().next()?.id.map(|id| id.get().to_string())
}

/// What a JSON value starts with, by the name Elasticsearch has for it.
pub(super) fn token(value: &Value) -> &'static str {
    match value {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

/// The action that a line asks for and what it says about the document.
fn parse_action(line: &str, number: usize) -> Result<(&'static str, Map<String, Value>), Error> {
    let malformed = |what: &str, found: &str| {
        let reason =
            format!("Malformed action/metadata line [{number}], expected {what} but found [{found}]");
        Error::invalid(reason)
    };
    let header: Value = serde_json::from_str(line).map_err(|e| {
        let reason = format!("[{number}:{}] malformed action: {e}", e.column());
        Error::from(Problem::bad("x_content_parse_exception", reason))
    })?;
    let Value::Object(header) = header else {
        return Err(malformed("START_OBJECT", token(&header)));
    };
    let mut fields = header.into_iter();
    let Some((op, meta)) = fields.next() else { return Err(malformed("FIELD_NAME", "END_OBJECT")) };
    if fields.next().is_some() {
        return Err(malformed("END_OBJECT", "FIELD_NAME"));
    }
    let op = match op.as_str() {
        "index" => "index",
        "create" => "create",
        "delete" => "delete",
        "update" => "update",
        other => return Err(malformed("field [create], [delete], [index] or [update]", other)),
    };
    let Value::Object(meta) = meta else {
        return Err(malformed("START_OBJECT or END_OBJECT", token(&meta)));
    };
    for (key, value) in &meta {
        // A misspelt [_index] or [_id] would write something else, or
        // elsewhere, than was meant.
        let is_former = matches!(op, "delete" | "update") && FORMER_OPTIONS.contains(&key.as_str());
        if is_former || !BULK_OPTIONS.contains(&key.as_str()) {
            let reason = format!("Action/metadata line [{number}] contains an unknown parameter [{key}]");
            return Err(Error::invalid(reason));
        }
        let is_simple = match value {
            Value::Object(_) => key == TEMPLATES || key == "_source",
            Value::Array(_) => key == "_source",
            _ => true,
        };
        if !is_simple {
            return Err(malformed(&format!("a simple value for field [{key}]"), token(value)));
        }
    }
    Ok((op, meta))
}

/// The dynamic templates that a line chooses for new fields.
fn chosen(op: &str, number: usize, templates: &Value) -> Result<ChosenTemplates, Error> {
    let templates = match (templates, op) {
        (Value::Null, _) => return Ok(ChosenTemplates::new()),
        (Value::Object(none), "update" | "delete") if none.is_empty() => return Ok(ChosenTemplates::new()),
        (Value::Object(_), "update") => Err(format!("Update request in line [{number}] does not accept")),
        (Value::Object(_), "delete") => Err(format!("Delete request in line [{number}] does not accept")),
        (Value::Object(templates), _) => Ok(templates),
        _ => {
            let reason =
                format!("Action/metadata line [{number}] contains an unknown parameter [{TEMPLATES}]");
            return Err(Error::invalid(reason));
        }
    };
    let templates = templates.map_err(|why| Error::invalid(format!("{why} {TEMPLATES}")))?;
    let text = |(path, name): (&String, &Value)| match name {
        Value::Null | Value::Array(_) | Value::Object(_) => {
            Err(Error::invalid(format!("Expected text but found {}", token(name))))
        }
        name => Ok((path.clone(), java_text(name))),
    };
    templates.iter().map(text).collect()
}

/// Parses an NDJSON bulk body into actions, in order. `source` is what the
/// request as a whole wants to see of the documents its updates leave.
fn parse_bulk(
    body: &str,
    default_index: Option<&str>,
    source: Option<Source>,
    goal: Goal,
    params: &Params,
) -> Result<Vec<Item>, Error> {
    let routing = params.get("routing");
    let tells_pipelines = strict_flag(params, "list_executed_pipelines")?.unwrap_or(false);
    let mut actions = Vec::new();
    let mut problems = Vec::new();
    let mut lines = body.lines().enumerate();
    while let Some((number, line)) = lines.next() {
        // Between documents, not in place of one: that would store the next
        // action as the document of this one.
        if line.trim().is_empty() {
            continue;
        }
        let (op, meta) = parse_action(line, number + 1)?;
        let templates = meta.get(TEMPLATES).map(|templates| chosen(op, number + 1, templates));
        let templates = templates.transpose()?.unwrap_or_default();
        let index = match meta.get("_index") {
            None | Some(Value::Null) => default_index.map(str::to_string),
            Some(name) => Some(java_text(name)),
        };
        if index.is_none() {
            problems.push("index is missing".to_string());
        }
        let index = index.unwrap_or_default();
        let id = match meta.get("_id") {
            None | Some(Value::Null) => None,
            Some(Value::Number(id)) => Some(id_as_written(line).unwrap_or_else(|| id.to_string())),
            Some(id) => Some(java_text(id)),
        };
        let line = match op {
            "delete" => "",
            _ => match lines.next() {
                Some((_, line)) => line,
                // Elasticsearch passes over a last action without a document.
                None if body.ends_with('\n') => break,
                // This one may have been cut off.
                None => return Err(Error::invalid("The bulk request must be terminated by a newline [\\n]")),
            },
        };
        let option = |name: &str| match meta.get(name) {
            None | Some(Value::Null) => routing.filter(|_| name == "routing").cloned(),
            Some(Value::String(value)) => Some(value.clone()),
            Some(value) => Some(value.to_string()),
        };
        let op = match option("op_type").as_deref() {
            Some("create") if op == "index" => "create",
            _ => op,
        };
        let raw = |action| DocInput { id: id.clone(), raw: line.to_string(), action, ..Default::default() };
        let plain = |action| UpdateBody {
            input: raw(action),
            problems: Vec::new(),
            source: Source::Nothing,
            condition: Vec::new(),
        };
        let UpdateBody { mut input, problems: of_body, source, condition } = match op {
            "delete" => plain(Action::Delete),
            "update" => {
                let source = match meta.get("_source") {
                    None | Some(Value::Null) => source.clone(),
                    Some(wanted) => Some(Source::from_json(wanted)?),
                };
                let mut body = parse_update(id.clone().unwrap_or_default(), line, source)?;
                if let Action::Update(update) = &mut body.input.action {
                    update.routing = NewRouting::Held;
                }
                body
            }
            "create" => plain(Action::Create),
            _ => plain(Action::Index),
        };
        input.templates = templates;
        let given = |name: &str| condition.iter().find(|(key, _)| key == name).map(|(_, v)| v.clone());
        let option = |name: &str| given(name).or_else(|| option(name));
        // What is wrong with one document does not concern the others.
        let (input, source) = match add_options(&mut input, option, of_body, &mut problems) {
            Ok(()) => (Ok(input), source),
            Err(error) => (Err(Written::failed(index.clone(), id, &error)), Source::Nothing),
        };
        let pipeline = option("pipeline").or_else(|| params.get("pipeline").cloned());
        if op != "delete" {
            check_pipeline(pipeline.as_deref(), &mut problems);
        }
        let flag = |name: &str, usual| match meta.get(name) {
            None | Some(Value::Null) => Ok(usual),
            Some(value) => flag_value(name, value),
        };
        let goal = Goal {
            require_alias: flag("require_alias", goal.require_alias)?,
            require_data_stream: flag("require_data_stream", goal.require_data_stream)?,
        };
        let tells_pipelines = flag("list_executed_pipelines", tells_pipelines)?;
        actions.push(Item {
            op,
            index,
            goal,
            source,
            pipeline,
            tells_pipelines,
            executed: Vec::new(),
            input: Some(input),
        });
    }
    // Unless its options contradict each other: then nothing is done, before
    // something is done that was not meant.
    if actions.is_empty() {
        problems.push("no requests added".into());
    }
    if problems.is_empty() { Ok(actions) } else { Err(validation_failed(&problems)) }
}

#[derive(Serialize)]
pub(super) struct BulkResponse {
    took: u64,
    /// The part of it that went into pipelines, if there were any.
    #[serde(skip_serializing_if = "Option::is_none")]
    ingest_took: Option<u64>,
    errors: bool,
    /// Each under the name of its action.
    items: Vec<HashMap<&'static str, Written>>,
}

/// Documents by the names they are to be written to, with their places in the
/// request.
type ByName = HashMap<(String, Goal), Vec<(usize, DocInput)>>;

/// Documents that were not taken, with their places in the request. If they
/// were for data streams, those may keep them elsewhere.
type NotTaken = Vec<(usize, Refused)>;

/// Runs the pipelines that the request names, or that the indexes have. Also
/// says how long that took, if there were any.
async fn through_pipelines(
    node: &Node,
    by_name: ByName,
    actions: &mut [Item],
    outcomes: &mut [Option<Written>],
    not_taken: &mut NotTaken,
) -> Result<(ByName, Option<Duration>), Error> {
    let mut own = HashMap::new();
    for ((name, _), docs) in &by_name {
        if !own.contains_key(name) && docs.iter().any(|(_, doc)| doc.action != Action::Delete) {
            own.insert(name.clone(), node.own_pipelines(name).await);
        }
    }
    let has_none = |own: &Result<Own, Error>| own.as_ref().is_ok_and(|own| *own == Own::default());
    if own.values().all(has_none) && actions.iter().all(|action| action.pipeline.is_none()) {
        return Ok((by_name, None));
    }
    let started = Instant::now();
    let docs = by_name.into_iter().flat_map(|((name, goal), docs)| {
        docs.into_iter().map(move |(position, doc)| (position, goal, name.clone(), doc))
    });
    let mut docs: Vec<_> = docs.collect();
    docs.sort_unstable_by_key(|(position, ..)| *position);
    let (mut places, mut sent) = (Vec::with_capacity(docs.len()), Vec::with_capacity(docs.len()));
    for (position, goal, name, input) in docs {
        let plan = match own.get(&name) {
            None => Plan::default(),
            Some(Ok(own)) => own.plan(actions[position].pipeline.as_deref(), &input),
            Some(Err(error)) => {
                outcomes[position] = Some(Written::failed(name, input.id, error));
                continue;
            }
        };
        places.push((position, goal));
        sent.push(Sent { name, input, plan });
    }
    let mut by_name = ByName::new();
    for ((position, goal), document) in places.into_iter().zip(node.through_pipelines(sent).await?) {
        let Arrived { name, input, executed, end } = document;
        let id = input.id.clone();
        match end {
            End::Write => {
                let action = &mut actions[position];
                action.executed = executed;
                if action.index != name {
                    action.index.clone_from(&name);
                }
                by_name.entry((name, goal)).or_default().push((position, input));
            }
            End::Drop => outcomes[position] = Some(Written::dropped_item(name, id, &input.action)),
            End::Fail(Failure { error, at }) => {
                outcomes[position] =
                    Some(Written::failed(name.clone(), id.or_else(|| Some(no_id())), &error));
                let asked = actions[position].index.clone();
                not_taken.push((position, Refused { asked, name, input, error, at, own: true }));
            }
        }
    }
    Ok((by_name, Some(started.elapsed())))
}

async fn run_bulk(
    node: &Node,
    may_create: MayCreate,
    body: Bytes,
    default_index: Option<&str>,
    params: &Params,
) -> ApiResult<Json<BulkResponse>> {
    let started = Instant::now();
    let forced_refresh = forces_refresh(params)?;
    if body.is_empty() {
        return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
    }
    let body = std::str::from_utf8(&body).map_err(|_| Error::invalid("bulk body is not UTF-8"))?;
    let goal = Goal {
        require_alias: strict_flag(params, "require_alias")?.unwrap_or(false),
        require_data_stream: strict_flag(params, "require_data_stream")?.unwrap_or(false),
    };
    let mut actions = parse_bulk(body, default_index, Source::from_params(params)?, goal, params)?;
    scripts::supply(node, actions.iter_mut().filter_map(|action| action.input.as_mut()?.as_mut().ok()))
        .await?;

    if actions.iter().any(|action| may_be_logs(&action.index)) {
        let logs = node.log_streams().await?;
        for action in &mut actions {
            let (params, pipeline) = (params.keys().map(String::as_str), action.pipeline.as_deref());
            let refused = match &action.input {
                Some(Ok(input)) => logs.check(&action.index, input, params, pipeline).err(),
                _ => None,
            };
            if let (Some(error), Some(Ok(input))) = (refused, &action.input) {
                let id = input.id.clone();
                action.input = Some(Err(Written::failed(action.index.clone(), id, &error)));
            }
        }
    }

    // Group documents by index, remembering where each came from.
    let mut outcomes: Vec<Option<Written>> = (0..actions.len()).map(|_| None).collect();
    let mut by_name = ByName::new();
    for (position, action) in actions.iter_mut().enumerate() {
        let name = || (action.index.clone(), action.goal);
        match action.input.take() {
            Some(Ok(input)) => by_name.entry(name()).or_default().push((position, input)),
            Some(Err(refused)) => outcomes[position] = Some(refused),
            None => {}
        }
    }
    let mut not_taken = NotTaken::new();
    let (by_name, in_pipelines) =
        through_pipelines(node, by_name, &mut actions, &mut outcomes, &mut not_taken).await?;
    let mut by_index: HashMap<String, Vec<(usize, DocInput)>> = HashMap::new();
    for ((name, goal), mut docs) in by_name {
        let purpose = match docs.iter().any(|(_, doc)| doc.action != Action::Delete) {
            true => Purpose::Add { may_create: may_create.0 },
            false => Purpose::Use,
        };
        match node.index_to_write(&name, goal, purpose).await {
            Ok(to) => {
                docs.retain_mut(|(position, doc)| {
                    let refused = admit(&name, &to, doc).err();
                    outcomes[*position] =
                        refused.as_ref().map(|error| Written::failed(name.clone(), doc.id.clone(), error));
                    refused.is_none()
                });
                if docs.is_empty() {
                    continue;
                }
                let mut spread = HashMap::new();
                match node.times(&to).await {
                    Ok(None) => {
                        spread.insert(to.index.into_owned(), docs);
                    }
                    Ok(Some(mut times)) => {
                        for (position, doc) in docs {
                            match times.index_for(&doc).await {
                                Ok(index) => spread.entry(index).or_default().push((position, doc)),
                                Err(error) => {
                                    let id = doc.id.clone();
                                    outcomes[position] = Some(Written::failed(name.clone(), id, &error));
                                    let (asked, name) = (actions[position].index.clone(), name.clone());
                                    let (at, own) = (None, true);
                                    let refused = Refused { asked, name, input: doc, error, at, own };
                                    not_taken.push((position, refused));
                                }
                            }
                        }
                    }
                    Err(error) => {
                        for (position, doc) in docs {
                            outcomes[position] = Some(Written::failed(name.clone(), doc.id, &error));
                        }
                    }
                }
                for (index, mut docs) in spread {
                    match by_index.entry(index) {
                        Entry::Vacant(group) => {
                            group.insert(docs);
                        }
                        // Known by several names. What is written to one
                        // document has to stay in order.
                        Entry::Occupied(mut group) => {
                            group.get_mut().append(&mut docs);
                            group.get_mut().sort_unstable_by_key(|(position, _)| *position);
                        }
                    }
                }
            }
            Err(error) => {
                for (position, doc) in docs {
                    outcomes[position] = Some(Written::failed(name.clone(), doc.id, &error));
                }
            }
        }
    }

    let tasks = by_index.into_iter().map(|(index, docs)| async move {
        let (positions, docs): (Vec<usize>, Vec<DocInput>) = docs.into_iter().unzip();
        let docs = Arc::new(docs);
        let result = node.write(&index, docs.clone(), may_create.0).await;
        (index, positions, docs, result)
    });
    let refuse = |name: &str, input: DocInput, error: &Error, own| {
        let (asked, name) = (name.to_string(), name.to_string());
        Refused { asked, name, input, error: error.clone(), at: None, own }
    };
    for (index, positions, docs, result) in futures::future::join_all(tasks).await {
        let is_whole = result.as_ref().is_ok_and(|items| items.iter().all(|item| item.error.is_none()));
        let in_stream = !is_whole && node.is_of_stream(&index).await;
        match result {
            Ok(items) => {
                let telling = Telling::of(node, &index, forced_refresh);
                for ((position, item), doc) in positions.into_iter().zip(items).zip(docs.iter()) {
                    if let Some(error) = item.error.as_ref().filter(|_| in_stream) {
                        let input = DocInput { id: Some(item.id.clone()), ..doc.clone() };
                        let own = item.outcome != Outcome::Failed;
                        let refused = refuse(&actions[position].index, input, error, own);
                        not_taken.push((position, refused));
                    }
                    let source = &actions[position].source;
                    let mut written = Written::item(index.clone(), item, source, telling);
                    let action = &mut actions[position];
                    if action.tells_pipelines
                        && matches!(action.op, "index" | "create")
                        && written.error.is_none()
                    {
                        written.executed_pipelines = Some(std::mem::take(&mut action.executed));
                    }
                    outcomes[position] = Some(written);
                }
            }
            Err(error) => {
                for (position, doc) in positions.into_iter().zip(docs.iter()) {
                    outcomes[position] = Some(Written::failed(index.clone(), doc.id.clone(), &error));
                    if in_stream {
                        let refused = refuse(&actions[position].index, doc.clone(), &error, false);
                        not_taken.push((position, refused));
                    }
                }
            }
        }
    }
    let (places, not_taken): (Vec<usize>, Vec<Refused>) = not_taken.into_iter().unzip();
    let kept = node.keep_failures(&not_taken, may_create.0).await;
    for ((position, refused), kept) in places.into_iter().zip(&not_taken).zip(kept) {
        let telling = |index: &str| Telling::of(node, index, forced_refresh);
        if matches!(kept, Kept::In(..)) {
            actions[position].op = "create";
        }
        outcomes[position] =
            outcomes[position].take().map(|outcome| outcome.after(&refused.error, kept, telling));
    }

    // Every document was accounted for above.
    let lost = |index| Written::failed(index, None, &Error::internal("ingest returned no result"));
    let items: Vec<(&'static str, Written)> = actions
        .into_iter()
        .zip(outcomes)
        .map(|(action, outcome)| (action.op, outcome.unwrap_or_else(|| lost(action.index))))
        .collect();
    Ok(Json(BulkResponse {
        took: started.elapsed().as_millis() as u64,
        ingest_took: in_pipelines.map(|time| time.as_millis() as u64),
        errors: items.iter().any(|(_, item)| item.error.is_some()),
        items: items.into_iter().map(|item| HashMap::from([item])).collect(),
    }))
}

pub(super) async fn bulk(
    State(node): State<Node>,
    may_create: MayCreate,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Json<BulkResponse>> {
    run_bulk(&node, may_create, body, None, &params).await
}

pub(super) async fn bulk_into(
    State(node): State<Node>,
    may_create: MayCreate,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Json<BulkResponse>> {
    run_bulk(&node, may_create, body, Some(&index), &params).await
}
