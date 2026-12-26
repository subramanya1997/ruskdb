//! Single documents by `_id`: reading, writing, deleting and updating them.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use ruskdb_common::{Error, Problem, Routing, java_text};
use ruskdb_ingest::{
    Action, DocInput, Finished, ItemResult, MAX_RETURNED_BYTES, Outcome, PRIMARY_TERM, Unfinished, Upsert,
};
use ruskdb_search::{Hit, Returned, SourceFilter};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::bulk::token;
use super::conditions::{Operation, Versioning, check_id, check_pipeline, validation_failed};
use super::error::{classify, describe, error_body};
use super::msearch::MAX_MSEARCH;
use super::options::{strict_flag, unrecognized};
use super::update_body::parse_update;
use super::{ApiError, ApiResult, scripts, settings};
use crate::Node;
use crate::auth::MayCreate;
use crate::counters::Count;
use crate::pipelines::{Arrived, End, Failure, Plan, Sent};
use crate::streams::{Goal, Kept, Purpose, Refused, admit, may_be_logs, routed, with_suppressed};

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
    pub(super) fn from_params(params: &Params) -> Result<Option<Self>, Error> {
        let names = |names: &String| {
            let names = names.split(',').map(str::trim).filter(|name| !name.is_empty());
            names.map(str::to_owned).collect()
        };
        let (all, includes, excludes) =
            (params.get("_source"), params.get("_source_includes"), params.get("_source_excludes"));
        let exclude_vectors = params.get("_source_exclude_vectors");
        if all.or(includes).or(excludes).or(exclude_vectors).is_none() {
            return Ok(None);
        }
        let exclude_vectors = strict_flag(params, "_source_exclude_vectors")?;
        let named = match all.map(String::as_str) {
            Some("false") => return Ok(Some(Self::Nothing)),
            None | Some("true" | "") => None,
            Some(_) => all,
        };
        let filter = SourceFilter {
            includes: includes.or(named).map(names).unwrap_or_default(),
            excludes: excludes.map(names).unwrap_or_default(),
            exclude_vectors,
            ..SourceFilter::default()
        };
        Ok(Some(if filter == SourceFilter::default() { Self::Whole } else { Self::Fields(filter) }))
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

    /// What an update returns of the document it has made.
    fn of_updated(&self, raw: String) -> Result<Option<Box<RawValue>>, Error> {
        match self {
            Self::Nothing => Ok(None),
            Self::Whole => RawValue::from_string(raw).map(Some).map_err(Error::internal),
            Self::Fields(filter) => {
                SourceFilter { across: true, ..filter.clone() }.apply_to_text(&raw).map(Some)
            }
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
        Ok(Self { source: Source::from_params(params)?, stored, version, routing })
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

    /// The fields that are named. Patterns are none here.
    fn stored(&self) -> impl Iterator<Item = &String> {
        self.stored.iter().flatten().filter(|name| !name.starts_with('_') && !name.contains('*'))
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
    source: Option<&'a RawValue>,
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
            routing.check_known(id)?;
        }
        let is_led_to = |hit: &&Hit| {
            let kept = hit.about.as_ref().and_then(|about| about.routing.as_deref());
            routing.as_ref().is_none_or(|routing| routing.leads_to(id, kept, given))
        };
        let Some(hit) = hit.filter(is_led_to) else {
            return Ok(Self { index, id, found: Some(false), ..Self::default() });
        };
        let about = hit.about.as_ref().ok_or_else(|| Error::internal("nothing known about a document"))?;
        let tells = manifest.as_ref().is_none_or(|manifest| !manifest.config.hides_numbers());
        if let Some(wanted) = reading.version.filter(|wanted| u64::try_from(*wanted) != Ok(about.version)) {
            let version = about.version;
            let why = format!("current version [{version}] is different than the one provided [{wanted}]");
            let uuid = manifest.map(|manifest| manifest.uuid.clone()).unwrap_or_default();
            return Err(ruskdb_ingest::conflict(index, &uuid, id, why));
        }
        // Other readers of the same document may have wanted other fields.
        let wanted = reading.stored().filter_map(|name| hit.fields.get_key_value(name));
        let fields = wanted.map(|(name, values)| (name.clone(), values.clone())).collect();
        Ok(Self {
            index: &hit.index,
            id,
            version: Some(about.version),
            seq_no: tells.then_some(about.seq_no),
            primary_term: tells.then_some(PRIMARY_TERM),
            ignored: if reading.names("_ignored") { &about.ignored } else { &[] },
            // One that is in a column only is for searches.
            routing: match routing.is_some_and(|routing| routing.has_column()) {
                true => None,
                false => about.routing.as_deref(),
            },
            found: Some(true),
            source: hit.source.as_deref(),
            fields,
            error: None,
        })
    }
}

/// A document as its index has it.
pub(super) struct Found {
    pub version: u64,
    /// Its JSON, as far as the index keeps that.
    pub source: Option<String>,
    /// The values of fields that are stored by themselves.
    pub stored: Map<String, Value>,
}

/// The index a name stands for, and the document in it.
pub(super) async fn look_up(
    node: &Node,
    index: &str,
    id: &str,
    realtime: Option<&str>,
    routing: Option<String>,
    version: Option<i64>,
) -> Result<(String, Option<Found>), Error> {
    let params = realtime.map(|realtime| ("realtime".to_string(), realtime.to_string()));
    let params = params.into_iter().collect();
    let mut reading = Reading { version, routing, ..Reading::default() };
    let stored = vec!["*".into()];
    let (index, hit) = read(node, index, id, &params, Source::Whole, stored, &mut reading.routing).await?;
    let document = Document::new(node, &index, id, hit.as_ref(), &reading)?;
    let source = document.source.map(|source| source.get().to_string());
    let found = document.version.map(|version| (version, source));
    let stored = hit.map(|hit| hit.fields).unwrap_or_default();
    Ok((index, found.map(|(version, source)| Found { version, source, stored })))
}

/// The index a name stands for, and the document in it. An alias may have a
/// say in the routing.
async fn read(
    node: &Node,
    name: &str,
    id: &str,
    params: &Params,
    source: Source,
    stored: Vec<String>,
    routing: &mut Option<String>,
) -> Result<(String, Option<Hit>), Error> {
    let max_staleness = max_staleness(node, params)?;
    let index = node.metastore.index_to_read(name, node.config.search.manifest_staleness).await?;
    let own = node.metastore.routing_of(name, node.config.search.manifest_staleness).await?;
    *routing = routed(name, own.as_ref(), routing.take())?;
    let ids = vec![id.to_string()];
    let doing = node.doing(&index, None);
    let force_synthetic_source = strict_flag(params, "force_synthetic_source")?.unwrap_or(false);
    let returned = Returned { source: source.filter(), stored, force_synthetic_source };
    let found = node.search.documents_with(&index, ids, returned, max_staleness).await;
    let hit = found?.remove(id);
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
    let mut reading = Reading::from_params(&params)?;
    let (source, stored) = (reading.source(), reading.stored().cloned().collect());
    let (index, hit) = read(&node, &index, &id, &params, source, stored, &mut reading.routing).await?;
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
    let mut reading = Reading { stored: None, ..Reading::from_params(&params)? };
    if !reading.source().is_wanted() {
        return Err(ApiError(validation_failed(&["fetching source can not be disabled".into()])));
    }
    let source = reading.source();
    let (index, hit) = read(&node, &index, &id, &params, source, Vec::new(), &mut reading.routing).await?;
    // Not of another version than the caller asked for.
    let document = Document::new(&node, &index, &id, hit.as_ref(), &reading)?;
    match document.source {
        Some(source) => Ok(Json(source).into_response()),
        None => {
            let what = if document.found == Some(true) { "Source" } else { "Document" };
            let reason = format!("{what} not found [{index}]/[{id}]");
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
    /// What any of them is asked for.
    stored: BTreeSet<String>,
}

async fn get_many(node: &Node, index: Option<&str>, params: &Params, body: &[u8]) -> ApiResult<Response> {
    let max_staleness = max_staleness(node, params)?;
    let force_synthetic_source = strict_flag(params, "force_synthetic_source")?.unwrap_or(false);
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
        let source = reading.source();
        let lookup = *known.entry((index.clone(), format!("{source:?}"))).or_insert_with(|| {
            lookups.push(Lookup { index, source, ids: Vec::new(), stored: BTreeSet::new() });
            lookups.len() - 1
        });
        lookups[lookup].ids.push(id.clone());
        lookups[lookup].stored.extend(reading.stored().cloned());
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
    let searches = lookups.into_iter().map(|Lookup { index, source, mut ids, stored }| async move {
        ids.sort_unstable();
        ids.dedup();
        let name = index;
        let index = node.metastore.index_to_read(&name, node.config.search.manifest_staleness).await?;
        let own = node.metastore.routing_of(&name, node.config.search.manifest_staleness).await?;
        let (doing, asked) = (node.doing(&index, None), ids.len());
        let stored = stored.into_iter().collect();
        let returned = Returned { source: source.filter(), stored, force_synthetic_source };
        let hits = node.search.documents_with(&index, ids, returned, max_staleness).await?;
        doing.done(Count::Found, Count::FoundMicros, hits.len() as u64);
        // Looked for in the same time.
        doing.count(Count::Missing, asked.saturating_sub(hits.len()) as u64);
        Ok((index.into_owned(), own, hits))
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
    let docs = wanted.iter_mut().map(|(lookup, id, reading)| {
        // An index that is not there is told by the name that was given.
        let mut index = &*indexes[*lookup];
        let document = match &found[*lookup] {
            Ok((own_name, own, hits)) => {
                let routing = routed(index, own.as_ref(), reading.routing.take());
                index = own_name;
                routing.and_then(|routing| {
                    reading.routing = routing;
                    Document::new(node, index, id, hits.get(id), reading)
                })
            }
            Err(error) => Err(error.clone()),
        };
        document.unwrap_or_else(|error| Document { index, id, error: Some(error), ..Document::default() })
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
    version: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    forced_refresh: bool,
    #[serde(rename = "_shards", skip_serializing_if = "Option::is_none")]
    shards: Option<Shards>,
    #[serde(rename = "_seq_no", skip_serializing_if = "Option::is_none")]
    seq_no: Option<i64>,
    #[serde(rename = "_primary_term", skip_serializing_if = "Option::is_none")]
    primary_term: Option<u64>,
    /// Those that ran over it, if a `_bulk` asks for them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_pipelines: Option<Vec<String>>,
    /// Said here only among others in the response to a `_bulk`.
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    /// What the failure store of a data stream had to do with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_store: Option<&'static str>,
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
#[derive(Default, Serialize)]
struct Updated {
    #[serde(rename = "_seq_no", skip_serializing_if = "Option::is_none")]
    seq_no: Option<i64>,
    #[serde(rename = "_primary_term", skip_serializing_if = "Option::is_none")]
    primary_term: Option<u64>,
    found: bool,
    #[serde(rename = "_source", skip_serializing_if = "Option::is_none")]
    source: Option<Box<RawValue>>,
}

/// What the description of a result depends on besides the result.
#[derive(Clone, Copy)]
pub(super) struct Telling {
    pub forced_refresh: bool,
    /// Copies the index is said to have of its data. How many there are is up
    /// to the bucket.
    pub copies: u64,
    /// Whether it keeps the sequence numbers of its documents to itself.
    pub hides_numbers: bool,
}

impl Telling {
    pub(super) fn of(node: &Node, index: &str, forced_refresh: bool) -> Self {
        let manifest = node.metastore.cached(index);
        Self {
            forced_refresh,
            hides_numbers: manifest.as_ref().is_some_and(|manifest| manifest.config.hides_numbers()),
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
            Outcome::Unchanged | Outcome::Declined => (StatusCode::OK, "noop"),
            Outcome::Deleted => (StatusCode::OK, "deleted"),
            Outcome::Missing if item.error.is_none() => (StatusCode::NOT_FOUND, "not_found"),
            Outcome::Failed => {
                let why = item.error.map(|error| error.to_string()).unwrap_or_default();
                return Err(Error::Unavailable(why));
            }
            _ => return Err(item.error.unwrap_or_else(|| Error::internal("no reason given"))),
        };
        let left = item.source.map(|raw| source.of_updated(raw)).transpose()?.flatten();
        // Nothing has been done anywhere if there was nothing to change.
        let done = u64::from(!matches!(item.outcome, Outcome::Unchanged | Outcome::Declined));
        // These say that there is no document and has not been one.
        let (version, seq_no, primary_term) = match item.outcome {
            Outcome::Declined => (-1, -2, 0),
            _ if telling.hides_numbers => (signed(item.version), -2, 0),
            _ => (signed(item.version), signed(item.seq_no), PRIMARY_TERM),
        };
        let updated =
            |source| Updated { seq_no: Some(seq_no), primary_term: Some(primary_term), found: true, source };
        let get = match item.outcome {
            Outcome::Declined => Some(Updated::default()),
            // Only an update asks for something in return. All of the document
            // is not told once it is gone, but what is picked of it is.
            Outcome::Deleted if source.is_wanted() => {
                Some(updated(left.filter(|_| matches!(source, Source::Fields(_)))))
            }
            _ => left.map(|left| updated(Some(left))),
        };
        let written = Self {
            index,
            id: Some(item.id),
            version: Some(version),
            result: Some(result),
            forced_refresh: telling.forced_refresh && done == 1,
            shards: Some(Shards { total: telling.copies * done, successful: done, failed: 0 }),
            seq_no: Some(seq_no),
            primary_term: Some(primary_term),
            executed_pipelines: None,
            status: None,
            failure_store: None,
            error: None,
            get,
        };
        Ok((status, written))
    }

    /// A document that a pipeline has dropped. The numbers say that there is
    /// none, and tell whether it was to be a new one.
    pub(super) fn dropped(index: String, id: Option<String>, action: &Action) -> Self {
        Self {
            index,
            id: Some(id.unwrap_or_else(no_id)),
            version: Some(if *action == Action::Create { -4 } else { -3 }),
            result: Some("noop"),
            forced_refresh: false,
            shards: Some(Shards { total: 0, successful: 0, failed: 0 }),
            seq_no: Some(-2),
            primary_term: Some(0),
            executed_pipelines: None,
            status: None,
            failure_store: None,
            error: None,
            get: None,
        }
    }

    /// The same as one of the items of a `_bulk`.
    pub(super) fn dropped_item(index: String, id: Option<String>, action: &Action) -> Self {
        Self { status: Some(StatusCode::OK.as_u16()), ..Self::dropped(index, id, action) }
    }

    /// As one of the items of a `_bulk`.
    pub(super) fn item(index: String, item: ItemResult, source: &Source, telling: Telling) -> Self {
        // It may have been left to the index to choose one.
        let id = Some(item.id.clone()).filter(|id| !id.is_empty());
        match Self::new(index.clone(), item, source, telling) {
            Ok((status, written)) => Self { status: Some(status.as_u16()), ..written },
            Err(error) => Self::failed(index, id, &error),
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
            executed_pipelines: None,
            status: Some(classify(error).0.as_u16()),
            failure_store: None,
            error: Some(describe(error)),
            get: None,
        }
    }

    /// The same after the failure store of the data stream had its turn.
    pub(super) fn after(self, error: &Error, kept: Kept, telling: impl FnOnce(&str) -> Telling) -> Self {
        match kept {
            Kept::No => self,
            Kept::NotEnabled => Self { failure_store: Some("not_enabled"), ..self },
            Kept::Failed(why) => {
                Self { failure_store: Some("failed"), error: Some(with_suppressed(error, &why)), ..self }
            }
            Kept::In(index, item) => {
                let telling = telling(&index);
                Self { failure_store: Some("used"), ..Self::item(index, item, &Source::Nothing, telling) }
            }
        }
    }
}

/// What stands for the `_id` of a document that would have got one.
pub(super) fn no_id() -> String {
    "auto-generated".into()
}

/// Carries out one operation and describes the result. `params` says under
/// which condition. `more_problems` is what is wrong with its body.
async fn write(
    node: &Node,
    may_create: MayCreate,
    index: String,
    params: &Params,
    mut input: DocInput,
    more_problems: Vec<String>,
    source: &Source,
) -> ApiResult<Response> {
    if may_be_logs(&index) {
        node.log_streams().await?.check(&index, &input, params.keys().map(String::as_str), None)?;
    }
    let forced_refresh = forces_refresh(params)?;
    let mut problems = Vec::new();
    let pipeline = params.get("pipeline").map(String::as_str);
    check_pipeline(pipeline, &mut problems);
    add_options(&mut input, |name| params.get(name).cloned(), more_problems, &mut problems)?;
    if !problems.is_empty() {
        return Err(validation_failed(&problems).into());
    }
    scripts::supply(node, std::iter::once(&mut input)).await?;
    let goal = Goal {
        require_alias: strict_flag(params, "require_alias")?.unwrap_or(false),
        require_data_stream: strict_flag(params, "require_data_stream")?.unwrap_or(false),
    };
    let telling = |index: &str| Telling::of(node, index, forced_refresh);
    // What an update leaves goes through pipelines once that is known.
    let mut finishing = None;
    if let Action::Update(update) = &mut input.action {
        finishing = node.finish_updates(&index).await?;
        update.finish = finishing.as_ref().map(|finishing| finishing.finish.clone());
    }
    let mut left = match carry_out(node, may_create, index.clone(), pipeline, goal, input).await? {
        Left::Dropped(dropped) => return Ok((StatusCode::OK, Json(dropped)).into_response()),
        Left::Written(index, item) => (index, item),
        Left::Kept(index, item) => {
            let telling = telling(&index);
            let (status, mut written) = Written::new(index, item, &Source::Nothing, telling)?;
            written.failure_store = Some("used");
            return Ok((status, Json(written)).into_response());
        }
    };
    // The answer has what the update has made of the document, and not what
    // the pipelines have made of that.
    let finished = finishing.and_then(|finishing| finishing.last());
    if let Some((Unfinished { id, routing, raw, replaces }, finished)) = finished {
        match (finished, left.1.outcome) {
            (Finished::Nothing, Outcome::Unchanged | Outcome::Declined) => {
                let action = if replaces { Action::Index } else { Action::Create };
                let mut dropped = Written::dropped(left.0, Some(id), &action);
                dropped.get = source.of_updated(raw)?.map(|source| Updated {
                    found: true,
                    source: Some(source),
                    ..Updated::default()
                });
                return Ok((StatusCode::OK, Json(dropped)).into_response());
            }
            (Finished::Elsewhere, Outcome::Declined) => {
                let source = source.is_wanted().then(|| raw.clone());
                let input =
                    DocInput { id: Some(id), routing, raw, action: Action::Create, ..DocInput::default() };
                match carry_out(node, may_create, index, None, goal, input).await? {
                    Left::Dropped(dropped) => return Ok((StatusCode::OK, Json(dropped)).into_response()),
                    Left::Written(index, item) | Left::Kept(index, item) => {
                        left = (index, ItemResult { source, ..item });
                    }
                }
            }
            (_, _) => left.1.source = left.1.source.map(|_| raw),
        }
    }
    let (index, item) = left;
    let telling = telling(&index);
    let (status, written) = Written::new(index, item, source, telling)?;
    Ok((status, Json(written)).into_response())
}

/// What a single operation leaves.
enum Left {
    /// Nothing, as a pipeline has dropped it.
    Dropped(Box<Written>),
    /// In which index, and what.
    Written(String, ItemResult),
    /// The same in the failure store of a data stream, which could not take
    /// the document.
    Kept(String, ItemResult),
}

/// Has a document that was not taken kept in the failure store of its data
/// stream, or says why it is not.
async fn refuse(node: &Node, may_create: MayCreate, refused: Refused) -> Result<Left, Error> {
    let kept = node.keep_failures(std::slice::from_ref(&refused), may_create.0).await.pop();
    let error = &refused.error;
    Err(match kept {
        Some(Kept::In(index, item)) => return Ok(Left::Kept(index, item)),
        Some(Kept::NotEnabled) => describe(error).with("failure_store", "not_enabled").into(),
        Some(Kept::Failed(why)) => with_suppressed(error, &why).with("failure_store", "failed").into(),
        Some(Kept::No) | None => refused.error,
    })
}

/// Takes an operation through the pipelines that the request names, or that
/// the index has, and to the index that it is for then.
async fn carry_out(
    node: &Node,
    may_create: MayCreate,
    name: String,
    asked: Option<&str>,
    goal: Goal,
    input: DocInput,
) -> Result<Left, Error> {
    let asked_for = name.clone();
    let plan = match &input.action {
        Action::Delete | Action::Update(_) => Plan::default(),
        Action::Index | Action::Create => node.own_pipelines(&name).await?.plan(asked, &input),
    };
    let mut arrived = node.through_pipelines(vec![Sent { name, input, plan }]).await?;
    let Arrived { name, mut input, end, .. } =
        arrived.pop().ok_or_else(|| Error::internal("a document was lost between pipelines"))?;
    match end {
        End::Fail(Failure { error, at }) => {
            let refused = Refused { asked: asked_for, name, input, error, at, own: true };
            return refuse(node, may_create, refused).await;
        }
        End::Drop => return Ok(Left::Dropped(Written::dropped(name, input.id, &input.action).into())),
        End::Write => {}
    }
    let purpose = match &input.action {
        Action::Create | Action::Index => Purpose::Add { may_create: may_create.0 },
        Action::Update(_) | Action::Delete => Purpose::Use,
    };
    let to = node.index_to_write(&name, goal, purpose).await?;
    admit(&name, &to, &mut input)?;
    let of_stream = to.within.is_some();
    let refused = |input, error, own| Refused { asked: name.clone(), name, input, error, at: None, own };
    let index = match node.times(&to).await? {
        Some(mut times) => match times.index_for(&input).await {
            Ok(index) => index,
            Err(error) => return refuse(node, may_create, refused(input, error, true)).await,
        },
        None => to.index.into_owned(),
    };
    let input = Arc::new(vec![input]);
    let mut id = None;
    let (error, own) = match node.write(&index, input.clone(), may_create.0).await {
        Ok(mut items) => {
            let mut item = items.pop().ok_or_else(|| Error::internal("ingest returned no result"))?;
            match item.error.take_if(|_| of_stream) {
                Some(error) => {
                    id = Some(item.id);
                    (error, item.outcome != Outcome::Failed)
                }
                None => return Ok(Left::Written(index, item)),
            }
        }
        Err(error) if of_stream => (error, false),
        Err(error) => return Err(error),
    };
    let mut input = input[0].clone();
    input.id = id.or(input.id);
    refuse(node, may_create, refused(input, error, own)).await
}

/// Adds to an operation what the options of the request, looked up with
/// `option`, say about its condition and its routing. What is wrong with
/// them is added to `problems`, and then what is wrong with the body.
pub(super) fn add_options(
    input: &mut DocInput,
    option: impl Fn(&str) -> Option<String>,
    of_body: Vec<String>,
    problems: &mut Vec<String>,
) -> Result<(), Error> {
    let retries = option("retry_on_conflict").is_some_and(|times| times != "0");
    let operation = match &input.action {
        Action::Index => Operation::Index,
        Action::Create => Operation::Create,
        Action::Delete => Operation::Delete,
        Action::Update(update) => Operation::Update {
            changes_as_upsert: update.upsert == Upsert::Changes,
            upsert: matches!(update.upsert, Upsert::Document(_)),
            retries,
        },
    };
    let id = input.id.as_deref();
    let versioning = Versioning::read(&option)?;
    check_id(id, operation, problems)?;
    input.condition = versioning.condition(operation, id.is_some(), problems);
    // An update that names a version is refused for that alone.
    if !(matches!(operation, Operation::Update { .. }) && versioning.is_versioned()) {
        problems.extend(of_body);
    }
    input.routing = option("routing").or_else(|| option("_routing")).filter(|routing| !routing.is_empty());
    Ok(())
}

/// `place` is the part of the URL behind the index.
async fn index_one(
    node: &Node,
    may_create: MayCreate,
    (index, place, id): (String, &str, Option<String>),
    create: bool,
    params: &Params,
    body: Bytes,
) -> ApiResult<Response> {
    // Only many at once are told that way what ran.
    const TELLS: &str = "list_executed_pipelines";
    if params.contains_key(TELLS) {
        let path = [Some(index.as_str()), Some(place), id.as_deref()];
        let path = path.into_iter().flatten().fold(String::new(), |path, part| path + "/" + part);
        return Err(unrecognized(&path, "parameter", &[TELLS], std::iter::empty()).into());
    }
    if body.is_empty() {
        return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
    }
    let raw = String::from_utf8(body.to_vec()).map_err(|_| Error::invalid("document is not UTF-8"))?;
    let action = if create { Action::Create } else { Action::Index };
    let input = DocInput { id, raw, action, ..Default::default() };
    write(node, may_create, index, params, input, Vec::new(), &Source::Nothing).await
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
    index_one(&node, may_create, (index, "_doc", None), create, &params, body).await
}

pub(super) async fn index_with_id(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    let create = wants_create(&params)?.unwrap_or(false);
    index_one(&node, may_create, (index, "_doc", Some(id)), create, &params, body).await
}

/// `PUT /{index}/_create/{id}`: only if there is no document with this id.
pub(super) async fn create(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    index_one(&node, may_create, (index, "_create", Some(id)), true, &params, body).await
}

/// `DELETE /{index}/_doc/{id}`.
pub(super) async fn delete(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    let input = DocInput { id: Some(id), action: Action::Delete, ..Default::default() };
    write(&node, may_create, index, &params, input, Vec::new(), &Source::Nothing).await
}

/// `POST /{index}/_update/{id}`.
pub(super) async fn update(
    State(node): State<Node>,
    may_create: MayCreate,
    Path((index, id)): Path<(String, String)>,
    Query(mut params): Query<Params>,
    body: Bytes,
) -> ApiResult<Response> {
    if params.contains_key("pipeline") {
        // An update gets the pipelines of its index.
        let path = format!("/{index}/_update/{id}");
        return Err(unrecognized(&path, "parameter", &["pipeline"], std::iter::empty()).into());
    }
    let body = std::str::from_utf8(&body).map_err(|_| Error::invalid("update is not UTF-8"))?;
    let update = parse_update(id, body, Source::from_params(&params)?)?;
    params.extend(update.condition);
    write(&node, may_create, index, &params, update.input, update.problems, &update.source).await
}

/// As Elasticsearch counts, where some numbers below zero have a meaning.
fn signed(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}
