//! Options every response takes: which parts of it to return and how to lay
//! them out. A request that asks for none of this is passed through untouched.

use std::collections::HashMap;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Result};
use serde_json::Value;

use super::ApiError;
use super::tree::{self, Node};

/// Paths one `filter_path` may name.
const MAX_PATHS: usize = 256;
/// Names one such path may consist of.
const MAX_PATH_LENGTH: usize = 64;
/// A response longer than this is not worked on where requests are taken.
const LONG: usize = 256 * 1024;

#[derive(Debug, Default)]
struct Shape {
    pretty: bool,
    yaml: bool,
    traces: bool,
    includes: Vec<Vec<String>>,
    excludes: Vec<Vec<String>>,
}

/// `true` or `false`; an option without a value is meant.
pub(super) fn flag(value: &str) -> Result<bool> {
    match value {
        "" | "true" => Ok(true),
        "false" => Ok(false),
        other => Err(Error::invalid(format!(
            "Failed to parse value [{other}] as only [true] or [false] are allowed."
        ))),
    }
}

impl Shape {
    fn of(query: Option<&str>, headers: &HeaderMap) -> Result<Option<Self>> {
        let accepted = headers.get(header::ACCEPT).and_then(|accept| accept.to_str().ok()).unwrap_or("");
        let mut shape = Self { yaml: accepted.starts_with("application/yaml"), ..Self::default() };
        let options = ["filter_path", "pretty", "error_trace", "format"];
        if let Some(query) = query.filter(|query| options.iter().any(|option| query.contains(option))) {
            let uri = axum::http::Uri::builder().path_and_query(format!("/?{query}")).build();
            let uri = uri.map_err(|_| Error::invalid("malformed query string"))?;
            let given = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&uri)
                .map_err(|_| Error::invalid("malformed query string"))?;
            for (name, value) in given.0 {
                match name.as_str() {
                    "pretty" => shape.pretty = flag(&value)?,
                    "error_trace" => shape.traces = flag(&value)?,
                    "format" => match value.to_ascii_lowercase().as_str() {
                        "yaml" | "application/yaml" => shape.yaml = true,
                        "json" | "application/json" => shape.yaml = false,
                        "cbor" | "smile" | "application/cbor" | "application/smile" => {
                            return Err(Error::invalid(format!("[format={value}] is not supported yet")));
                        }
                        // What else there is, is up to the route.
                        _ => {}
                    },
                    "filter_path" => shape.filter(&value)?,
                    _ => {}
                }
            }
        }
        let asked = shape.pretty || shape.yaml || shape.traces || shape.filters();
        Ok(asked.then_some(shape))
    }

    fn filters(&self) -> bool {
        !self.includes.is_empty() || !self.excludes.is_empty()
    }

    fn filter(&mut self, paths: &str) -> Result<()> {
        for path in paths.split(',').map(str::trim).filter(|path| !path.is_empty()) {
            let (paths, path) = match path.strip_prefix('-') {
                Some(path) => (&mut self.excludes, path),
                None => (&mut self.includes, path),
            };
            // A dot within a name is written `\.`.
            let names = path.replace("\\.", "\0");
            let mut names: Vec<String> =
                names.split('.').filter(|n| !n.is_empty()).map(|n| n.replace('\0', ".")).collect();
            names.dedup_by(|a, b| a == "**" && b == "**");
            if names.len() > MAX_PATH_LENGTH || paths.len() == MAX_PATHS {
                return Err(Error::invalid(format!(
                    "[filter_path] takes at most {MAX_PATHS} paths of {MAX_PATH_LENGTH} names"
                )));
            }
            if !names.is_empty() {
                paths.push(names);
            }
        }
        Ok(())
    }

    /// The body as asked for. `None` if it is not JSON after all.
    fn apply(&self, body: &str, failed: bool) -> Option<String> {
        let traced = match self.traces && failed {
            true => with_traces(body),
            false => None,
        };
        let mut node = tree::parse(traced.as_deref().unwrap_or(body))?;
        // Errors are told in full, unless they are but a line of text.
        if self.filters() && !(failed && tells_error(&node)) {
            if !self.includes.is_empty() {
                node = Walk::along(&self.includes).keep(node, START).unwrap_or(Node::Object(Vec::new()));
            }
            node = Walk::along(&self.excludes).leave_out(node, START).unwrap_or(Node::Object(Vec::new()));
        }
        let mut out = String::with_capacity(body.len());
        match (self.yaml, self.pretty) {
            (true, _) => {
                out.push_str("---\n");
                node.yaml(&mut out, 0, true);
                out.push('\n');
            }
            (false, true) => {
                node.pretty(&mut out, 0);
                out.push('\n');
            }
            (false, false) => node.compact(&mut out),
        }
        Some(out)
    }
}

