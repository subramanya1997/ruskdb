//! Sets of synonyms, and what they do to the indexes that use them.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::StatusCode;
use ruskdb_common::{Error, Problem, Result, SynonymRules};
use ruskdb_metastore::Expand;
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use super::conditions::validation_failed;
use super::documents::MAX_ID_BYTES;
use super::options::{Params, expand, hint, only_known};
use super::written::{Body, PARSE_EXCEPTION, sort_of};
use super::{ApiResult, describe};
use crate::Node;
use crate::synonyms::{MAX_RULES, Reloaded};

/// Largest body with rules. The rules themselves may take a quarter of that,
/// and the rest is for how they are written down.
pub(super) const MAX_BODY_BYTES: usize = 64 << 20;

/// Entries that are listed when a request does not say how many it wants, and
/// the furthest that lists go.
const USUAL_SIZE: i32 = 10;
const MAX_SIZE: i32 = 10_000;

/// Mistakes that are named at once, and how much of a body that cannot be read
/// is repeated.
const MAX_MISTAKES: usize = 100;
const MAX_ECHO: usize = 1000;

type Given = Query<Params>;

fn missing(what: String) -> Error {
    Problem::new(404, "resource_not_found_exception", what).into()
}

fn no_set(set: &str) -> Error {
    missing(format!("synonyms set [{set}] not found"))
}

fn flag(params: &Params, name: &str, usual: bool) -> Result<bool> {
    match params.get(name).map(String::as_str) {
        None => Ok(usual),
        Some("true" | "") => Ok(true),
        Some("false") => Ok(false),
        Some(other) => Err(Error::invalid(format!(
            "Failed to parse value [{other}] as only [true] or [false] are allowed."
        ))),
    }
}

/// Which part of a list is wanted.
fn page(params: &Params) -> Result<(usize, usize)> {
    let number = |name: &str, usual: i32| match params.get(name) {
        None => Ok(usual),
        Some(text) => text.parse::<i32>().map_err(|_| {
            let cause = Problem::bad("number_format_exception", format!("For input string: \"{text}\""));
            let reason = format!("Failed to parse int parameter [{name}] with value [{text}]");
            Error::from(Problem::bad("illegal_argument_exception", reason).because(cause))
        }),
    };
    let (from, size) = (number("from", 0)?, number("size", USUAL_SIZE)?);
    let mut problems = Vec::new();
    for (name, value) in [("from", from), ("size", size)] {
        if value < 0 {
            problems.push(format!("[{name}] must be a positive integer"));
        } else if value > MAX_SIZE {
            problems.push(format!("[{name}] must be less than or equal to {MAX_SIZE}"));
        }
    }
    if i64::from(from) + i64::from(size) > i64::from(MAX_SIZE) {
        let reason = "Too many results to retrieve. [from] + [size] must be less than or equal to";
        problems.push(format!("{reason} {MAX_SIZE}"));
    }
    match problems.is_empty() {
        true => Ok((from as usize, size as usize)),
        false => Err(validation_failed(&problems)),
    }
}

/// `GET /_synonyms`: the sets and how many rules they have.
pub(super) async fn list(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Query(params): Given,
) -> ApiResult {
    only_known(uri.path(), &params, &["from", "size"])?;
    let (from, size) = page(&params)?;
    let sets = node.metastore.synonym_sets(Duration::ZERO).await?;
    let some = sets.sets.iter().skip(from).take(size);
    let some = some.map(|(name, set)| json!({ "synonyms_set": name, "count": set.newest.rules }));
    Ok(Json(json!({ "count": sets.sets.len(), "results": some.collect::<Vec<_>>() })))
}

#[derive(Serialize)]
struct Rule<'a> {
    id: &'a str,
    synonyms: &'a str,
}

