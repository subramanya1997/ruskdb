//! Alias endpoints.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::names::{aliases_of, check_plain, matches};
use ruskdb_metastore::{Alias, Expand};
use serde_json::{Map, Value, json};

use super::options::{Params, expand};
use super::{ApiResult, json_body};
use crate::Node;
use crate::aliases::{AliasAction, no_such_aliases, read_property};

/// Actions one request may ask for.
const MAX_ACTIONS: usize = 10_000;

/// `{"name": {"filter": ...}}`, as in the body of a request to create an
/// index and in templates.
pub(super) fn read_aliases(value: &Value) -> Result<BTreeMap<String, Alias>> {
    let refuse = |what: String| Error::from(Problem::bad("parse_exception", what));
    let aliases = match value {
        Value::Null => return Ok(BTreeMap::new()),
        Value::Object(aliases) => aliases,
        _ => return Err(refuse("key [aliases] must be an object".into())),
    };
    let mut out = BTreeMap::new();
    for (name, options) in aliases {
        let mut alias = Alias::default();
        let Some(options) = options.as_object() else {
            return Err(refuse(format!("alias [{name}] must be an object")));
        };
        for (key, value) in options {
            let read = read_property(&mut alias, key, value);
            read.ok_or_else(|| Error::invalid(format!("unknown field [{key}] in alias [{name}]")))??;
        }
        out.insert(name.clone(), alias);
    }
    Ok(out)
}

fn malformed(reason: String, cause: Option<Problem>) -> Error {
    let problem = Problem::bad("x_content_parse_exception", reason);
    match cause {
        Some(cause) => problem.because(cause).into(),
        None => problem.into(),
    }
}

/// One name or several.
fn names(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(name) => Some(vec![name.clone()]),
        Value::Array(names) => names.iter().map(|name| name.as_str().map(str::to_string)).collect(),
        _ => None,
    }
}

fn read_action(value: &Value) -> Result<AliasAction> {
    let mut entries = value.as_object().into_iter().flatten();
    let (Some((kind, options)), None) = (entries.next(), entries.next()) else {
        return Err(malformed("[alias_action] expected an object with one action".into(), None));
    };
    if !matches!(kind.as_str(), "add" | "remove" | "remove_index") {
        return Err(malformed(format!("[alias_action] unknown field [{kind}]"), None));
    }
    let Some(options) = options.as_object() else {
        return Err(malformed(format!("[{kind}] must be an object"), None));
    };
    let (mut indexes, mut aliases) = (None, None);
    let (mut alias, mut must_exist) = (Alias::default(), false);
    for (key, value) in options {
        let unknown = || malformed(format!("[{kind}] unknown field [{key}]"), None);
        let list = || names(value).ok_or_else(|| malformed(format!("[{kind}] invalid [{key}]"), None));
        match key.as_str() {
            "index" | "indices" => indexes = Some(list()?),
            "alias" | "aliases" if kind != "remove_index" => aliases = Some(list()?),
            "must_exist" if kind == "remove" => match value {
                Value::Bool(must) => must_exist = *must,
                Value::Null => {}
                _ => return Err(malformed(format!("[{kind}] [must_exist] must be true or false"), None)),
            },
            _ if kind == "add" => read_property(&mut alias, key, value).ok_or_else(unknown)??,
            _ => return Err(unknown()),
        }
    }
    let required = |what: &str| {
        let cause = Problem::bad("illegal_argument_exception", format!("One of {what} is required"));
        malformed("[aliases] failed to parse field [actions]".into(), Some(cause))
    };
    let indexes = indexes.filter(|list| !list.is_empty()).ok_or_else(|| required("[index] or [indices]"))?;
    if kind == "remove_index" {
        return Ok(AliasAction::RemoveIndex { indexes });
    }
    let names = aliases.filter(|list| !list.is_empty()).ok_or_else(|| required("[alias] or [aliases]"))?;
    Ok(match kind.as_str() {
        "add" => AliasAction::Add { indexes, names, alias },
        _ => AliasAction::Remove { indexes, names, must_exist },
    })
}