/// Whether a response is about an error, and not about what was not found.
fn tells_error(node: &Node<'_>) -> bool {
    let Node::Object(fields) = node else { return false };
    fields.iter().any(|(key, value)| tree::name(key) == "error" && matches!(value, Node::Object(_)))
}

/// How far into which path.
type Places = Vec<(usize, usize)>;

/// The step at which no path leads any further, and that at the beginning.
const NOWHERE: usize = 0;
const START: usize = 1;

/// A walk through a response along some paths. The same names come up in
/// every hit, so where one leads is found out once.
struct Walk<'p> {
    paths: &'p [Vec<String>],
    steps: Vec<Places>,
    known: HashMap<Places, usize>,
    /// For each step, where names lead from there, and whether that is the
    /// end of a path.
    leads: Vec<HashMap<String, (usize, bool)>>,
}

impl<'p> Walk<'p> {
    fn along(paths: &'p [Vec<String>]) -> Self {
        let mut walk = Self { paths, steps: Vec::new(), known: HashMap::new(), leads: Vec::new() };
        walk.number(Places::new());
        let start = (0..paths.len()).map(|path| (path, 0)).collect();
        walk.steps.push(start);
        walk.leads.push(HashMap::new());
        walk
    }

    fn number(&mut self, places: Places) -> usize {
        if let Some(known) = self.known.get(&places) {
            return *known;
        }
        self.steps.push(places.clone());
        self.leads.push(HashMap::new());
        self.known.insert(places, self.steps.len() - 1);
        self.steps.len() - 1
    }

    /// Where `name` leads from a step, and whether that is the end of a path.
    fn step(&mut self, from: usize, name: &str) -> (usize, bool) {
        if from == NOWHERE {
            return (NOWHERE, false);
        }
        if let Some(known) = self.leads[from].get(name) {
            return *known;
        }
        let (places, ended) = self.places(from, name);
        let found = (self.number(places), ended);
        self.leads[from].insert(name.to_string(), found);
        found
    }

    fn places(&self, from: usize, name: &str) -> (Places, bool) {
        let mut next = Places::new();
        let mut ended = false;
        for &(path, mut at) in &self.steps[from] {
            let names = &self.paths[path];
            // `**` stands for any number of names, also none.
            if names[at] == "**" {
                next.push((path, at));
                at += 1;
                if at == names.len() {
                    return (next, true);
                }
            }
            if ruskdb_common::glob(&names[at], name) {
                ended |= at + 1 == names.len();
                if at + 1 < names.len() {
                    next.push((path, at + 1));
                }
            }
        }
        next.sort_unstable();
        next.dedup();
        (next, ended)
    }

    /// What of `node` the paths lead to.
    fn keep<'a>(&mut self, node: Node<'a>, from: usize) -> Option<Node<'a>> {
        match node {
            Node::Object(fields) => {
                let mut kept = Vec::new();
                for (key, value) in fields {
                    let value = match self.step(from, &tree::name(key)) {
                        (_, true) => Some(value),
                        (NOWHERE, false) => None,
                        (next, false) => self.keep(value, next),
                    };
                    kept.extend(value.map(|value| (key, value)));
                }
                (!kept.is_empty()).then_some(Node::Object(kept))
            }
            Node::Array(items) => {
                let kept: Vec<Node<'a>> =
                    items.into_iter().filter_map(|item| self.keep(item, from)).collect();
                (!kept.is_empty()).then_some(Node::Array(kept))
            }
            Node::Scalar(_) => None,
        }
    }

    /// `node` without what the paths lead to, and without what that leaves
    /// empty.
    fn leave_out<'a>(&mut self, node: Node<'a>, from: usize) -> Option<Node<'a>> {
        if self.steps[from].is_empty() {
            return Some(node);
        }
        match node {
            Node::Object(fields) if !fields.is_empty() => {
                let mut kept = Vec::new();
                for (key, value) in fields {
                    let (next, ended) = self.step(from, &tree::name(key));
                    let value = if ended { None } else { self.leave_out(value, next) };
                    kept.extend(value.map(|value| (key, value)));
                }
                (!kept.is_empty()).then_some(Node::Object(kept))
            }
            Node::Array(items) if !items.is_empty() => {
                let kept: Vec<Node<'a>> =
                    items.into_iter().filter_map(|item| self.leave_out(item, from)).collect();
                (!kept.is_empty()).then_some(Node::Array(kept))
            }
            node => Some(node),
        }
    }
}