/// `GET /_synonyms/{set}`: its rules, by their ids.
pub(super) async fn get(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Path(set): Path<String>,
    Query(params): Given,
) -> ApiResult {
    only_known(uri.path(), &params, &["from", "size", "search_after"])?;
    let after = params.get("search_after");
    if after.is_some() && params.contains_key("from") {
        return Err(Error::invalid("[from] and [search_after] cannot be used together").into());
    }
    let (from, size) = page(&params)?;
    let rules = node.metastore.rules_of_set(&set).await?;
    let start = match after.filter(|after| !after.is_empty()) {
        Some(after) => std::ops::Bound::Excluded(after.as_str()),
        None => std::ops::Bound::Unbounded,
    };
    let some = rules.range::<str, _>((start, std::ops::Bound::Unbounded)).skip(from).take(size);
    let some: Vec<Rule<'_>> = some.map(|(id, synonyms)| Rule { id, synonyms }).collect();
    Ok(Json(json!({ "count": rules.len(), "synonyms_set": some })))
}

/// `GET /_synonyms/{set}/{rule}`.
pub(super) async fn get_rule(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Path((set, id)): Path<(String, String)>,
    Query(params): Given,
) -> ApiResult {
    only_known(uri.path(), &params, &[])?;
    let rules = node.metastore.rules_of_set(&set).await?;
    match rules.get(&id) {
        Some(synonyms) => Ok(Json(json!(Rule { id: &id, synonyms }))),
        None => Err(missing(format!("synonym rule [{id}] not found")).into()),
    }
}

/// A body that cannot be read, or not all of it.
fn unreadable(body: &[u8], cause: &Error) -> Error {
    let start = String::from_utf8_lossy(&body[..body.len().min(MAX_ECHO)]);
    let more = if body.len() > MAX_ECHO { "..." } else { "" };
    let reason = format!("Failed to parse: {start}{more}");
    Problem::bad("illegal_argument_exception", reason).because(describe(cause)).into()
}

fn read<'a, T>(
    text: &'a [u8],
    name: &'static str,
    read: impl FnOnce(&Body<'a>, &'a RawValue) -> Result<T>,
) -> Result<T> {
    let body = Body { text, name };
    let whole = match text.iter().all(u8::is_ascii_whitespace) {
        true => {
            let reason = format!("[1:0] [{name}] Expected START_OBJECT but was: null");
            Err(Problem::bad(PARSE_EXCEPTION, reason).into())
        }
        false => body.whole(),
    };
    whole.and_then(|whole| read(&body, whole)).map_err(|cause| unreadable(text, &cause))
}

fn unknown_field(body: &Body<'_>, name: &str, key: &RawValue, known: &[&str]) -> Error {
    body.mistake(key, format!("unknown field [{name}]{}", hint(name, known)))
}

/// A rule from the members of an object, with its id if it may have one.
fn read_rule<'a>(
    body: &Body<'a>,
    object: &'a RawValue,
    may_have_id: bool,
) -> Result<(Option<String>, String)> {
    let known: &[&str] = if may_have_id { &["synonyms", "id"] } else { &["synonyms"] };
    let (mut id, mut synonyms) = (None, None);
    body.members(object, |name, key, value| {
        match (name, sort_of(value)) {
            ("synonyms", "VALUE_STRING") => synonyms = Some(body.string(value)?),
            ("id", "VALUE_STRING") if may_have_id => id = Some(body.string(value)?),
            ("id", "VALUE_NULL") if may_have_id => id = None,
            (_, sort) if known.contains(&name) => {
                return Err(body.mistake(value, format!("{name} doesn't support values of type: {sort}")));
            }
            _ => return Err(unknown_field(body, name, key, known)),
        }
        Ok(())
    })?;
    Ok((id, synonyms.ok_or_else(|| Error::invalid("Required [synonyms]"))?))
}

fn too_many(most: usize) -> Error {
    Error::invalid(format!("The number of synonym rules in a synonym set cannot exceed {most}"))
}

