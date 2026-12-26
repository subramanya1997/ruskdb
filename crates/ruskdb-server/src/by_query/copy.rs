//! What `_reindex` is asked for.

use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_metastore::Expand;
use ruskdb_script::Asked;
use ruskdb_search::request;
use ruskdb_search::{Params, SearchRequest};
use serde_json::{Map, Value};

use super::request::{COMMON, Kind, Options, Request, Routing, Target, all_found, max_docs_in, proceeds};
use crate::api::check_pipeline;
use crate::warnings::warn;

const SORTED: &str = "The sort option in reindex is deprecated. Instead consider using query filtering to \
                      find the desired subset of data.";

/// `error` as the reason why a field could not be read.
fn within(what: &str, field: &str, error: Error) -> Error {
    let cause = crate::api::describe(&error);
    let reason = format!("[{what}] failed to parse field [{field}]");
    Problem::bad("x_content_parse_exception", reason).because(cause).into()
}

fn unknown_field(what: &str, body: &Map<String, Value>) -> Result<()> {
    match body.keys().next() {
        None => Ok(()),
        Some(name) => {
            let reason = format!("[{what}] unknown field [{name}]");
            Err(Problem::bad("x_content_parse_exception", reason).into())
        }
    }
}

fn object(field: &str, value: Option<Value>) -> Result<Map<String, Value>> {
    match value {
        None => Ok(Map::new()),
        Some(Value::Object(object)) => Ok(object),
        Some(other) => {
            let reason = format!("[reindex] {field} doesn't support values like [{}]", java_text(&other));
            Err(Problem::bad("x_content_parse_exception", reason).into())
        }
    }
}

/// Another cluster to copy from. Nodes reach nothing but their bucket, which
/// clients see as a list of allowed hosts that has none on it.
fn refuse_remote(remote: Value) -> Error {
    let mut remote = match object("remote", Some(remote)) {
        Ok(remote) => remote,
        Err(error) => return error,
    };
    let Some(host) = remote.remove("host").map(|host| java_text(&host)) else {
        return Error::invalid("[host] must be specified to reindex from a remote cluster");
    };
    let place = host.split_once("://").and_then(|(_, rest)| {
        let place = rest.split('/').next()?;
        let (name, port) = place.rsplit_once(':')?;
        (!name.is_empty() && port.parse::<u16>().is_ok()).then(|| place.to_string())
    });
    let Some(place) = place else {
        return Error::invalid(format!(
            "[host] must be of the form [scheme]://[host]:[port](/[pathPrefix])? but was [{host}]"
        ));
    };
    for name in ["socket_timeout", "connect_timeout"] {
        if let Some(Err(error)) = remote.remove(name).map(|time| request::time_value(name, &java_text(&time)))
        {
            return within("reindex", "source", error);
        }
    }
    ["username", "password", "api_key", "headers"].iter().for_each(|name| drop(remote.remove(*name)));
    if !remote.is_empty() {
        let names: Vec<&str> = remote.keys().map(String::as_str).collect();
        return Error::invalid(format!("Unsupported fields in [remote]: [{}]", names.join(",")));
    }
    Error::invalid(format!("[{place}] not whitelisted in reindex.remote.whitelist"))
}

/// The indexes to copy from, as an expression.
fn indexes(given: Option<Value>) -> Result<String> {
    match given {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::Array(names)) => {
            let text = |name: &Value| match name {
                Value::Array(_) | Value::Object(_) | Value::Null => {
                    Err(Error::invalid("[index] has to be a name or a list of names"))
                }
                name => Ok(java_text(name)),
            };
            Ok(names.iter().map(text).collect::<Result<Vec<_>>>()?.join(","))
        }
        Some(name) => Ok(java_text(&name)),
    }
}

/// Where to copy to, and the pipeline that is to run on the way. What does not
/// go together is added to `wrong`.
fn target(
    mut body: Map<String, Value>,
    require_alias: bool,
    wrong: &mut Vec<String>,
) -> Result<(Target, Option<String>)> {
    let bad = |field: &str, reason: String| within("dest", field, Error::invalid(reason));
    let mut text = |name: &str| body.remove(name).filter(|value| !value.is_null()).map(|v| java_text(&v));
    let index = text("index").unwrap_or_default();
    if index.is_empty() {
        wrong.push("index must be specified".into());
    }
    let create = match text("op_type").as_deref() {
        None | Some("index") => false,
        Some("create") => true,
        Some(other) => {
            let reason = format!("opType must be 'create' or 'index', found: [{other}]");
            return Err(bad("op_type", reason));
        }
    };
    let external = match text("version_type").as_deref() {
        None | Some("internal") => None,
        Some("external" | "external_gt") => Some(false),
        Some("external_gte") => Some(true),
        Some(other) => return Err(bad("version_type", format!("No version type match [{other}]"))),
    };
    if create && external.is_some() {
        wrong.push("create operations only support internal versioning. use index instead".into());
    }
    let routing = match text("routing") {
        None => Routing::Keep,
        Some(routing) => match (routing.as_str(), routing.strip_prefix('=')) {
            ("keep", _) => Routing::Keep,
            ("discard", _) | (_, Some("")) => Routing::Discard,
            (_, Some(routing)) => Routing::Set(routing.to_string()),
            _ => {
                wrong.push("routing must be unset, [keep], [discard] or [=<some new value>]".into());
                Routing::Keep
            }
        },
    };
    let pipeline = text("pipeline");
    check_pipeline(pipeline.as_deref(), wrong);
    unknown_field("dest", &body)?;
    Ok((Target { index, require_alias, create, external, routing }, pipeline))
}

