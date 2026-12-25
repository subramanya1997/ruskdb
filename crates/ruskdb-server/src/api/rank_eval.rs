//! `_rank_eval`: how good searches are at finding what they should, told
//! from documents that people have rated.

mod metric;

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, State};
use futures::StreamExt;
use ruskdb_common::{Error, Problem, Result, StoredScripts, java_text};
use ruskdb_search::{Params, SearchRequest, SearchResponse, SourceFilter};
use serde_json::{Map, Value, json};

use self::metric::Metric;
use super::ApiResult;
use super::asked::Asked;
use super::error::{describe, error_body};
use super::search_templates::{Place, library, parse};
use crate::Node;

/// Searches one request may carry.
const MAX_REQUESTS: usize = 1_000;
/// Searches of one request that run at once.
const AT_ONCE: usize = 10;

/// What is wrong within `field`.
fn malformed(field: &str, cause: Error) -> Error {
    let reason = format!("[rank_eval] failed to parse field [{field}]");
    Problem::bad("x_content_parse_exception", reason).because(describe(&cause)).into()
}

fn missing(field: &str) -> Error {
    Error::invalid(format!("Required [{field}]"))
}

/// A field that does not exist, in `within` if that is known.
fn by_name(kind: &'static str, field: &str, within: Option<&str>) -> Error {
    let within = within.map(|within| format!("[{within}] ")).unwrap_or_default();
    Problem::bad(kind, format!("{within}unknown field [{field}]")).into()
}

fn unknown(within: &str, field: &str) -> Error {
    by_name("x_content_parse_exception", field, Some(within))
}

fn list<'a>(name: &str, value: &'a Value) -> Result<&'a [Value]> {
    let list = value.as_array().ok_or_else(|| Error::invalid(format!("[{name}] must be a list")));
    list.map(Vec::as_slice).map_err(|error| malformed(name, error))
}

fn object<'a>(what: &str, value: &'a Value) -> Result<&'a Map<String, Value>> {
    value.as_object().ok_or_else(|| Error::invalid(format!("{what} must be an object")))
}

/// A search with the documents that have been rated for it.
struct Rated {
    id: String,
    request: SearchRequest,
    /// By index and id.
    ratings: HashMap<(String, String), i32>,
}

impl Rated {
    fn from_json(
        value: &Value,
        templates: &HashMap<String, Place>,
        library: &StoredScripts,
        k: usize,
    ) -> Result<Self> {
        let (mut id, mut request, mut template, mut params) = (None, None, None, None);
        let (mut ratings, mut summary) = (None, Vec::new());
        for (name, value) in object("a rated request", value)? {
            match name.as_str() {
                "id" => id = Some(java_text(value)),
                "request" => request = Some(value),
                "template_id" => template = Some(java_text(value)),
                "params" => params = Some(value),
                "ratings" => ratings = Some(read_ratings(list(name, value)?)?),
                "summary_fields" => summary = list(name, value)?.iter().map(java_text).collect(),
                other => return Err(unknown("request", other)),
            }
        }
        let id = id.ok_or_else(|| missing("id"))?;
        let ratings = ratings.ok_or_else(|| missing("ratings"))?;
        let filled;
        let body = match (request, template, params) {
            (Some(request), None, None) => request,
            (None, Some(name), Some(params)) => {
                let template = templates.get(&name);
                let template = template.ok_or_else(|| {
                    Error::invalid(format!(
                        "request [{id}] needs the template [{name}], which is not in [templates]"
                    ))
                })?;
                filled = parse(&template.fill(library, Some(params))?)?;
                &filled
            }
            (Some(_), ..) => {
                return Err(Error::invalid(
                    "[request] is not possible together with [template_id] or [params]",
                ));
            }
            (None, ..) => {
                return Err(Error::invalid("either [request] or [template_id] and [params] are needed"));
            }
        };
        let mut request = SearchRequest::from_json(body)?;
        for (is_there, what) in [
            (request.aggs.is_some(), "contain aggregations"),
            (request.suggest.is_some(), "contain a suggest section"),
            (request.highlight.is_some(), "contain a highlighter section"),
            (request.explain, "use explain"),
            (request.profile, "use profile"),
        ] {
            if is_there {
                return Err(Error::invalid(format!("Query in rated requests should not {what}.")));
            }
        }
        request.size = k;
        request.include_source = !summary.is_empty();
        // Without them, an index that keeps no sources will do.
        request.source_filter =
            request.include_source.then(|| SourceFilter { includes: summary, ..SourceFilter::default() });
        request.source_asked = true;
        Ok(Self { id, request, ratings })
    }

    /// What `metric` says about the hits of the search.
    fn evaluate(&self, response: &SearchResponse, metric: &Metric) -> (f64, Value) {
        let mut found = Vec::with_capacity(response.hits.len());
        let (mut hits, mut unrated) = (Vec::new(), Vec::new());
        for hit in &response.hits {
            let rating = self.ratings.get(&(hit.index.to_string(), hit.id.clone())).copied();
            if rating.is_none() {
                unrated.push(json!({ "_index": hit.index, "_id": hit.id }));
            }
            hits.push(json!({ "hit": hit, "rating": rating }));
            found.push(rating);
        }
        let all: Vec<i32> = self.ratings.values().copied().collect();
        let (score, details) = metric.score(&found, &all);
        let answer = json!({
            "metric_score": score,
            "unrated_docs": unrated,
            "hits": hits,
            "metric_details": details,
            "took": response.took.as_millis() as u64,
        });
        (score, answer)
    }
}