/// The rules of a set, of which there may be `most`. Those without an id get
/// one, by which they come in the order in which they were written. The last
/// one of an id counts.
fn read_set(text: &[u8], most: usize) -> Result<SynonymRules> {
    const FIELD: &str = "synonyms_set";
    let mut rules: Option<Vec<(Option<String>, String)>> = None;
    let mut over = false;
    read(text, FIELD, |body, whole| {
        let rule = Body { text, name: "synonym_rule" };
        body.members(whole, |name, key, value| {
            if name != FIELD {
                return Err(unknown_field(body, name, key, &[FIELD]));
            }
            if !matches!(sort_of(value), "START_ARRAY" | "START_OBJECT") {
                let reason = format!("{name} doesn't support values of type: {}", sort_of(value));
                return Err(body.mistake(value, reason));
            }
            let rules = rules.insert(Vec::new());
            body.entries(value, |entry| {
                let one = match sort_of(entry) {
                    "START_OBJECT" => read_rule(&rule, entry, true),
                    sort => Err(rule.mistake(entry, format!("Expected START_OBJECT but was: {sort}"))),
                };
                let one = one.map_err(|error| {
                    let what = format!("[{}] [{FIELD}] failed to parse field [{FIELD}]", body.place(entry));
                    Problem::bad(PARSE_EXCEPTION, what).because(describe(&error))
                })?;
                over = rules.len() >= most;
                match over {
                    true => Err(too_many(most)),
                    false => {
                        rules.push(one);
                        Ok(())
                    }
                }
            })
        })?;
        Ok(())
    })
    .map_err(|error| if over { too_many(most) } else { error })?;
    let rules = rules.ok_or_else(|| unreadable(text, &Error::invalid("Required [synonyms_set]")))?;
    check_rules(rules.iter().map(|(_, synonyms)| synonyms.as_str()))?;
    let mut ids = ulid::Generator::new();
    let mut new_id = || ids.generate().unwrap_or_else(|_| ulid::Ulid::new()).to_string().to_lowercase();
    Ok(rules.into_iter().map(|(id, synonyms)| (id.unwrap_or_else(&mut new_id), synonyms)).collect())
}

fn check_rules<'a>(rules: impl Iterator<Item = &'a str>) -> Result<()> {
    let mistakes: Vec<String> =
        rules.filter_map(ruskdb_analysis::mistake_in_rule).take(MAX_MISTAKES).collect();
    match mistakes.is_empty() {
        true => Ok(()),
        false => Err(validation_failed(&mistakes)),
    }
}

/// Refuses names that are too long, a set and a rule in it taken together.
fn check_names(set: &str, rule: Option<&str>) -> Result<()> {
    let name = match rule {
        Some(rule) => format!("{set}|{rule}"),
        None => set.to_string(),
    };
    match name.len() > MAX_ID_BYTES {
        true => Err(validation_failed(&[format!(
            "id [{name}] is too long, must be no longer than {MAX_ID_BYTES} bytes but was: {}",
            name.len()
        )])),
        false => Ok(()),
    }
}

async fn most_rules(node: &Node) -> Result<usize> {
    Ok(node.setting(MAX_RULES).await?.parse().unwrap_or(usize::MAX))
}

/// What a change came to, and what it did to the indexes unless they are not
/// to follow yet.
fn answer(node: &Node, result: &str, reloaded: Option<&Reloaded>) -> Value {
    let mut out = json!({ "result": result });
    if let Some(reloaded) = reloaded {
        out["reload_analyzers_details"] = describe_reload(node, reloaded);
    }
    out
}