async fn change(node: &Node, actions: Vec<AliasAction>) -> ApiResult {
    // Seen through even if the caller goes away: indexes may have to be
    // deleted after the aliases have changed.
    let changing = tokio::spawn({
        let node = node.clone();
        async move { node.change_aliases(actions).await }
    });
    let outcomes = changing.await.map_err(Error::internal)??;
    let errors = outcomes.iter().any(|outcome| outcome.missing);
    let mut out = json!({ "acknowledged": true, "errors": errors });
    if errors {
        let results = outcomes.iter().map(|outcome| {
            let action =
                json!({ "type": outcome.action, "indices": outcome.indexes, "aliases": outcome.names });
            match outcome.missing {
                false => json!({ "action": action, "status": 200 }),
                true => {
                    let error = no_such_aliases(&outcome.names);
                    json!({ "action": action, "status": 404, "error": error })
                }
            }
        });
        out["action_results"] = results.collect();
    }
    Ok(Json(out))
}

/// `POST /_aliases`.
pub(super) async fn update_aliases(State(node): State<Node>, body: Bytes) -> ApiResult {
    let body = json_body(&body)?;
    if body.is_null() {
        return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
    }
    let mut actions = Vec::new();
    for (key, value) in body.as_object().into_iter().flatten() {
        match (key.as_str(), value) {
            ("actions", Value::Array(list)) if list.len() > MAX_ACTIONS => {
                return Err(Error::invalid(format!("at most {MAX_ACTIONS} actions in one request")).into());
            }
            ("actions", Value::Array(list)) => {
                actions = list.iter().map(read_action).collect::<Result<_>>()?;
            }
            ("actions", _) => return Err(malformed("[actions] must be a list".into(), None).into()),
            _ => return Err(malformed(format!("[aliases] unknown field [{key}]"), None).into()),
        }
    }
    if actions.is_empty() {
        return Err(Error::invalid("No action specified").into());
    }
    change(&node, actions).await
}