fn read_ratings(list: &[Value]) -> Result<HashMap<(String, String), i32>> {
    let mut ratings = HashMap::with_capacity(list.len());
    for value in list {
        let (mut index, mut id, mut rating) = (None, None, None);
        for (name, value) in object("a rating", value)? {
            match name.as_str() {
                "_index" => index = Some(java_text(value)),
                "_id" => id = Some(java_text(value)),
                "rating" => {
                    let number = java_text(value).parse();
                    rating = Some(number.map_err(|_| Error::invalid("[rating] must be a whole number"))?);
                }
                other => return Err(unknown("rated_document", other)),
            }
        }
        let index = index.ok_or_else(|| missing("_index"))?;
        let id = id.ok_or_else(|| missing("_id"))?;
        let key = (index, id);
        if ratings.contains_key(&key) {
            return Err(Error::invalid(format!("document [{}/{}] is rated more than once", key.0, key.1)));
        }
        ratings.insert(key, rating.ok_or_else(|| missing("rating"))?);
    }
    Ok(ratings)
}

/// Templates by the names that searches use.
fn read_templates(list: &[Value]) -> Result<HashMap<String, Place>> {
    let mut templates = HashMap::new();
    for value in list {
        let fields = object("a template", value)?;
        if let Some(name) = fields.keys().find(|name| !matches!(name.as_str(), "id" | "template")) {
            return Err(unknown("template", name));
        }
        let id = fields.get("id").ok_or_else(|| missing("id"))?;
        let template = object("[template]", fields.get("template").ok_or_else(|| missing("template"))?)?;
        for (name, value) in template {
            match name.as_str() {
                "source" | "id" => {}
                "lang" if value == "mustache" => {}
                "lang" => {
                    return Err(Error::invalid(format!("templates are in [mustache], not in [{value}]")));
                }
                other => return Err(unknown("template", other)),
            }
        }
        let place = match (template.get("source"), template.get("id")) {
            (Some(source), None) => Place::Here(source.clone()),
            (None, Some(id)) => Place::Stored(java_text(id)),
            _ => return Err(Error::invalid("a template needs either [source] or [id]")),
        };
        templates.insert(java_text(id), place);
    }
    Ok(templates)
}

/// `POST /_rank_eval`: against every index.
pub(super) async fn evaluate_all(state: State<Node>, asked: Asked) -> ApiResult {
    evaluate(state, Path("_all".to_string()), asked).await
}

/// `POST /{index}/_rank_eval`.
pub(super) async fn evaluate(State(node): State<Node>, Path(index): Path<String>, asked: Asked) -> ApiResult {
    asked.allow(&[Params::INDICES, &["search_type", "source", "source_content_type"]])?;
    let scope = asked.scope(&index)?;
    if asked.body.is_empty() {
        let reason = "request body or source parameter is required";
        return Err(Error::from(Problem::bad("parse_exception", reason)).into());
    }
    let body = asked.search()?;
    let (mut metric, mut requests, mut templates, mut at_once) = (None, None, HashMap::new(), AT_ONCE);
    for (name, value) in object("the body", &body)? {
        match name.as_str() {
            "metric" => metric = Some(Metric::from_json(value).map_err(|error| malformed(name, error))?),
            "requests" => requests = Some(list(name, value)?),
            "templates" => {
                templates = read_templates(list(name, value)?).map_err(|error| malformed(name, error))?;
            }
            "max_concurrent_searches" => match value.as_i64() {
                Some(n @ 1..) => at_once = AT_ONCE.min(n as usize),
                _ => return Err(Error::invalid("maxConcurrentSearchRequests must be positive").into()),
            },
            other => return Err(unknown("rank_eval", other).into()),
        }
    }
    let requests = requests.ok_or_else(|| missing("requests"))?;
    let metric = metric.ok_or_else(|| missing("metric"))?;
    if requests.is_empty() || requests.len() > MAX_REQUESTS {
        let reason = format!("[requests] must have at least one search and at most {MAX_REQUESTS}");
        return Err(malformed("requests", Error::invalid(reason)).into());
    }
    let called: Vec<&str> = templates.values().filter_map(Place::called).collect();
    let library = &*library(&node, &called).await?;
    for id in called {
        library.find(id).map_err(Error::from)?;
    }
    let mut rated = Vec::with_capacity(requests.len());
    for request in requests {
        let one = Rated::from_json(request, &templates, library, metric.k);
        let mut one = one.map_err(|error| malformed("requests", error))?;
        one.request.apply(&asked.params)?;
        rated.push(one);
    }
    let searches: Vec<_> = rated
        .iter()
        .map(async |rated| {
            let doing = node.searching(scope).await;
            let result = node.search.search(scope, &rated.request).await;
            doing.searched(result.is_ok(), rated.request.size > 0, &rated.request.groups);
            result
        })
        .collect();
    let results: Vec<Result<SearchResponse>> =
        futures::stream::iter(searches).buffered(at_once).collect().await;
    let (mut details, mut failures, mut scores) = (Map::new(), Map::new(), HashMap::new());
    for (rated, result) in rated.iter().zip(&results) {
        match result {
            Ok(response) => {
                let (score, answer) = rated.evaluate(response, &metric);
                scores.insert(&rated.id, score);
                details.insert(rated.id.clone(), answer);
            }
            Err(error) => {
                failures.insert(rated.id.clone(), json!({ "error": error_body(error) }));
            }
        }
    }
    let mean = match scores.len() {
        0 => json!("NaN"),
        n => json!(scores.values().sum::<f64>() / n as f64),
    };
    Ok(Json(json!({ "metric_score": mean, "details": details, "failures": failures })))
}
