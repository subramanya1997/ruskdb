//! Single documents by `_id`: reading, writing, deleting and updating them.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use ruskdb_common::{Error, FieldMapping, Kind, Problem, Routing, java_text};
use ruskdb_ingest::{
    Action, DocInput, ItemResult, MAX_RETURNED_BYTES, Outcome, PRIMARY_TERM, Update, Upsert,
};
use ruskdb_search::{Hit, SourceFilter};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::bulk::token;
use super::conditions::{Operation, Versioning, check_id, validation_failed};
use super::error::{classify, describe, error_body};
use super::msearch::MAX_MSEARCH;
use super::options::strict_flag;
use super::{ApiError, ApiResult, settings};
use crate::Node;
use crate::auth::MayCreate;
use crate::counters::Count;
use crate::streams::{Goal, check_write};

pub(super) type Params = HashMap<String, String>;

/// Most documents one `_mget` may ask for.
const MAX_DOCUMENTS: usize = 10_000;
/// Largest body of an `_mget`. Several times what naming that many documents
/// takes.
const MAX_MGET_BYTES: usize = 16 << 20;
/// Searches one `_mget` runs at once.
const LOOKUPS_AT_ONCE: usize = 8;
/// Longest `_id` in bytes, as in Elasticsearch.
pub(super) const MAX_ID_BYTES: usize = 512;

/// Whether a write asks for the document to be created only.
fn wants_create(params: &Params) -> Result<Option<bool>, Error> {
    match params.get("op_type").map(|kind| kind.to_lowercase()).as_deref() {
        None => Ok(None),
        Some("index") => Ok(Some(false)),
        Some("create") => Ok(Some(true)),
        Some(_) => {
            let kind = &params["op_type"];
            Err(Error::invalid(format!("opType must be 'create' or 'index', found: [{kind}]")))
        }
    }
}