/// An error with what is known of how it came about: its causes. Clients
/// look for the type and the reason next to each other, so the order stays.
fn with_traces(body: &str) -> Option<String> {
    fn part<'n, 'a>(error: &'n Node<'a>, key: &str) -> Option<&'n Node<'a>> {
        let Node::Object(fields) = error else { return None };
        fields.iter().find(|(name, _)| tree::name(name) == key).map(|(_, value)| value)
    }
    fn trace(error: &Node<'_>) -> String {
        let text = |cause: &Node<'_>, key: &str| match part(cause, key) {
            Some(Node::Scalar(text)) => serde_json::from_str::<String>(text).unwrap_or_default(),
            _ => String::new(),
        };
        let causes = std::iter::successors(Some(error), |cause| part(cause, "caused_by"));
        let causes = causes.filter(|cause| matches!(cause, Node::Object(_)));
        let told: Vec<String> =
            causes.map(|cause| format!("{}: {}", text(cause, "type"), text(cause, "reason"))).collect();
        told.join("\nCaused by: ")
    }
    fn write(error: &Node<'_>, out: &mut String) {
        let Node::Object(fields) = error else { return error.compact(out) };
        out.push('{');
        for (key, value) in fields {
            out.push_str(key);
            out.push(':');
            match (&*tree::name(key), value) {
                ("caused_by", cause) => write(cause, out),
                ("root_cause", Node::Array(causes)) => {
                    out.push('[');
                    for (at, cause) in causes.iter().enumerate() {
                        out.push_str(if at > 0 { "," } else { "" });
                        write(cause, out);
                    }
                    out.push(']');
                }
                _ => value.compact(out),
            }
            out.push(',');
        }
        out.push_str(&format!("\"stack_trace\":{}}}", Value::from(trace(error))));
    }
    let Node::Object(mut fields) = tree::parse(body)? else { return None };
    let (_, error) = fields.iter_mut().find(|(key, _)| tree::name(key) == "error")?;
    if !matches!(error, Node::Object(_)) {
        return None;
    }
    let mut told = String::new();
    write(error, &mut told);
    *error = Node::Scalar(&told);
    let mut out = String::with_capacity(body.len() + told.len());
    Node::Object(fields).compact(&mut out);
    Some(out)
}

