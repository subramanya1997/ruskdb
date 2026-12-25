//! Options every response takes: which parts of it to return and how to lay
//! them out. A request that asks for none of this is passed through untouched.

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
                    "format" => match value.as_str() {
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
            let names: Vec<String> =
                names.split('.').filter(|n| !n.is_empty()).map(|n| n.replace('\0', ".")).collect();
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
        // Errors are told in full.
        if self.filters() && !failed {
            let starts = |paths: &[Vec<String>]| (0..paths.len()).map(|path| (path, 0)).collect::<Vec<_>>();
            if !self.includes.is_empty() {
                node =
                    keep(node, &self.includes, &starts(&self.includes)).unwrap_or(Node::Object(Vec::new()));
            }
            node =
                leave_out(node, &self.excludes, &starts(&self.excludes)).unwrap_or(Node::Object(Vec::new()));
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

/// How far into which path.
type Places = Vec<(usize, usize)>;

/// Where `name` leads from `places`, and whether that is the end of a path.
fn step(paths: &[Vec<String>], places: &[(usize, usize)], name: &str) -> (Places, bool) {
    let mut next = Places::new();
    let mut add = |place| {
        if !next.contains(&place) {
            next.push(place);
        }
    };
    let mut ended = false;
    for &(path, at) in places {
        let names = &paths[path];
        // `**` stands for any number of names, also none.
        let mut at = at;
        while names[at] == "**" {
            add((path, at));
            at += 1;
            if at == names.len() {
                return (next, true);
            }
        }
        if ruskdb_common::glob(&names[at], name) {
            ended |= at + 1 == names.len();
            if at + 1 < names.len() {
                add((path, at + 1));
            }
        }
    }
    (next, ended)
}

/// What of `node` the paths lead to.
fn keep<'a>(node: Node<'a>, paths: &[Vec<String>], places: &Places) -> Option<Node<'a>> {
    match node {
        Node::Object(fields) => {
            let mut kept = Vec::new();
            for (key, value) in fields {
                let (next, ended) = step(paths, places, &tree::name(key));
                let value = match (ended, next.is_empty()) {
                    (true, _) => Some(value),
                    (false, true) => None,
                    (false, false) => keep(value, paths, &next),
                };
                kept.extend(value.map(|value| (key, value)));
            }
            (!kept.is_empty()).then_some(Node::Object(kept))
        }
        Node::Array(items) => {
            let kept: Vec<Node<'a>> =
                items.into_iter().filter_map(|item| keep(item, paths, places)).collect();
            (!kept.is_empty()).then_some(Node::Array(kept))
        }
        Node::Scalar(_) => None,
    }
}

/// `node` without what the paths lead to, and without what that leaves empty.
fn leave_out<'a>(node: Node<'a>, paths: &[Vec<String>], places: &Places) -> Option<Node<'a>> {
    if places.is_empty() {
        return Some(node);
    }
    match node {
        Node::Object(fields) if !fields.is_empty() => {
            let mut kept = Vec::new();
            for (key, value) in fields {
                let (next, ended) = step(paths, places, &tree::name(key));
                let value = if ended { None } else { leave_out(value, paths, &next) };
                kept.extend(value.map(|value| (key, value)));
            }
            (!kept.is_empty()).then_some(Node::Object(kept))
        }
        Node::Array(items) if !items.is_empty() => {
            let kept: Vec<Node<'a>> =
                items.into_iter().filter_map(|item| leave_out(item, paths, places)).collect();
            (!kept.is_empty()).then_some(Node::Array(kept))
        }
        node => Some(node),
    }
}

/// An error with what is known of how it came about: its causes.
fn with_traces(body: &str) -> Option<String> {
    fn add(error: &mut Value) {
        let mut trace = String::new();
        let mut at = Some(&*error);
        while let Some(cause) = at.filter(|cause| cause.is_object()) {
            let part = |key: &str| cause.get(key).and_then(Value::as_str).unwrap_or_default();
            if !trace.is_empty() {
                trace.push_str("\nCaused by: ");
            }
            trace.push_str(&format!("{}: {}", part("type"), part("reason")));
            at = cause.get("caused_by");
        }
        if let Some(fields) = error.as_object_mut() {
            fields.insert("stack_trace".into(), trace.into());
            fields.get_mut("caused_by").into_iter().for_each(add);
            for cause in fields.get_mut("root_cause").and_then(Value::as_array_mut).into_iter().flatten() {
                add(cause);
            }
        }
    }
    let mut body: Value = serde_json::from_str(body).ok()?;
    let error = body.get_mut("error").filter(|error| error.is_object())?;
    add(error);
    Some(body.to_string())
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
    let shaped = std::str::from_utf8(&bytes).ok().and_then(|text| {
        let failed = parts.status.is_client_error() || parts.status.is_server_error();
        shape.apply(text, failed)
    });
    let Some(shaped) = shaped else { return Response::from_parts(parts, Body::from(bytes)) };
    parts.headers.remove(header::CONTENT_LENGTH);
    if shape.yaml {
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
        let told: Value = serde_json::from_str(&shape.apply(body, true).unwrap()).unwrap();
        assert_eq!(told["error"]["stack_trace"], "a: b\nCaused by: c: d");
        assert_eq!(told["error"]["root_cause"][0]["stack_trace"], "c: d");
    }
}
