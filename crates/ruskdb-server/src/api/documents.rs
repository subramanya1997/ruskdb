//! Single documents by `_id`: reading, writing, deleting and updating them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use ruskdb_common::{Error, Problem};
use ruskdb_ingest::{Action, DocInput, ItemResult, MAX_RETURNED_BYTES, Outcome, Update, Upsert};
use ruskdb_search::{Hit, SourceFilter};
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;

use super::error::{classify, describe, error_body};
use super::options::strict_flag;
use super::search::MAX_MSEARCH;
use super::{ApiError, ApiResult};
use crate::Node;
use crate::auth::MayCreate;

pub(super) type Params = HashMap<String, String>;

/// Most documents one `_mget` may ask for.
const MAX_DOCUMENTS: usize = 10_000;
/// Largest body of an `_mget`. Several times what naming that many documents
/// takes.
const MAX_MGET_BYTES: usize = 16 << 20;
/// Searches one `_mget` runs at once.
const LOOKUPS_AT_ONCE: usize = 8;
/// Longest `_id` in bytes, as in Elasticsearch.
const MAX_ID_BYTES: usize = 512;

pub(super) fn check_id(id: &str) -> Result<(), Error> {
    if id.is_empty() {
        return Err(Error::invalid("[_id] must not be empty"));
    }
    if id.len() > MAX_ID_BYTES {
        return Err(Error::invalid(format!(
            "[_id] is too long: {} bytes, and at most {MAX_ID_BYTES} are allowed",
            id.len()
        )));
    }
    Ok(())
}

/// Options that make a write depend on the version of the document are
/// refused: ignoring them would overwrite what the caller meant to protect.
pub(super) fn refuse_versions(option: impl Fn(&str) -> Option<String>) -> Result<(), Error> {
    for name in ["if_seq_no", "if_primary_term", "version", "version_type"] {
        if option(name).is_some() || option(&format!("_{name}")).is_some() {
            return Err(Error::invalid(format!("[{name}] is not supported: documents have no versions")));
        }
    }
    Ok(())
}

/// Whether the options of a write (parameters of the URL, or of a bulk
/// action) ask for the document to be created only.
pub(super) fn wants_create(option: impl Fn(&str) -> Option<String>) -> Result<bool, Error> {
    refuse_versions(&option)?;
    match option("op_type").as_deref() {
        None | Some("index") => Ok(false),
        Some("create") => Ok(true),
        Some(other) => Err(Error::invalid(format!("[op_type] must be [index] or [create], not [{other}]"))),
    }
}

/// How much of a document to return.
#[derive(Debug, Clone, Default)]
pub(super) enum Source {
    Nothing,
    #[default]
    Whole,
    Fields(SourceFilter),
}

impl Source {
    pub(super) fn from_json(value: &Value) -> Result<Self, Error> {
        Ok(match value {
            Value::Bool(false) => Self::Nothing,
            Value::Bool(true) => Self::Whole,
            other => Self::Fields(SourceFilter::from_json(other)?),
        })
    }

    /// What the parameters of a URL ask for, if they say anything about it.
    pub(super) fn from_params(params: &Params) -> Option<Self> {
        let names = |names: &String| names.split(',').map(|name| name.trim().to_string()).collect();
        let (all, includes, excludes) =
            (params.get("_source"), params.get("_source_includes"), params.get("_source_excludes"));
        all.or(includes).or(excludes)?;
        let named = match all.map(String::as_str) {
            Some("false") => return Some(Self::Nothing),
            None | Some("true" | "") => None,
            Some(_) => all,
        };
        let filter = SourceFilter {
            includes: includes.or(named).map(names).unwrap_or_default(),
            excludes: excludes.map(names).unwrap_or_default(),
        };
        let filters = !filter.includes.is_empty() || !filter.excludes.is_empty();
        Some(if filters { Self::Fields(filter) } else { Self::Whole })
    }

    /// The same as the search service wants to have it.
    fn filter(self) -> Option<Option<SourceFilter>> {
        match self {
            Self::Nothing => None,
            Self::Whole => Some(None),
            Self::Fields(filter) => Some(Some(filter)),
        }
    }

    pub(super) fn is_wanted(&self) -> bool {
        !matches!(self, Self::Nothing)
    }

    fn of(&self, raw: String) -> Result<Option<Box<RawValue>>, Error> {
        match self {
            Self::Nothing => Ok(None),
            Self::Whole => RawValue::from_string(raw).map(Some).map_err(Error::internal),
            Self::Fields(filter) => filter.apply_to_text(&raw).map(Some),
        }
    }
}