/// Whether the caller wants to be told that a write is visible at once. It
/// always is, on this node.
pub(super) fn forces_refresh(params: &Params) -> Result<bool, Error> {
    match params.get("refresh").map(String::as_str) {
        None | Some("false" | "wait_for") => Ok(false),
        Some("true" | "") => Ok(true),
        Some(other) => Err(Error::invalid(format!("Unknown value for refresh: [{other}]."))),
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

/// How old the node's knowledge of the index may be when reading a document.
fn max_staleness(node: &Node, params: &Params) -> Result<Duration, Error> {
    match params.get("realtime").map(String::as_str) {
        // Whatever has been acknowledged anywhere, which takes asking the
        // bucket whether there is anything new.
        None | Some("true" | "") => Ok(Duration::ZERO),
        Some("false") => Ok(node.config.search.manifest_staleness),
        Some(other) => Err(Error::invalid(format!(
            "Failed to parse value [{other}] as only [true] or [false] are allowed."
        ))),
    }
}

/// What is wanted of a document.
#[derive(Debug, Clone, Default)]
struct Reading {
    /// If nothing is said it depends on the rest.
    source: Option<Source>,
    /// Fields to return by themselves, of those the mapping says are to be
    /// stored.
    stored: Option<Vec<String>>,
    /// The version it has to have.
    version: Option<i64>,
    /// What it is to be found by, if not its id.
    routing: Option<String>,
}

impl Reading {
    fn from_params(params: &Params) -> Result<Self, Error> {
        let stored = params.get("stored_fields");
        let stored = stored.map(|names| names.split(',').map(|name| name.trim().to_string()).collect());
        let version = Versioning::read(|name| params.get(name).cloned())?.wanted();
        let routing = params.get("routing").filter(|routing| !routing.is_empty()).cloned();
        Ok(Self { source: Source::from_params(params), stored, version, routing })
    }

    /// The same with what is missing taken from `other`.
    fn or(self, other: &Self) -> Self {
        // Whoever names fields says what is to be returned.
        let source = match self.stored {
            Some(_) => self.source,
            None => self.source.or(other.source.clone()),
        };
        Self {
            source,
            stored: self.stored.or(other.stored.clone()),
            version: self.version,
            routing: self.routing.or(other.routing.clone()),
        }
    }

    /// Whether something that is kept besides the document is named.
    fn names(&self, metadata: &str) -> bool {
        self.stored.iter().flatten().any(|name| name == metadata)
    }

    fn stored(&self) -> impl Iterator<Item = &str> {
        self.stored.iter().flatten().map(String::as_str).filter(|name| !name.starts_with('_'))
    }

    /// How much of the document to return.
    fn source(&self) -> Source {
        let named = self.stored.as_ref().map(|_| self.names("_source"));
        match (&self.source, named) {
            (Some(source), _) => source.clone(),
            (None, Some(false)) => Source::Nothing,
            (None, _) => Source::Whole,
        }
    }

    /// How much of the document is needed for that.
    fn needs(&self) -> Source {
        if self.stored().next().is_some() { Source::Whole } else { self.source() }
    }
}

/// A document that was asked for.
#[derive(Default, Serialize)]
struct Document<'a> {
    #[serde(rename = "_index")]
    index: &'a str,
    #[serde(rename = "_id")]
    id: &'a str,
    #[serde(rename = "_version", skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    #[serde(rename = "_seq_no", skip_serializing_if = "Option::is_none")]
    seq_no: Option<u64>,
    #[serde(rename = "_primary_term", skip_serializing_if = "Option::is_none")]
    primary_term: Option<u64>,
    #[serde(rename = "_ignored", skip_serializing_if = "<[String]>::is_empty")]
    ignored: &'a [String],
    #[serde(rename = "_routing", skip_serializing_if = "Option::is_none")]
    routing: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    found: Option<bool>,
    #[serde(rename = "_source", skip_serializing_if = "Option::is_none")]
    source: Option<Cow<'a, RawValue>>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    fields: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "with_root")]
    error: Option<Error>,
}

fn with_root<S: Serializer>(error: &Option<Error>, serializer: S) -> Result<S::Ok, S::Error> {
    error.as_ref().map(error_body).serialize(serializer)
}

impl<'a> Document<'a> {
    fn new(
        node: &Node,
        index: &'a str,
        id: &'a str,
        hit: Option<&'a Hit>,
        reading: &Reading,
    ) -> Result<Self, Error> {
        let manifest = node.metastore.cached(index);
        let routing = manifest.as_ref().map(|manifest| Routing::of(&manifest.config));
        let given = reading.routing.as_deref();
        if let Some(routing) = &routing {
            routing.check(id, given)?;
        }
        let is_led_to = |hit: &&Hit| {
            let kept = hit.about.as_ref().and_then(|about| about.routing.as_deref());
            routing.as_ref().is_none_or(|routing| routing.leads_to(id, kept, given))
        };
        let Some(hit) = hit.filter(is_led_to) else {
            return Ok(Self { index, id, found: Some(false), ..Self::default() });
        };
        let about = hit.about.as_ref().ok_or_else(|| Error::internal("nothing known about a document"))?;
        if let Some(wanted) = reading.version.filter(|wanted| u64::try_from(*wanted) != Ok(about.version)) {
            let version = about.version;
            let why = format!("current version [{version}] is different than the one provided [{wanted}]");
            let uuid = manifest.map(|manifest| manifest.uuid.clone()).unwrap_or_default();
            return Err(ruskdb_ingest::conflict(index, &uuid, id, why));
        }
        let mut fields = Map::new();
        let mut source = hit.source.as_deref().map(Cow::Borrowed);
        if let (Some(raw), true) = (&hit.source, reading.stored().next().is_some()) {
            let parsed: Value = serde_json::from_str(raw.get()).map_err(Error::internal)?;
            for name in reading.stored() {
                let field = manifest.as_ref().and_then(|manifest| manifest.config.mapping.get(name));
                let Some(field) = field.filter(|field| field.flag("store", false)) else { continue };
                let mut values = Vec::new();
                stored_values(&parsed, name, field, &mut values);
                if !values.is_empty() {
                    fields.insert(name.to_string(), values.into());
                }
            }
            source = reading.source().of(raw.get().to_string())?.map(Cow::Owned);
        }
        Ok(Self {
            index: &hit.index,
            id,
            version: Some(about.version),
            seq_no: Some(about.seq_no),
            primary_term: Some(PRIMARY_TERM),
            ignored: if reading.names("_ignored") { &about.ignored } else { &[] },
            routing: about.routing.as_deref(),
            found: Some(true),
            source,
            fields,
            error: None,
        })
    }
}

/// Collects the values a document has for a field, the way they are stored.
fn stored_values(value: &Value, path: &str, field: &FieldMapping, out: &mut Vec<Value>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| stored_values(item, path, field, out)),
        Value::Object(object) if !path.is_empty() => {
            for (key, value) in object {
                let Some(rest) = path.strip_prefix(key.as_str()) else { continue };
                if let Some(rest) = rest.strip_prefix('.').or(rest.is_empty().then_some("")) {
                    stored_values(value, rest, field, out);
                }
            }
        }
        Value::Null | Value::Object(_) => {}
        _ if !path.is_empty() => {}
        value if matches!(field.kind, Kind::Text | Kind::Keyword) => out.push(java_text(value).into()),
        value => out.push(value.clone()),
    }
}

