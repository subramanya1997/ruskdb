//! `_msearch`: several searches in one request.

use std::borrow::Cow;
use std::time::Instant;

use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use ruskdb_common::{Error, Problem, StoredScripts};
use ruskdb_metastore::Expand;
use ruskdb_search::{Params, Responses, Scope, SearchRequest, SearchResponse, View};
use serde::Serialize;
use serde_json::{Value, json};

use super::asked::{Asked, expand};
use super::contexts::wrong_with_point_in_time;
use super::error::{classify, error_body};
use super::search_templates::{Templated, library};
use super::{ApiResult, json_body, search_body, template_body};
use crate::Node;

/// Searches one request may carry.
pub(super) const MAX_MSEARCH: usize = 100;

/// Options for all searches of a request.
const OPTIONS: &[&str] = &[
    "allow_partial_search_results",
    "ccs_minimize_roundtrips",
    "include_named_queries_score",
    "index",
    "max_concurrent_searches",
    "max_concurrent_shard_requests",
    "pre_filter_shard_size",
    "project_routing",
    "rest_total_hits_as_int",
    "routing",
    "search_type",
    "typed_keys",
];

/// What a header may hold besides the index, and what the same option is
/// called in a URL.
const IN_HEADER: &[(&str, &str)] = &[
    ("allow_no_indices", "allow_no_indices"),
    ("allowNoIndices", "allow_no_indices"),
    ("allow_partial_search_results", "allow_partial_search_results"),
    ("ccs_minimize_roundtrips", "ccs_minimize_roundtrips"),
    ("ccsMinimizeRoundtrips", "ccs_minimize_roundtrips"),
    ("expand_wildcards", "expand_wildcards"),
    ("expandWildcards", "expand_wildcards"),
    ("ignore_throttled", "ignore_throttled"),
    ("ignoreThrottled", "ignore_throttled"),
    ("ignore_unavailable", "ignore_unavailable"),
    ("ignoreUnavailable", "ignore_unavailable"),
    ("max_concurrent_shard_requests", "max_concurrent_shard_requests"),
    ("preference", "preference"),
    ("project_routing", "project_routing"),
    ("request_cache", "request_cache"),
    ("requestCache", "request_cache"),
    ("routing", "routing"),
    ("search_type", "search_type"),
    ("searchType", "search_type"),
];

/// A value of a header the way a URL has it.
fn as_param(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(as_param).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// `POST /_msearch`: every index, unless a header names others.
pub(super) async fn msearch_all(state: State<Node>, asked: Asked) -> ApiResult<Response> {
    msearch(state, Path("_all".to_string()), asked).await
}

#[derive(Serialize)]
struct Answers<'a> {
    took: u64,
    responses: Responses<'a>,
}

/// `POST /_msearch/template`: the same with templates.
pub(super) async fn templates_all(state: State<Node>, asked: Asked) -> ApiResult<Response> {
    templates(state, Path("_all".to_string()), asked).await
}

/// `POST /{index}/_msearch/template`.
pub(super) async fn templates(
    State(node): State<Node>,
    Path(index): Path<String>,
    asked: Asked,
) -> ApiResult<Response> {
    let read = |line| Ok(Body::Template(Templated::from_json(&template_body(str::as_bytes(line))?, None)?));
    answer(&node, &index, &asked, read).await
}

/// `POST /{index}/_msearch`. The body is pairs of lines: a header naming
/// the index (`{"index": "a,b"}`, or `{}` for the one in the path) and a
/// search body. The searches run at the same time; each gets its own
/// response or error, in order, so one bad search does not fail the rest.
pub(super) async fn msearch(
    State(node): State<Node>,
    Path(index): Path<String>,
    asked: Asked,
) -> ApiResult<Response> {
    answer(&node, &index, &asked, |line| Ok(Body::Search(line))).await
}

/// What the second line of a pair holds.
enum Body<'a> {
    Search(&'a str),
    Template(Templated),
}