/// What reading a document has to do with parameters of the URL that are not
/// about its fields: how old the node's knowledge of the index may be.
fn max_staleness(node: &Node, params: &Params) -> Result<Duration, Error> {
    for name in ["stored_fields", "version", "version_type"] {
        if params.contains_key(name) {
            return Err(Error::invalid(format!("[{name}] is not supported when reading a document")));
        }
    }
    match params.get("realtime").map(String::as_str) {
        // Whatever has been acknowledged anywhere, which takes asking the
        // bucket whether there is anything new.
        None | Some("true" | "") => Ok(Duration::ZERO),
        Some("false") => Ok(node.config.search.manifest_staleness),
        Some(other) => Err(Error::invalid(format!("[realtime] must be true or false, not [{other}]"))),
    }
}

/// A document that was asked for.
#[derive(Serialize)]
struct Document<'a> {
    #[serde(rename = "_index")]
    index: &'a str,
    #[serde(rename = "_id")]
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    found: Option<bool>,
    #[serde(rename = "_source", skip_serializing_if = "Option::is_none")]
    source: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

impl<'a> Document<'a> {
    fn new(index: &'a str, id: &'a str, hit: Option<&'a Hit>) -> Self {
        let source = hit.and_then(|hit| hit.source.as_deref());
        Self { index, id, found: Some(hit.is_some()), source, error: None }
    }
}

/// The index a name stands for, and the document in it.
async fn read(
    node: &Node,
    index: &str,
    id: &str,
    params: &Params,
    source: Source,
) -> ApiResult<(String, Option<Hit>)> {
    let max_staleness = max_staleness(node, params)?;
    let index = node.metastore.index_to_read(index, node.config.search.manifest_staleness).await?;
    let ids = vec![id.to_string()];
    let hit = node.search.documents(&index, ids, source.filter(), max_staleness).await?.remove(id);
    Ok((index.into_owned(), hit))
}

/// `GET /{index}/_doc/{id}`.
pub(super) async fn get(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    let source = Source::from_params(&params).unwrap_or_default();
    let (index, hit) = read(&node, &index, &id, &params, source).await?;
    let status = if hit.is_some() { StatusCode::OK } else { StatusCode::NOT_FOUND };
    Ok((status, Json(Document::new(&index, &id, hit.as_ref()))).into_response())
}

/// `GET /{index}/_source/{id}`: the document and nothing around it.
pub(super) async fn get_source(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    let source = Source::from_params(&params).unwrap_or_default();
    if !source.is_wanted() {
        return Err(ApiError(Error::invalid("[_source] cannot be [false] when it is all that is returned")));
    }
    let (index, hit) = read(&node, &index, &id, &params, source).await?;
    match hit.and_then(|hit| hit.source) {
        Some(source) => Ok(Json(source).into_response()),
        None => {
            let reason = format!("Document not found [{index}]/[{id}]");
            Err(Error::from(Problem::new(404, "resource_not_found_exception", reason)).into())
        }
    }
}

/// The text of an `_id`. Numbers are taken digit by digit: two that differ
/// must not become the same id by being rounded.
fn id_as_written(id: &RawValue) -> Result<String, Error> {
    match serde_json::from_str(id.get()) {
        Ok(Value::String(id)) => Ok(id),
        Ok(Value::Number(_)) => Ok(id.get().to_string()),
        _ => Err(Error::invalid(format!("invalid _id {id}"))),
    }
}

/// One of the documents an `_mget` asks for.
struct Wanted {
    index: Option<Arc<str>>,
    id: Option<String>,
    /// How much of it to return, if that is said for it alone.
    source: Option<Source>,
}