/// The index a name stands for, and the JSON of the document in it with its
/// version.
pub(super) async fn look_up(
    node: &Node,
    index: &str,
    id: &str,
    realtime: Option<&str>,
    routing: Option<String>,
    version: Option<i64>,
) -> Result<(String, Option<(u64, String)>), Error> {
    let params = realtime.map(|realtime| ("realtime".to_string(), realtime.to_string()));
    let (index, hit) = read(node, index, id, &params.into_iter().collect(), Source::Whole).await?;
    let reading = Reading { version, routing, ..Reading::default() };
    let document = Document::new(node, &index, id, hit.as_ref(), &reading)?;
    let found = document.version.zip(document.source.map(|source| source.get().to_string()));
    Ok((index, found))
}

/// The index a name stands for, and the document in it.
async fn read(
    node: &Node,
    index: &str,
    id: &str,
    params: &Params,
    source: Source,
) -> Result<(String, Option<Hit>), Error> {
    let max_staleness = max_staleness(node, params)?;
    let index = node.metastore.index_to_read(index, node.config.search.manifest_staleness).await?;
    let ids = vec![id.to_string()];
    let doing = node.doing(&index, None);
    let hit = node.search.documents(&index, ids, source.filter(), max_staleness).await?.remove(id);
    match &hit {
        Some(_) => doing.done(Count::Found, Count::FoundMicros, 1),
        None => doing.done(Count::Missing, Count::MissingMicros, 1),
    }
    Ok((index.into_owned(), hit))
}

/// `GET /{index}/_doc/{id}`.
pub(super) async fn get(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    let reading = Reading::from_params(&params)?;
    let (index, hit) = read(&node, &index, &id, &params, reading.needs()).await?;
    let document = Document::new(&node, &index, &id, hit.as_ref(), &reading)?;
    let status = if document.found == Some(true) { StatusCode::OK } else { StatusCode::NOT_FOUND };
    Ok((status, Json(document)).into_response())
}

/// `GET /{index}/_source/{id}`: the document and nothing around it.
pub(super) async fn get_source(
    State(node): State<Node>,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    let reading = Reading { stored: None, ..Reading::from_params(&params)? };
    if !reading.source().is_wanted() {
        return Err(ApiError(validation_failed(&["fetching source can not be disabled".into()])));
    }
    let (index, hit) = read(&node, &index, &id, &params, reading.source()).await?;
    // Not of another version than the caller asked for.
    let document = Document::new(&node, &index, &id, hit.as_ref(), &reading)?;
    match document.source {
        Some(source) => Ok(Json(source).into_response()),
        None => {
            let reason = format!("Document not found [{index}]/[{id}]");
            Err(Error::from(Problem::new(404, "resource_not_found_exception", reason)).into())
        }
    }
}

/// The text of an `_id`. Numbers are taken digit by digit: two that differ
/// must not become the same id by being rounded.
fn id_as_written(id: &RawValue) -> Option<String> {
    match serde_json::from_str(id.get()) {
        Ok(Value::String(id)) => Some(id),
        Ok(Value::Number(_)) => Some(id.get().to_string()),
        _ => None,
    }
}

/// One of the documents an `_mget` asks for.
struct Wanted {
    index: Option<Arc<str>>,
    id: Option<String>,
    /// What is said for it alone.
    reading: Reading,
}