/// `PUT /{index}/_alias/{name}`.
pub(super) async fn put_alias(
    State(node): State<Node>,
    Path((index, name)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult {
    let body = json_body(&body)?;
    let (mut indexes, mut names, mut alias) = (vec![index], vec![name], Alias::default());
    match &body {
        Value::Null => {}
        Value::Object(options) => {
            for (key, value) in options {
                let unsupported = || Error::invalid(format!("Unsupported field [{key}]"));
                match (key.as_str(), value) {
                    ("index", Value::String(index)) => indexes = vec![index.clone()],
                    ("alias", Value::String(alias)) => names = vec![alias.clone()],
                    ("is_hidden", _) => return Err(unsupported().into()),
                    _ => read_property(&mut alias, key, value).ok_or_else(unsupported)??,
                }
            }
        }
        _ => return Err(Error::from(Problem::bad("parse_exception", "expected an object")).into()),
    }
    change(&node, vec![AliasAction::Add { indexes, names, alias }]).await
}

/// `DELETE /{index}/_alias/{name}`.
pub(super) async fn delete_alias(
    State(node): State<Node>,
    Path((index, name)): Path<(String, String)>,
) -> ApiResult {
    let names = name.split(',').map(str::to_string).collect();
    change(&node, vec![AliasAction::Remove { indexes: vec![index], names, must_exist: false }]).await
}

/// Aliases asked for by name and pattern. `-name` takes one back out, but
/// only once there is a pattern it could be taken from.
struct Wanted<'a> {
    /// (what, whether it is taken out).
    parts: Vec<(&'a str, bool)>,
}

impl<'a> Wanted<'a> {
    fn new(expression: &'a str) -> Self {
        let mut patterns = false;
        let parts = expression.split(',').map(|part| {
            patterns |= part.contains('*') || part == "_all";
            match part.strip_prefix('-') {
                Some(part) if patterns => (part, true),
                _ => (part, false),
            }
        });
        Self { parts: parts.collect() }
    }

    fn includes(&self, name: &str) -> bool {
        let hits = |part: &str| part == "_all" || matches(part, name);
        self.parts.iter().rev().find(|(part, _)| hits(part)).is_some_and(|(_, out)| !out)
    }

    /// Those asked for by their full name, and not taken out again, that are
    /// not among the `found`.
    fn missing(&self, found: &BTreeSet<String>) -> Vec<&'a str> {
        let plain = |(part, out): &&(&'a str, bool)| !out && !part.contains('*') && *part != "_all";
        let named: BTreeSet<&str> = self.parts.iter().filter(plain).map(|(part, _)| *part).collect();
        named.into_iter().filter(|name| self.includes(name) && !found.contains(*name)).collect()
    }
}

/// The aliases of the indexes an expression means, and what was asked for by
/// name and is not there.
async fn find(
    node: &Node,
    index: Option<&str>,
    name: Option<&str>,
    params: &Params,
) -> Result<(Map<String, Value>, Vec<String>)> {
    let expand = expand(params, Expand::EVERYTHING)?;
    check_plain(index.unwrap_or("_all"))?;
    let staleness = node.config.search.manifest_staleness;
    let (aliases, streams) = (node.metastore.aliases(staleness), node.metastore.streams(staleness));
    let (aliases, streams) = (aliases.await?, streams.await?);
    let wanted = name.map(Wanted::new);
    let (mut out, mut found) = (Map::new(), BTreeSet::new());
    for manifest in node.metastore.find(index.unwrap_or("_all"), &expand, staleness).await? {
        // The aliases of a data stream are not those of its indexes.
        let stream = streams.of(&manifest.config.name);
        let owner = stream.map_or(manifest.config.name.as_str(), |(name, _)| name);
        if out.contains_key(owner) {
            continue;
        }
        let mut of_owner = match stream {
            Some((name, stream)) => {
                aliases.of(name, &stream.id).map(|(name, alias)| (name.to_string(), alias.clone())).collect()
            }
            None => aliases_of(&aliases, &manifest),
        };
        if let Some(wanted) = &wanted {
            of_owner.retain(|name, _| wanted.includes(name));
            found.extend(of_owner.keys().cloned());
        }
        if of_owner.is_empty() && (wanted.is_some() || stream.is_some()) {
            continue;
        }
        out.insert(owner.to_string(), json!({ "aliases": of_owner }));
    }
    let missing = wanted.map(|wanted| wanted.missing(&found).into_iter().map(str::to_string).collect());
    Ok((out, missing.unwrap_or_default()))
}

async fn get(node: Node, index: Option<&str>, name: Option<&str>, params: &Params) -> ApiResult<Response> {
    let (mut out, missing) = find(&node, index, name, params).await?;
    let error = match missing.as_slice() {
        [] => return Ok(Json(Value::Object(out)).into_response()),
        [name] => format!("alias [{name}] missing"),
        names => format!("aliases [{}] missing", names.join(",")),
    };
    out.insert("error".into(), error.into());
    out.insert("status".into(), 404.into());
    Ok((StatusCode::NOT_FOUND, Json(Value::Object(out))).into_response())
}

/// `GET /_alias`.
pub(super) async fn get_all(State(node): State<Node>, Query(params): Query<Params>) -> ApiResult<Response> {
    get(node, None, None, &params).await
}

/// `GET /_alias/{name}`.
pub(super) async fn get_by_name(
    State(node): State<Node>,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    get(node, None, Some(&name), &params).await
}

/// `GET /{index}/_alias`.
pub(super) async fn get_of_index(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    get(node, Some(&index), None, &params).await
}

/// `GET /{index}/_alias/{name}`.
pub(super) async fn get_of_index_by_name(
    State(node): State<Node>,
    Path((index, name)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> ApiResult<Response> {
    get(node, Some(&index), Some(&name), &params).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As in Elasticsearch 9.6.
    #[test]
    fn names_of_aliases() {
        let all = ["a1", "a2", "b1", "b2", "c"];
        for (expression, found, missing) in [
            ("a*,b1", "a1 a2 b1", ""),
            ("b2,a*,-a1", "a2 b2", ""),
            ("a1,b1,-a*", "b1", ""),
            ("-a1,a*,-a2", "a1", "-a1"),
            ("-a1,-x,a*,-c", "a1 a2", "-a1 -x"),
            ("a*,-x,b*,-c", "a1 a2 b1 b2", ""),
            ("-x,-x*,-y", "", "-x"),
            ("a1,x,y", "a1", "x y"),
            ("x*", "", ""),
            ("_all", "a1 a2 b1 b2 c", ""),
        ] {
            let wanted = Wanted::new(expression);
            let names: BTreeSet<String> =
                all.iter().filter(|name| wanted.includes(name)).map(|name| name.to_string()).collect();
            assert_eq!(names.iter().cloned().collect::<Vec<_>>().join(" "), found, "{expression}");
            assert_eq!(wanted.missing(&names).join(" "), missing, "{expression}");
        }
    }
}