fn parse_mget(body: &[u8], default_index: Option<&str>) -> Result<Vec<Wanted>, Error> {
    type Object<'a> = HashMap<String, &'a RawValue>;
    let malformed = |e: serde_json::Error| Error::invalid(format!("malformed JSON body: {e}"));
    if body.len() > MAX_MGET_BYTES {
        let most = MAX_MGET_BYTES >> 20;
        return Err(Error::invalid(format!("the body of an [_mget] must not exceed {most} MiB")));
    }
    let body: Object<'_> = serde_json::from_slice(body).map_err(malformed)?;
    if let Some(other) = body.keys().find(|key| !matches!(key.as_str(), "docs" | "ids")) {
        return Err(Error::invalid(format!("[_mget] has no option [{other}]")));
    }
    let list = |name: &str| -> Result<Vec<&RawValue>, Error> {
        body.get(name).map_or(Ok(Vec::new()), |list| serde_json::from_str(list.get()).map_err(malformed))
    };
    let (ids, docs) = (list("ids")?, list("docs")?);
    let count = ids.len() + docs.len();
    if count > MAX_DOCUMENTS {
        let reason = format!("[_mget] returns at most {MAX_DOCUMENTS} documents, not {count}");
        return Err(Error::invalid(reason));
    }
    let default_index: Option<Arc<str>> = default_index.map(Arc::from);
    let mut wanted = Vec::with_capacity(count);
    for id in ids {
        wanted.push(Wanted { index: default_index.clone(), id: Some(id_as_written(id)?), source: None });
    }
    for document in docs {
        let document: Object<'_> = serde_json::from_str(document.get()).map_err(malformed)?;
        let mut next = Wanted { index: default_index.clone(), id: None, source: None };
        for (key, value) in document {
            match key.as_str() {
                _ if value.get() == "null" => {}
                "_index" => {
                    let name: String = serde_json::from_str(value.get()).map_err(malformed)?;
                    next.index = Some(name.into());
                }
                "_id" => next.id = Some(id_as_written(value)?),
                "_source" => {
                    let wanted = serde_json::from_str(value.get()).map_err(malformed)?;
                    next.source = Some(Source::from_json(&wanted)?);
                }
                // Says where a document is among the shards of an index.
                "routing" => {}
                other => {
                    let reason = format!("[{other}] is not supported for a document of [_mget]");
                    return Err(Error::invalid(reason));
                }
            }
        }
        wanted.push(next);
    }
    Ok(wanted)
}

/// The answer to a request that leaves out what it must not.
fn validation_failed(problems: &[String]) -> Error {
    let numbered = problems.iter().enumerate().map(|(i, problem)| format!(" {}: {problem};", i + 1));
    let reason = format!("Validation Failed:{}", numbered.collect::<String>());
    Problem::bad("action_request_validation_exception", reason).into()
}

/// All documents of an index of which the same is wanted.
struct Lookup {
    index: Arc<str>,
    source: Source,
    ids: Vec<String>,
}

async fn get_many(node: &Node, index: Option<&str>, params: &Params, body: &[u8]) -> ApiResult<Response> {
    let max_staleness = max_staleness(node, params)?;
    let default_source = Source::from_params(params).unwrap_or_default();
    let mut problems = Vec::new();
    let mut lookups: Vec<Lookup> = Vec::new();
    let mut known: HashMap<(Arc<str>, Option<String>), usize> = HashMap::new();
    let mut wanted = Vec::new();
    for (place, Wanted { index, id, source }) in parse_mget(body, index)?.into_iter().enumerate() {
        for (missing, what) in [(index.is_none(), "index"), (id.is_none(), "id")] {
            if missing {
                problems.push(format!("{what} is missing for doc {place}"));
            }
        }
        let (Some(index), Some(id)) = (index, id) else { continue };
        let same = (index.clone(), source.as_ref().map(|source| format!("{source:?}")));
        let lookup = *known.entry(same).or_insert_with(|| {
            let source = source.unwrap_or_else(|| default_source.clone());
            lookups.push(Lookup { index, source, ids: Vec::new() });
            lookups.len() - 1
        });
        lookups[lookup].ids.push(id.clone());
        wanted.push((lookup, id));
    }
    if !problems.is_empty() {
        return Err(validation_failed(&problems).into());
    }
    if wanted.is_empty() {
        return Err(validation_failed(&["no documents to get".into()]).into());
    }
    // Each is a search of its own.
    if lookups.len() > MAX_MSEARCH {
        return Err(ApiError(Error::invalid(format!(
            "[_mget] takes at most {MAX_MSEARCH} different combinations of [_index] and [_source], not {}",
            lookups.len()
        ))));
    }
    let indexes: Vec<Arc<str>> = lookups.iter().map(|lookup| lookup.index.clone()).collect();
    let searches = lookups.into_iter().map(|Lookup { index, source, mut ids }| async move {
        ids.sort_unstable();
        ids.dedup();
        let index = node.metastore.index_to_read(&index, node.config.search.manifest_staleness).await?;
        let hits = node.search.documents(&index, ids, source.filter(), max_staleness).await?;
        Ok((index.into_owned(), hits))
    });
    let mut found = Vec::with_capacity(indexes.len());
    let mut searches = futures::stream::iter(searches).buffered(LOOKUPS_AT_ONCE);
    while let Some(result) = searches.next().await {
        // Not to be mistaken for documents that do not exist.
        if let Err(error) = &result
            && classify(error).0.is_server_error()
        {
            return Err(ApiError(error.clone()));
        }
        found.push(result);
    }
    #[derive(Serialize)]
    struct Documents<'a> {
        docs: Vec<Document<'a>>,
    }
    let docs = wanted.iter().map(|(lookup, id)| match &found[*lookup] {
        Ok((index, hits)) => Document::new(index, id, hits.get(id)),
        Err(error) => {
            let error = Some(error_body(error));
            Document { index: &indexes[*lookup], id, found: None, source: None, error }
        }
    });
    let docs: Vec<Document<'_>> = docs.collect();
    // One document can be asked for many times.
    let bytes: usize = docs.iter().filter_map(|doc| doc.source).map(|source| source.get().len()).sum();
    if bytes > MAX_RETURNED_BYTES {
        return Err(ApiError(Error::invalid(format!(
            "[_mget] returns at most {} MiB, not {}; ask for fewer documents, or less of them as [_source]",
            MAX_RETURNED_BYTES >> 20,
            bytes >> 20
        ))));
    }
    Ok(Json(Documents { docs }).into_response())
}