pub(super) async fn shape(request: Request, next: Next) -> Response {
    let shape = match Shape::of(request.uri().query(), request.headers()) {
        Ok(None) => return next.run(request).await,
        Ok(Some(shape)) => shape,
        Err(error) => return ApiError(error).into_response(),
    };
    let response = next.run(request).await;
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"application/json"));
    if !is_json {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => return ApiError(Error::internal(error)).into_response(),
    };
    let failed = parts.status.is_client_error() || parts.status.is_server_error();
    let yaml = shape.yaml;
    let text = bytes.clone();
    let work = move || std::str::from_utf8(&text).ok().and_then(|text| shape.apply(text, failed));
    let shaped = match bytes.len() > LONG {
        true => tokio::task::spawn_blocking(work).await.unwrap_or_default(),
        false => work(),
    };
    let Some(shaped) = shaped else { return Response::from_parts(parts, Body::from(bytes)) };
    parts.headers.remove(header::CONTENT_LENGTH);
    if yaml {
        parts.headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/yaml"));
    }
    Response::from_parts(parts, Body::from(shaped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shaped(query: &str, body: &str) -> String {
        Shape::of(Some(query), &HeaderMap::new()).unwrap().unwrap().apply(body, false).unwrap()
    }

    #[test]
    fn paths_pick_and_leave_out() {
        let body = r#"{"took":1,"_shards":{"total":1,"failed":0},"hits":{"total":{"value":4},"hits":[{"_id":"1","_source":{"o":{"x":"p","y":1},"a.b":2}},{"_id":"2"}]},"none":[]}"#;
        for (paths, wanted) in [
            ("hits.hits._id", r#"{"hits":{"hits":[{"_id":"1"},{"_id":"2"}]}}"#),
            ("**._id,took", r#"{"took":1,"hits":{"hits":[{"_id":"1"},{"_id":"2"}]}}"#),
            ("*.total", r#"{"_shards":{"total":1},"hits":{"total":{"value":4}}}"#),
            ("**.x", r#"{"hits":{"hits":[{"_source":{"o":{"x":"p"}}}]}}"#),
            ("hits.hits.**.y", r#"{"hits":{"hits":[{"_source":{"o":{"y":1}}}]}}"#),
            ("h*.h*.*.a\\.b", r#"{"hits":{"hits":[{"_source":{"a.b":2}}]}}"#),
            ("hits.total.value.more", "{}"),
            ("nothing", "{}"),
            ("_shards.*,-_shards.total", r#"{"_shards":{"failed":0}}"#),
            ("-hits,-_shards.*", r#"{"took":1,"none":[]}"#),
            (
                "-hits.hits.*,-took,-none",
                r#"{"_shards":{"total":1,"failed":0},"hits":{"total":{"value":4}}}"#,
            ),
            ("-**", "{}"),
            ("**", body),
            ("hits.**,-**.hits,-**.value,took", r#"{"took":1}"#),
        ] {
            assert_eq!(shaped(&format!("filter_path={paths}"), body), wanted, "{paths}");
        }
    }

    #[test]
    fn only_errors_are_told_in_full() {
        let shape = Shape::of(Some("filter_path=status,found"), &HeaderMap::new()).unwrap().unwrap();
        let error = r#"{"error":{"type":"a"},"status":404}"#;
        assert_eq!(shape.apply(error, true).unwrap(), error);
        for (body, wanted) in [
            (r#"{"_index":"i","_id":"1","found":false}"#, r#"{"found":false}"#),
            (r#"{"error":"alias [a] missing","status":404}"#, r#"{"status":404}"#),
            ("{}", "{}"),
        ] {
            assert_eq!(shape.apply(body, true).unwrap(), wanted, "{body}");
        }
    }

    #[test]
    fn untouched_unless_asked() {
        let of = |query: &str| Shape::of(Some(query), &HeaderMap::new());
        for query in ["", "size=1", "pretty=false", "filter_path=", "format=json", "q=pretty"] {
            assert!(of(query).unwrap().is_none(), "{query}");
        }
        assert!(of("pretty=maybe").is_err());
        assert!(of("format=cbor").is_err());
        assert!(of(&format!("filter_path={}", "a,".repeat(MAX_PATHS + 1))).is_err());
        assert!(of("pretty").unwrap().unwrap().pretty);
        assert_eq!(shaped("format=yaml", r#"{"a":[{"b":1}]}"#), "---\na:\n- b: 1\n");
    }

    #[test]
    fn traces_name_every_cause() {
        let shape = Shape::of(Some("error_trace"), &HeaderMap::new()).unwrap().unwrap();
        let body = r#"{"error":{"type":"a","reason":"b","caused_by":{"type":"c","reason":"d"},"root_cause":[{"type":"c","reason":"d"}]},"status":400}"#;
        let told = shape.apply(body, true).unwrap();
        let cause = r#"{"type":"c","reason":"d","stack_trace":"c: d"}"#;
        let whole = format!(
            r#"{{"error":{{"type":"a","reason":"b","caused_by":{cause},"root_cause":[{cause}],"stack_trace":"a: b\nCaused by: c: d"}},"status":400}}"#
        );
        assert_eq!(told, whole);
        assert_eq!(shape.apply(r#"{"error":"a"}"#, true).unwrap(), r#"{"error":"a"}"#);
    }
}