fn parse_mget(body: &[u8], default_index: Option<&str>) -> Result<Vec<Wanted>, Error> {
    type Object<'a> = HashMap<String, &'a RawValue>;
    let malformed = |e: serde_json::Error| Error::invalid(format!("malformed JSON body: {e}"));
    if body.len() > MAX_MGET_BYTES {
        let most = MAX_MGET_BYTES >> 20;
        return Err(Error::invalid(format!("the body of an [_mget] must not exceed {most} MiB")));
    }
    if body.trim_ascii().is_empty() {
        let reason = "request body or source parameter is required";
        return Err(Problem::bad("parse_exception", reason).into());
    }
    let body: Object<'_> = serde_json::from_slice(body).map_err(malformed)?;
    if let Some((other, value)) = body.iter().find(|(key, _)| !matches!(key.as_str(), "docs" | "ids")) {
        let found = serde_json::from_str(value.get()).map_err(malformed)?;
        let reason = format!("unknown key [{other}] for a {}, expected [docs] or [ids]", token(&found));
        return Err(Problem::bad("parsing_exception", reason).into());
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
        let id =
            id_as_written(id).ok_or_else(|| Error::invalid("ids array element should only contain ids"))?;
        wanted.push(Wanted { index: default_index.clone(), id: Some(id), reading: Reading::default() });
    }
    for document in docs {
        let odd = || Error::invalid("docs array element should include an object");
        let document: Object<'_> = serde_json::from_str(document.get()).map_err(|_| odd())?;
        let mut next = Wanted { index: default_index.clone(), id: None, reading: Reading::default() };
        let text = |name: &str| {
            let value: Value = serde_json::from_str(document.get(name)?.get()).ok()?;
            Some(value.as_str().map_or_else(|| value.to_string(), str::to_owned))
        };
        next.reading.version = Versioning::read(text)?.wanted();
        next.reading.routing = text("routing").filter(|routing| !routing.is_empty() && routing != "null");
        for (key, value) in document {
            match key.as_str() {
                _ if value.get() == "null" => {}
                "_index" => {
                    let name: String = serde_json::from_str(value.get()).map_err(malformed)?;
                    next.index = Some(name.into());
                }
                "_id" => next.id = Some(id_as_written(value).ok_or_else(odd)?),
                "_source" => {
                    let wanted = serde_json::from_str(value.get()).map_err(malformed)?;
                    next.reading.source = Some(Source::from_json(&wanted)?);
                }
                "stored_fields" => {
                    let names: Value = serde_json::from_str(value.get()).map_err(malformed)?;
                    let names = match names {
                        Value::Array(names) => names,
                        name => vec![name],
                    };
                    let names = names.iter().map(java_text);
                    next.reading.stored = Some(names.collect());
                }
                "version" | "version_type" | "routing" => {}
                other => {
                    let reason = format!("failed to parse multi get request. unknown field [{other}]");
                    return Err(Problem::bad("parse_exception", reason).into());
                }
            }
        }
        wanted.push(next);
    }
    Ok(wanted)
}

/// All documents of an index of which the same is wanted.
struct Lookup {
    index: Arc<str>,
    source: Source,
    ids: Vec<String>,
}