async fn answer<'a>(
    node: &Node,
    index: &str,
    asked: &'a Asked,
    read: impl Fn(&'a str) -> Result<Body<'a>, Error>,
) -> ApiResult<Response> {
    let started = Instant::now();

    asked.allow(&[Params::INDICES, OPTIONS])?;
    let params = &asked.params;
    let at_once = match params.int("max_concurrent_searches")? {
        Some(..1) => return Err(Error::invalid("maxConcurrentSearchRequests must be positive").into()),
        Some(n) => (n as usize).min(MAX_MSEARCH),
        None => MAX_MSEARCH,
    };
    if asked.body.is_empty() {
        let reason = "request body or source parameter is required";
        return Err(Error::from(Problem::bad("parse_exception", reason)).into());
    }
    let text = std::str::from_utf8(&asked.body).map_err(|_| Error::invalid("the body is not valid UTF-8"))?;
    // A header line may be empty, so blank lines count, except at the end.
    let lines: Vec<&str> = text.trim_end().lines().collect();
    if lines.is_empty() {
        ruskdb_search::request::invalid(&["no requests added"])?;
    }
    if !lines.len().is_multiple_of(2) {
        return Err(Error::invalid("[_msearch] needs a header line and a body line for each search").into());
    }
    if lines.len() / 2 > MAX_MSEARCH {
        return Err(Error::invalid(format!("[_msearch] takes at most {MAX_MSEARCH} searches")).into());
    }
    let bodies = lines.chunks(2).map(|pair| read(pair[1])).collect::<Result<Vec<_>, Error>>()?;
    let called = bodies.iter().filter_map(|body| match body {
        Body::Search(_) => None,
        Body::Template(template) => template.place.called(),
    });
    let library = &*library(node, &called.collect::<Vec<_>>()).await?;
    let are_templates = matches!(bodies.first(), Some(Body::Template(_)));
    let pairs = lines.chunks(2).zip(bodies);
    let read: Vec<Result<Search, Error>> =
        pairs.map(|(pair, body)| Search::read(index, params, library, pair[0], body)).collect();
    // How totals are written is asked for all of the request, so it fails if
    // that does not go with one of the searches. What a template makes is
    // looked at one by one.
    if !are_templates {
        read.iter().flatten().try_for_each(|search| search.request.check_total(&search.params))?;
    }
    let read: Vec<Result<Search, Error>> =
        read.into_iter().map(|search| search.and_then(Search::with_options)).collect();
    // What cannot go together with a point in time is wrong with all of the request.
    let wrong = read.iter().flatten().flat_map(Search::wrong_with_point_in_time).collect::<Vec<_>>();
    ruskdb_search::request::invalid(&wrong)?;
    let searches: Vec<_> = read.into_iter().map(|search| async { search?.run(node).await }).collect();
    let results: Vec<Result<SearchResponse, Error>> =
        futures::stream::iter(searches).buffered(at_once).collect().await;
    let view = View { more: vec![("status", json!(200))] };
    let responses: Vec<_> = results
        .iter()
        .map(|result| match result {
            Ok(response) => Ok(response.viewed(&view)),
            Err(error) => Err(json!({ "error": error_body(error), "status": classify(error).0.as_u16() })),
        })
        .collect();
    let answers = Answers { took: started.elapsed().as_millis() as u64, responses: Responses(&responses) };
    let body = serde_json::to_vec(&answers).map_err(Error::internal)?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

/// One of the searches.
struct Search {
    target: String,
    params: Params,
    request: SearchRequest,
}

impl Search {
    /// Reads its two lines.
    fn read(
        index: &str,
        params: &Params,
        library: &StoredScripts,
        header: &str,
        body: Body<'_>,
    ) -> Result<Self, Error> {
        let header = json_body(header.as_bytes())?;
        let mut target = index.to_string();
        let mut options: Vec<(String, String)> = Vec::new();
        let fields = match &header {
            Value::Null => None,
            Value::Object(fields) => Some(fields),
            _ => return Err(Error::invalid("a header must be an object")),
        };
        for (key, value) in fields.into_iter().flatten() {
            match (key.as_str(), value) {
                ("index" | "indices", Value::Null) => {}
                ("index" | "indices", Value::Array(names)) if names.is_empty() => target = "_all".into(),
                ("index" | "indices", Value::Array(names)) if !names.iter().all(Value::is_string) => {
                    return Err(Error::invalid("[index] must be a name or a list of names"));
                }
                ("index" | "indices", Value::String(_) | Value::Array(_)) => target = as_param(value),
                ("index" | "indices", other) => {
                    return Err(Error::invalid(format!("[index] must be a name, got {other}")));
                }
                (key, _) => match IN_HEADER.iter().find(|(name, _)| *name == key) {
                    Some((_, param)) => options.push((param.to_string(), as_param(value))),
                    // A misspelt [index] would search something else.
                    None => {
                        let reason = format!("key [{key}] is not supported in the metadata section");
                        return Err(Error::invalid(reason));
                    }
                },
            }
        }
        let body = match body {
            Body::Search(body) => Cow::Borrowed(body),
            Body::Template(template) => Cow::Owned(template.search(library)?),
        };
        if body.trim().is_empty() {
            return Err(Error::invalid("the line after a header must hold a search"));
        }
        let request = SearchRequest::from_json(&search_body(body.as_bytes())?)?;
        Ok(Self { target, params: params.with(options), request })
    }

    /// Takes in the options for all searches and those of its header.
    fn with_options(mut self) -> Result<Self, Error> {
        self.request.apply(&self.params)?;
        Ok(self)
    }

    fn wrong_with_point_in_time(&self) -> Vec<&'static str> {
        let named = (self.target != "_all").then_some(self.target.as_str());
        wrong_with_point_in_time(&self.request, named, &self.params)
    }

    async fn run(self, node: &Node) -> Result<SearchResponse, Error> {
        let Self { target, params, request } = self;
        let scope = Scope { expression: &target, expand: expand(&params, Expand::DOCUMENTS)? };
        let doing = match &request.point_in_time {
            Some(pit) => node.searching_held(&pit.id).await,
            None => node.searching(scope).await,
        };
        let result = node.search.search(scope, &request).await;
        doing.searched(result.is_ok(), request.size > 0, &request.groups);
        result
    }
}