/// Only this node searches with the new rules at once, so only it is named.
/// The others do so when they next look at the manifests of the indexes.
fn describe_reload(node: &Node, reloaded: &Reloaded) -> Value {
    let details = reloaded.analyzers.iter().map(|(index, analyzers)| {
        json!({
            "index": index,
            "reloaded_analyzers": analyzers,
            "reloaded_node_ids": [node.identity.id],
        })
    });
    let failed = reloaded.failed.len();
    let mut out = json!({
        "_shards": { "total": reloaded.total, "successful": reloaded.total - failed, "failed": failed },
        "reload_details": details.collect::<Vec<_>>(),
    });
    if failed > 0 {
        let failures = reloaded.failed.iter().map(|(index, error)| {
            let reason = describe(error);
            let status = StatusCode::from_u16(reason.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let status = status.canonical_reason().unwrap_or_default().to_uppercase().replace(' ', "_");
            json!({ "shard": 0, "index": index, "status": status, "reason": reason })
        });
        out["_shards"]["failures"] = failures.collect();
    }
    out
}

/// `PUT /_synonyms/{set}`: these rules and no others, or with `append` these
/// as well.
pub(super) async fn put(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Path(set): Path<String>,
    Query(params): Given,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    only_known(uri.path(), &params, &["refresh", "append"])?;
    let (refresh, append) = (flag(&params, "refresh", true)?, flag(&params, "append", false)?);
    let most = most_rules(&node).await?;
    let name = set.clone();
    let reading = move || {
        let rules = read_set(&body, most)?;
        check_names(&name, None)?;
        rules.keys().try_for_each(|id| check_names(&name, Some(id)))?;
        Ok::<_, Error>(rules)
    };
    let new = tokio::task::spawn_blocking(reading).await.map_err(Error::internal)??;
    let edit = move |known: Option<&SynonymRules>| {
        let mut rules = match known {
            Some(known) if append => known.clone(),
            _ => SynonymRules::new(),
        };
        rules.extend(new.iter().map(|(id, rule)| (id.clone(), rule.clone())));
        if rules.len() > most {
            return Err(too_many(most));
        }
        Ok((Some(rules), known.is_some()))
    };
    let (known, reloaded) = node.change_synonyms(set, append, refresh, edit).await?;
    let (status, result) = if known { (StatusCode::OK, "updated") } else { (StatusCode::CREATED, "created") };
    Ok((status, Json(answer(&node, result, reloaded.as_ref()))))
}

/// `PUT /_synonyms/{set}/{rule}`.
pub(super) async fn put_rule(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Path((set, id)): Path<(String, String)>,
    Query(params): Given,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    only_known(uri.path(), &params, &["refresh"])?;
    let refresh = flag(&params, "refresh", true)?;
    let reading = move || {
        let (_, rule) = read(&body, "synonyms", |body, whole| read_rule(body, whole, false))?;
        check_rules(std::iter::once(rule.as_str()))?;
        Ok::<_, Error>(rule)
    };
    let rule = tokio::task::spawn_blocking(reading).await.map_err(Error::internal)??;
    let most = most_rules(&node).await?;
    let name = set.clone();
    let edit = move |known: Option<&SynonymRules>| {
        let mut rules = known.ok_or_else(|| no_set(&name))?.clone();
        check_names(&name, Some(&id))?;
        let count = rules.len();
        let before = rules.insert(id.clone(), rule.clone());
        if before.is_none() && count >= most {
            return Err(too_many(most));
        }
        Ok((Some(rules), before.is_some()))
    };
    let (known, reloaded) = node.change_synonyms(set, true, refresh, edit).await?;
    let (status, result) = if known { (StatusCode::OK, "updated") } else { (StatusCode::CREATED, "created") };
    Ok((status, Json(answer(&node, result, reloaded.as_ref()))))
}

/// `DELETE /_synonyms/{set}/{rule}`.
pub(super) async fn delete_rule(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Path((set, id)): Path<(String, String)>,
    Query(params): Given,
) -> ApiResult {
    only_known(uri.path(), &params, &["refresh"])?;
    let refresh = flag(&params, "refresh", true)?;
    let name = set.clone();
    let edit = move |known: Option<&SynonymRules>| {
        let mut rules = known.ok_or_else(|| no_set(&name))?.clone();
        match rules.remove(&id) {
            Some(_) => Ok((Some(rules), ())),
            None => Err(missing(format!("synonym rule [{id}] not found on synonyms set [{name}]"))),
        }
    };
    let ((), reloaded) = node.change_synonyms(set, true, refresh, edit).await?;
    Ok(Json(answer(&node, "deleted", reloaded.as_ref())))
}

/// `DELETE /_synonyms/{set}`.
pub(super) async fn delete(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Path(set): Path<String>,
    Query(params): Given,
) -> ApiResult {
    only_known(uri.path(), &params, &[])?;
    node.delete_synonyms(&set).await?;
    Ok(Json(json!({ "acknowledged": true })))
}

/// `GET|POST /{index}/_reload_search_analyzers`: makes indexes search with the
/// newest synonyms, those that use the set `resource` if there is one.
pub(super) async fn reload(
    State(node): State<Node>,
    OriginalUri(uri): OriginalUri,
    Path(index): Path<String>,
    Query(params): Given,
) -> ApiResult {
    let known = ["resource", "ignore_unavailable", "allow_no_indices", "expand_wildcards"];
    only_known(uri.path(), &params, &known)?;
    let expand = expand(&params, Expand::DOCUMENTS)?;
    let set = params.get("resource").map(String::as_str);
    let reloaded = node.reload_analyzers(&index, &expand, set).await?;
    Ok(Json(describe_reload(&node, &reloaded)))
}