/// `GET /_mget`.
pub(super) async fn mget_all(
    State(node): State<Node>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    get_many(&node, None, &params, &body).await
}

/// `GET /{index}/_mget`.
pub(super) async fn mget(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    get_many(&node, Some(&index), &params, &body).await
}

/// What became of one document that was to be written.
#[derive(Serialize)]
pub(super) struct Written {
    #[serde(rename = "_index")]
    pub index: String,
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'static str>,
    /// Said here only among others in the response to a `_bulk`.
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    get: Option<Updated>,
}

/// The document an update left.
#[derive(Serialize)]
struct Updated {
    found: bool,
    #[serde(rename = "_source")]
    source: Box<RawValue>,
}

impl Written {
    /// The HTTP status and the description of a result. `source` is how much
    /// to return of the document an update left.
    pub(super) fn new(index: String, item: ItemResult, source: &Source) -> Result<(StatusCode, Self), Error> {
        let (status, result) = match item.outcome {
            Outcome::Created => (StatusCode::CREATED, "created"),
            Outcome::Updated => (StatusCode::OK, "updated"),
            Outcome::Unchanged => (StatusCode::OK, "noop"),
            Outcome::Deleted => (StatusCode::OK, "deleted"),
            Outcome::Missing if item.error.is_none() => (StatusCode::NOT_FOUND, "not_found"),
            Outcome::Failed => {
                let why = item.error.map(|error| error.to_string()).unwrap_or_default();
                return Err(Error::Unavailable(why));
            }
            _ => return Err(item.error.unwrap_or_else(|| Error::internal("no reason given"))),
        };
        let source = item.source.map(|raw| source.of(raw)).transpose()?.flatten();
        let written = Self {
            index,
            id: item.id,
            result: Some(result),
            status: None,
            error: None,
            get: source.map(|source| Updated { found: true, source }),
        };
        Ok((status, written))
    }

    /// As one of the items of a `_bulk`.
    pub(super) fn item(index: String, item: ItemResult, source: &Source) -> Self {
        let id = item.id.clone();
        match Self::new(index.clone(), item, source) {
            Ok((status, written)) => Self { status: Some(status.as_u16()), ..written },
            Err(error) => Self::failed(index, Some(id), &error),
        }
    }

    /// An item of a `_bulk` that was not carried out.
    pub(super) fn failed(index: String, id: Option<String>, error: &Error) -> Self {
        Self {
            index,
            id: id.unwrap_or_default(),
            result: None,
            status: Some(classify(error).0.as_u16()),
            error: Some(describe(error).to_json()),
            get: None,
        }
    }
}

/// Carries out one operation and describes the result.
async fn write(
    node: &Node,
    may_create: MayCreate,
    index: String,
    params: &Params,
    input: DocInput,
    source: &Source,
) -> ApiResult<Response> {
    if let Some(id) = &input.id {
        check_id(id)?;
    }
    let index = node.index_to_write(&index, strict_flag(params, "require_alias")?.unwrap_or(false)).await?;
    let mut items = node.write(&index, vec![input], may_create.0).await?;
    let item = items.pop().ok_or_else(|| Error::internal("ingest returned no result"))?;
    let (status, written) = Written::new(index, item, source)?;
    Ok((status, Json(written)).into_response())
}