async fn get_many(node: &Node, index: Option<&str>, params: &Params, body: &[u8]) -> ApiResult<Response> {
    let max_staleness = max_staleness(node, params)?;
    let all = Reading::from_params(params)?;
    let mut problems = Vec::new();
    let mut lookups: Vec<Lookup> = Vec::new();
    let mut known: HashMap<(Arc<str>, String), usize> = HashMap::new();
    let mut wanted = Vec::new();
    for (place, Wanted { index, id, reading }) in parse_mget(body, index)?.into_iter().enumerate() {
        for (missing, what) in [(index.is_none(), "index"), (id.is_none(), "id")] {
            if missing {
                problems.push(format!("{what} is missing for doc {place}"));
            }
        }
        let (Some(index), Some(id)) = (index, id) else { continue };
        let reading = reading.or(&all);
        let source = reading.needs();
        let lookup = *known.entry((index.clone(), format!("{source:?}"))).or_insert_with(|| {
            lookups.push(Lookup { index, source, ids: Vec::new() });
            lookups.len() - 1
        });
        lookups[lookup].ids.push(id.clone());
        wanted.push((lookup, id, reading));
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
        let (doing, asked) = (node.doing(&index, None), ids.len());
        let hits = node.search.documents(&index, ids, source.filter(), max_staleness).await?;
        doing.done(Count::Found, Count::FoundMicros, hits.len() as u64);
        // Looked for in the same time.
        doing.count(Count::Missing, asked.saturating_sub(hits.len()) as u64);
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
    let docs = wanted.iter().map(|(lookup, id, reading)| {
        let document = match &found[*lookup] {
            Ok((index, hits)) => Document::new(node, index, id, hits.get(id), reading),
            Err(error) => Err(error.clone()),
        };
        document.unwrap_or_else(|error| Document {
            index: &indexes[*lookup],
            id,
            error: Some(error),
            ..Document::default()
        })
    });
    let docs: Vec<Document<'_>> = docs.collect();
    // One document can be asked for many times.
    let bytes: usize =
        docs.iter().filter_map(|doc| doc.source.as_ref()).map(|source| source.get().len()).sum();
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
    pub id: Option<String>,
    #[serde(rename = "_version", skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    forced_refresh: bool,
    #[serde(rename = "_shards", skip_serializing_if = "Option::is_none")]
    shards: Option<Shards>,
    #[serde(rename = "_seq_no", skip_serializing_if = "Option::is_none")]
    seq_no: Option<u64>,
    #[serde(rename = "_primary_term", skip_serializing_if = "Option::is_none")]
    primary_term: Option<u64>,
    /// Said here only among others in the response to a `_bulk`.
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Problem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    get: Option<Updated>,
}

/// On how many copies of a shard something was done.
#[derive(Serialize)]
struct Shards {
    total: u64,
    successful: u64,
    failed: u64,
}

/// The document an update left.
#[derive(Serialize)]
struct Updated {
    #[serde(rename = "_seq_no")]
    seq_no: u64,
    #[serde(rename = "_primary_term")]
    primary_term: u64,
    found: bool,
    #[serde(rename = "_source")]
    source: Box<RawValue>,
}

/// What the description of a result depends on besides the result.
#[derive(Clone, Copy)]
pub(super) struct Telling {
    pub forced_refresh: bool,
    /// Copies the index is said to have of its data. How many there are is up
    /// to the bucket.
    pub copies: u64,
}

impl Telling {
    pub(super) fn of(node: &Node, index: &str, forced_refresh: bool) -> Self {
        let manifest = node.metastore.cached(index);
        Self {
            forced_refresh,
            copies: 1 + manifest.map_or(1, |manifest| settings::replicas(&manifest.config)),
        }
    }
}

impl Written {
    /// The HTTP status and the description of a result. `source` is how much
    /// to return of the document an update left.
    fn new(
        index: String,
        item: ItemResult,
        source: &Source,
        telling: Telling,
    ) -> Result<(StatusCode, Self), Error> {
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
        // Nothing has been done anywhere if there was nothing to change.
        let done = u64::from(item.outcome != Outcome::Unchanged);
        let seq_no = item.seq_no;
        let written = Self {
            index,
            id: Some(item.id),
            version: Some(item.version),
            result: Some(result),
            forced_refresh: telling.forced_refresh && done == 1,
            shards: Some(Shards { total: telling.copies * done, successful: done, failed: 0 }),
            seq_no: Some(seq_no),
            primary_term: Some(PRIMARY_TERM),
            status: None,
            error: None,
            get: source.map(|source| Updated { seq_no, primary_term: PRIMARY_TERM, found: true, source }),
        };
        Ok((status, written))
    }

    /// As one of the items of a `_bulk`.
    pub(super) fn item(index: String, item: ItemResult, source: &Source, telling: Telling) -> Self {
        let id = item.id.clone();
        match Self::new(index.clone(), item, source, telling) {
            Ok((status, written)) => Self { status: Some(status.as_u16()), ..written },
            Err(error) => Self::failed(index, Some(id), &error),
        }
    }

    /// An item of a `_bulk` that was not carried out.
    pub(super) fn failed(index: String, id: Option<String>, error: &Error) -> Self {
        Self {
            index,
            id,
            version: None,
            result: None,
            forced_refresh: false,
            shards: None,
            seq_no: None,
            primary_term: None,
            status: Some(classify(error).0.as_u16()),
            error: Some(describe(error)),
            get: None,
        }
    }
}

/// Carries out one operation and describes the result. `params` says under
/// which condition.
async fn write(
    node: &Node,
    may_create: MayCreate,
    index: String,
    params: &Params,
    mut input: DocInput,
    source: &Source,
) -> ApiResult<Response> {
    let forced_refresh = forces_refresh(params)?;
    let mut problems = Vec::new();
    add_options(&mut input, |name| params.get(name).cloned(), &mut problems)?;
    if !problems.is_empty() {
        return Err(validation_failed(&problems).into());
    }
    let goal = Goal {
        require_alias: strict_flag(params, "require_alias")?.unwrap_or(false),
        require_data_stream: strict_flag(params, "require_data_stream")?.unwrap_or(false),
    };
    let creates = may_create.0 && input.action == Action::Create;
    let to = node.index_to_write(&index, goal, creates).await?;
    if let Some(within) = &to.within {
        check_write(within, &input)?;
    }
    let index = to.index.into_owned();
    let mut items = node.write(&index, vec![input], may_create.0).await?;
    let item = items.pop().ok_or_else(|| Error::internal("ingest returned no result"))?;
    let telling = Telling::of(node, &index, forced_refresh);
    let (status, written) = Written::new(index, item, source, telling)?;
    Ok((status, Json(written)).into_response())
}

/// Adds to an operation what the options of the request, looked up with
/// `option`, say about its condition and its routing. What is wrong with
/// them is added to `problems`.
pub(super) fn add_options(
    input: &mut DocInput,
    option: impl Fn(&str) -> Option<String>,
    problems: &mut Vec<String>,
) -> Result<(), Error> {
    let retries = option("retry_on_conflict").is_some_and(|times| times != "0");
    let operation = match &input.action {
        Action::Index => Operation::Index,
        Action::Create => Operation::Create,
        Action::Delete => Operation::Delete,
        Action::Update(update) => Operation::Update { upsert: update.upsert != Upsert::No, retries },
    };
    let id = input.id.as_deref();
    let versioning = Versioning::read(&option)?;
    check_id(id, operation, problems)?;
    input.condition = versioning.condition(operation, id.is_some(), problems);
    input.routing = option("routing").or_else(|| option("_routing")).filter(|routing| !routing.is_empty());
    Ok(())
}

async fn index_one(
    node: &Node,
    may_create: MayCreate,
    index: String,
    id: Option<String>,
    create: bool,
    params: &Params,
    body: Bytes,
) -> ApiResult<Response> {
    let raw = String::from_utf8(body.to_vec()).map_err(|_| Error::invalid("document is not UTF-8"))?;
    let action = if create { Action::Create } else { Action::Index };
    let input = DocInput { id, raw, action, ..Default::default() };
    write(node, may_create, index, params, input, &Source::Nothing).await
}

pub(super) async fn index(
    State(node): State<Node>,
    may_create: MayCreate,
    Path(index): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    // Without an id every document is new.
    let create = wants_create(&params)?.unwrap_or(true);
    index_one(&node, may_create, index, None, create, &params, body).await
}

pub(super) async fn index_with_id(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    let create = wants_create(&params)?.unwrap_or(false);
    index_one(&node, may_create, index, Some(id), create, &params, body).await
}

/// `PUT /{index}/_create/{id}`: only if there is no document with this id.
pub(super) async fn create(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    index_one(&node, may_create, index, Some(id), true, &params, body).await
}

/// `DELETE /{index}/_doc/{id}`.
pub(super) async fn delete(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    let input = DocInput { id: Some(id), action: Action::Delete, ..Default::default() };
    write(&node, may_create, index, &params, input, &Source::Nothing).await
}

/// `POST /{index}/_update/{id}`.
pub(super) async fn update(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(mut params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    let body = std::str::from_utf8(&body).map_err(|_| Error::invalid("update is not UTF-8"))?;
    let UpdateBody { input, source, condition } = parse_update(id, body, Source::from_params(&params))?;
    params.extend(condition);
    write(&node, may_create, index, &params, input, &source).await
}

/// The body of an update.
pub(super) struct UpdateBody {
    pub input: DocInput,
    /// How much to return of the document it leaves.
    pub source: Source,
    /// Options about the condition, which may be given here too.
    pub condition: Vec<(String, String)>,
}

const UPDATE_OPTIONS: &[&str] = &["doc", "upsert", "doc_as_upsert", "detect_noop", "_source"];

/// Parses the body of an update. It has the last word on how much of the
/// document to return; what was said elsewhere is `source`.
pub(super) fn parse_update(id: String, body: &str, source: Option<Source>) -> Result<UpdateBody, Error> {
    let body: HashMap<String, &RawValue> =
        serde_json::from_str(body).map_err(|e| Error::invalid(format!("malformed update: {e}")))?;
    let mut source = source.unwrap_or(Source::Nothing);
    let (mut doc, mut upsert) = (None, None);
    let (mut doc_as_upsert, mut detect_noop) = (false, true);
    let mut condition = Vec::new();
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
            "if_seq_no" | "if_primary_term" => {
                condition.push((key, value.get().trim_matches('"').to_string()));
            }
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
    let input = DocInput { id: Some(id), raw, action: Action::Update(update), ..Default::default() };
    Ok(UpdateBody { input, source, condition })
}