impl Request {
    /// `_reindex`.
    pub fn read_copy(path: &str, params: &Params, body: Value, may_create: bool) -> Result<Self> {
        params.allow(path, &[COMMON, &["require_alias"]])?;
        let mut body = match body {
            Value::Null => return Err(Problem::bad("parse_exception", "request body is required").into()),
            body => object("body", Some(body))?,
        };
        let mut source = object("source", body.remove("source"))?;
        let dest = object("dest", body.remove("dest"))?;
        let in_field = |name: &'static str| move |error| within("reindex", name, error);
        let conflicts = body.remove("conflicts").map_or(Ok(false), |given| proceeds(&java_text(&given)));
        let proceed = conflicts.map_err(in_field("conflicts"))?;
        let max = max_docs_in(&mut body).map_err(in_field("max_docs"))?;
        let script = match body.remove("script") {
            // A bare text would do elsewhere.
            Some(Value::String(_)) => {
                let reason = "[reindex] script doesn't support values of type: VALUE_STRING";
                return Err(Problem::bad("x_content_parse_exception", reason).into());
            }
            script => script.map(|script| Asked::read_field("reindex", "script", &script)).transpose()?,
        };
        unknown_field("reindex", &body)?;

        let options = match Options::read(params, max, proceed) {
            // Whatever the URL says about it has been read already.
            Err(error) if max.is_some() && params.get("max_docs").is_none() && about_max_docs(&error) => {
                return Err(within("reindex", "max_docs", error));
            }
            options => options?,
        };
        let remote = source.remove("remote");
        let indexes = indexes(source.remove("index"))?;
        let sized = source.contains_key("size");
        let mut search = SearchRequest::from_json(&Value::Object(source)).map_err(in_field("source"))?;
        if !sized {
            search.size = super::request::PAGE;
        }
        if let Some(remote) = remote {
            return Err(refuse_remote(remote));
        }

        let mut wrong = Vec::new();
        if search.slice.is_some() && options.slices.is_some_and(|slices| slices > 1) {
            wrong.push("can't specify both manual and automatic slicing at the same time".into());
        }
        if !search.sort.is_empty() {
            warn(SORTED.into());
        }
        let first = search.terminate_after;
        let search = all_found(search, &mut wrong)?;
        if indexes.is_empty() {
            wrong.push("use _all if you really want to copy from all existing indexes".into());
        }
        if !search.include_source {
            wrong.push("_source:false is not supported in this context".into());
        }
        let require_alias = params.flag("require_alias")?.unwrap_or(false);
        let target = target(dest, require_alias, &mut wrong);
        let (target, pipeline) = target.map_err(|error| match error {
            Error::Problem(problem) if problem.kind == "x_content_parse_exception" => {
                within("reindex", "dest", Error::Problem(problem))
            }
            error => error,
        })?;
        request::invalid(&wrong)?;
        let tells_versions = target.external.is_some();
        let (kind, expand) = (Kind::Copy(target), Expand::DOCUMENTS);
        Ok(Self {
            kind,
            indexes,
            expand,
            search,
            first,
            options,
            may_create,
            script,
            tells_versions,
            pipeline,
        })
    }
}

fn about_max_docs(error: &Error) -> bool {
    error.to_string().contains("[max_docs]")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read(url: &[(&str, &str)], body: Value) -> Result<Request> {
        let params = Params::new(url.iter().map(|(name, value)| (name.to_string(), value.to_string())));
        Request::read_copy("/_reindex", &params, body, true)
    }

    #[test]
    fn where_to_copy_from_and_to() {
        let body = json!({
            "source": { "index": ["a", "b"], "size": 5, "query": { "match_all": {} } },
            "dest": { "index": "c", "routing": "=x", "version_type": "external_gte" },
            "max_docs": 9, "conflicts": "proceed",
        });
        let request = read(&[("slices", "2")], body).unwrap();
        assert_eq!((request.indexes.as_str(), request.search.size), ("a,b", 5));
        assert_eq!((request.options.max_docs, request.options.proceed), (Some(9), true));
        let Kind::Copy(target) = request.kind else { panic!() };
        assert_eq!((target.external, target.routing), (Some(true), Routing::Set("x".into())));

        let (from, to) = (json!({ "index": "a" }), json!({ "index": "b" }));
        let host = |host: &str| json!({ "index": "a", "remote": { "host": host } });
        for (body, why) in [
            (json!(null), "request body is required"),
            (json!({}), "1: use _all if you really want to copy from all existing indexes;2: index must be"),
            (json!({ "source": from, "dest": to, "x": 1 }), "[reindex] unknown field [x]"),
            (json!({ "source": from, "dest": { "index": "b", "x": 1 } }), "failed to parse field [dest]"),
            (json!({ "source": { "index": "a", "x": 1 }, "dest": to }), "failed to parse field [source]"),
            (json!({ "source": { "index": "a", "_source": false }, "dest": to }), "_source:false is not"),
            (json!({ "source": from, "dest": { "index": "b", "routing": "x" } }), "routing must be unset"),
            (json!({ "source": from, "dest": to, "max_docs": 0 }), "failed to parse field [max_docs]"),
            (json!({ "source": from, "dest": to, "script": "1" }), "values of type: VALUE_STRING"),
            (json!({ "source": from, "dest": to, "script": {} }), "failed to parse field [script]"),
            (
                json!({ "source": from, "dest": { "index": "b", "pipeline": "" } }),
                "pipeline cannot be an empty",
            ),
            (json!({ "source": host("http://h:1"), "dest": to }), "[h:1] not whitelisted"),
            (json!({ "source": host("h"), "dest": to }), "[host] must be of the form"),
        ] {
            let found = read(&[], body).unwrap_err().to_string();
            assert!(found.contains(why), "{found}");
        }
        assert!(read(&[("conflicts", "proceed")], json!({ "source": from, "dest": to })).is_err());
    }
}