async fn index_one(
    node: &Node,
    may_create: MayCreate,
    (index, id): (String, Option<String>),
    params: &Params,
    create: bool,
    body: Bytes,
) -> ApiResult<Response> {
    let raw = String::from_utf8(body.to_vec()).map_err(|_| Error::invalid("document is not UTF-8"))?;
    let action = if create { Action::Create } else { Action::Index };
    write(node, may_create, index, params, DocInput { id, raw, action }, &Source::Nothing).await
}

pub(super) async fn index(
    State(node): State<Node>,
    may_create: MayCreate,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    // Without an id every document is new, so creating is all it can do.
    let create = wants_create(|name| params.get(name).cloned())?;
    index_one(&node, may_create, (index, None), &params, create, body).await
}

pub(super) async fn index_with_id(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    let create = wants_create(|name| params.get(name).cloned())?;
    index_one(&node, may_create, (index, Some(id)), &params, create, body).await
}

/// `PUT /{index}/_create/{id}`: only if there is no document with this id.
pub(super) async fn create(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    wants_create(|name| params.get(name).cloned())?;
    index_one(&node, may_create, (index, Some(id)), &params, true, body).await
}

/// `DELETE /{index}/_doc/{id}`.
pub(super) async fn delete(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    refuse_versions(|name| params.get(name).cloned())?;
    let input = DocInput { id: Some(id), action: Action::Delete, ..Default::default() };
    write(&node, may_create, index, &params, input, &Source::Nothing).await
}

/// `POST /{index}/_update/{id}`.
pub(super) async fn update(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    refuse_versions(|name| params.get(name).cloned())?;
    let body = std::str::from_utf8(&body).map_err(|_| Error::invalid("update is not UTF-8"))?;
    let (input, source) = parse_update(id, body, Source::from_params(&params))?;
    write(&node, may_create, index, &params, input, &source).await
}

const UPDATE_OPTIONS: &[&str] = &["doc", "upsert", "doc_as_upsert", "detect_noop", "_source"];

/// Parses the body of an update: the operation, and how much to return of
/// the document it leaves. The body has the last word on that; what was
/// said elsewhere is `source`.
pub(super) fn parse_update(
    id: String,
    body: &str,
    source: Option<Source>,
) -> Result<(DocInput, Source), Error> {
    let body: HashMap<String, &RawValue> =
        serde_json::from_str(body).map_err(|e| Error::invalid(format!("malformed update: {e}")))?;
    let mut source = source.unwrap_or(Source::Nothing);
    let (mut doc, mut upsert) = (None, None);
    let (mut doc_as_upsert, mut detect_noop) = (false, true);
    for (key, value) in body {
        let flag = || {
            serde_json::from_str::<bool>(value.get())
                .map_err(|_| Error::invalid(format!("[{key}] must be true or false")))
        };
        let object = || match value.get() {
            "null" => Ok(None),
            object if object.starts_with('{') => Ok(Some(object.to_string())),
            _ => Err(Error::invalid(format!("[{key}] must be a JSON object"))),
        };
        match key.as_str() {
            "doc" => doc = object()?,
            "upsert" => upsert = object()?,
            "doc_as_upsert" => doc_as_upsert = flag()?,
            "detect_noop" => detect_noop = flag()?,
            "_source" => {
                source = Source::from_json(&serde_json::from_str(value.get()).map_err(Error::internal)?)?;
            }
            "script" | "scripted_upsert" => {
                return Err(Error::invalid(format!(
                    "[{key}] is not supported; send changed fields as [doc]"
                )));
            }
            "if_seq_no" | "if_primary_term" => refuse_versions(|name| (name == key).then(String::new))?,
            other => {
                let differs = |known: &str| known.chars().zip(other.chars()).filter(|(a, b)| a != b).count();
                let close = |known: &&&str| known.len() == other.len() && differs(known) == 1;
                let hint = UPDATE_OPTIONS.iter().find(close).map(|known| format!(" did you mean [{known}]?"));
                let hint = hint.unwrap_or_default();
                return Err(Error::invalid(format!("[UpdateRequest] unknown field [{other}]{hint}")));
            }
        }
    }
    let raw = doc.ok_or_else(|| Error::invalid("an update needs the changed fields as [doc]"))?;
    let upsert = match upsert {
        _ if doc_as_upsert => Upsert::Changes,
        Some(document) => Upsert::Document(document),
        None => Upsert::No,
    };
    let update = Update { upsert, detect_noop, return_source: source.is_wanted() };
    Ok((DocInput { id: Some(id), raw, action: Action::Update(update) }, source))
}
