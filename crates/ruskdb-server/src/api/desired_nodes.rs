//! `_internal/desired_nodes`: the nodes that an orchestrator wants, and
//! whether it may take one away.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::Uri;
use bytes::Bytes;
use ruskdb_common::{Error, Problem, Result, java_text};
use serde_json::{Map, Value, json};

use super::ApiResult;
use super::options::{Params, only_known, strict_flag};
use super::settings::nest;
use super::written::{Body, PARSE_EXCEPTION};
use crate::Node;
use crate::desired::{MAX_BYTES, Plan, Processors, Wanted};
use crate::units::{parse_time, size_text, size_unit};

const REQUEST: &str = "update_desired_nodes_request";
const NODE: &str = "desired_node";
const RANGE: &str = "processors_range";

const NAME: &str = "node.name";
const EXTERNAL_ID: &str = "node.external_id";
const ROLES: &str = "node.roles";

/// What nodes of Elasticsearch may do. A plan may be for either.
const KNOWN_ROLES: &[&str] = &[
    "data",
    "data_cold",
    "data_content",
    "data_frozen",
    "data_hot",
    "data_warm",
    "index",
    "ingest",
    "master",
    "ml",
    "remote_cluster_client",
    "search",
    "transform",
    "voting_only",
];

/// Processors are told apart up to the fifth decimal.
const PARTS_OF_A_PROCESSOR: f64 = 100_000.0;

type Checked<T> = std::result::Result<T, Problem>;

fn unparsable(reason: String) -> Problem {
    Problem::bad(PARSE_EXCEPTION, reason)
}

fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

/// A mistake in a field of what `parser` reads.
fn within(parser: &str, field: &str, mistake: Problem) -> Problem {
    unparsable(format!("[{parser}] failed to parse field [{field}]")).because(mistake)
}

/// A mistake that only shows once all fields have been read.
fn as_a_whole(parser: &str, mistake: Problem) -> Problem {
    unparsable(format!("Failed to build [{parser}] after last required field arrived")).because(mistake)
}

fn sort_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

fn unfit(parser: &str, field: &str, value: &Value) -> Problem {
    unparsable(format!("[{parser}] {field} doesn't support values of type: {}", sort_of(value)))
}

/// Refuses fields that `parser` does not have.
fn only(parser: &str, fields: &Map<String, Value>, known: &[&str]) -> Checked<()> {
    match fields.keys().find(|name| !known.contains(&name.as_str())) {
        Some(name) => Err(unparsable(format!("[{parser}] unknown field [{name}]"))),
        None => Ok(()),
    }
}

fn read_processors(parser: &str, field: &str, value: &Value) -> Checked<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => text.trim().parse::<f64>().map_err(|_| {
            let reason = format!("For input string: \"{text}\"");
            within(parser, field, Problem::bad("number_format_exception", reason))
        })?,
        _ => return Err(unfit(parser, field, value)),
    };
    if !(number > 0.0 && number.is_finite()) {
        let shown = match number {
            f64::INFINITY => "Infinity".into(),
            f64::NEG_INFINITY => "-Infinity".into(),
            number if number.is_nan() => "NaN".into(),
            number => format!("{number:.6}"),
        };
        let reason = format!("Only a positive number of [{field}] are allowed and [{shown}] was provided");
        return Err(within(parser, field, illegal(reason)));
    }
    Ok(match (number * PARTS_OF_A_PROCESSOR).round() {
        // Larger ones have no fifth decimal.
        parts if parts > 9e15 => number,
        parts => parts.max(1.0) / PARTS_OF_A_PROCESSOR,
    })
}

fn read_range(value: &Value) -> Checked<Processors> {
    let Value::Object(range) = value else { return Err(unfit(NODE, RANGE, value)) };
    let read = || {
        only(RANGE, range, &["min", "max"])?;
        let bound = |name: &str| range.get(name).map(|value| read_processors(RANGE, name, value)).transpose();
        let (min, max) = (bound("min")?, bound("max")?);
        let min = min.ok_or_else(|| illegal("Required [min]"))?;
        match max {
            Some(max) if min > max => Err(as_a_whole(
                RANGE,
                illegal(format!(
                    "min processors must be less than or equal to max processors and it was: min: {min:?} max: \
                     {max:?}"
                )),
            )),
            max => Ok(Processors::Within { min, max }),
        }
    };
    read().map_err(|mistake| within(NODE, RANGE, mistake))
}

/// `1.5gb` in bytes. -1 is for what is not known.
fn read_size(field: &str, value: &Value) -> Checked<i64> {
    let Value::String(text) = value else { return Err(unfit(NODE, field, value)) };
    let of_text = |mistake: Problem| within(NODE, field, mistake);
    let wrong = |reason: String| of_text(Problem::bad("parse_exception", reason));
    let as_size = format!("failed to parse setting [{field}] with value [{text}] as a size in bytes");
    let beyond = |limit: &str| {
        let cause = illegal(format!("Values {limit} bytes are not supported: {text}"));
        of_text(Problem::bad("parse_exception", as_size.as_str()).because(cause))
    };
    let given = text.trim();
    match given {
        "-1" | "-1b" => return Ok(-1),
        "0" => return Ok(0),
        _ => {}
    }
    let digits = given.bytes().take_while(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-')).count();
    let (number, unit) = given.split_at(digits);
    let Some(unit) = size_unit(unit.trim()) else {
        return Err(wrong(format!("{as_size}: unit is missing or unrecognized")));
    };
    if number.starts_with('-') {
        return Err(beyond("less than -1"));
    }
    let (whole, decimals) = number.split_once('.').unwrap_or((number, ""));
    if decimals.len() > 2 {
        let reason =
            format!("failed to parse setting [{field}] with more than two decimals in value [{text}]");
        return Err(wrong(reason));
    }
    // There are no parts of a byte, and a number has a digit somewhere.
    let is_number = if unit == 1 { !number.contains('.') } else { number != "." };
    let hundredths = format!("{whole}{decimals:0<2}").parse::<u128>().ok().filter(|_| is_number);
    let Some(hundredths) = hundredths else {
        let cause = Problem::bad("number_format_exception", format!("For input string: \"{number}\""));
        let reason = format!("failed to parse setting [{field}] with value [{text}]");
        return Err(of_text(Problem::bad("parse_exception", reason).because(cause)));
    };
    match hundredths.checked_mul(unit.into()).map(|bytes| i64::try_from(bytes / 100)) {
        Some(Ok(bytes)) => Ok(bytes),
        _ => Err(beyond(&format!("greater than {}", i64::MAX))),
    }
}

/// Reads the settings of nodes, for as long as there is room for them: one
/// that is deep inside of others has a long name.
struct Settings {
    room: usize,
}

impl Settings {
    fn take(&mut self, bytes: usize) -> Checked<()> {
        self.room = self.room.checked_sub(bytes).ok_or_else(too_large)?;
        Ok(())
    }

    /// Settings by their full names, however they were nested, and as text.
    fn read(&mut self, value: &Value) -> Checked<Map<String, Value>> {
        let Value::Object(given) = value else { return Err(unfit(NODE, "settings", value)) };
        let mut flat = Map::new();
        self.flatten(given, "", &mut flat).map_err(|mistake| match mistake.status {
            400 => within(NODE, "settings", mistake),
            _ => mistake,
        })?;
        // Lists may also be given as `a.0`, `a.1` and so on.
        let first = |name: &String| name.strip_suffix(".0").map(str::to_owned);
        let lists = flat.keys().filter_map(first).filter(|list| !flat.contains_key(list));
        for list in lists.collect::<Vec<_>>() {
            let elements = (0..).map_while(|at| match flat.get(&format!("{list}.{at}")) {
                Some(Value::String(text)) => Some(text.clone()),
                _ => None,
            });
            let elements: Vec<String> = elements.collect();
            (0..elements.len()).for_each(|at| drop(flat.remove(&format!("{list}.{at}"))));
            if !elements.is_empty() {
                flat.insert(list, elements.into());
            }
        }
        Ok(flat)
    }

    fn flatten(
        &mut self,
        given: &Map<String, Value>,
        above: &str,
        out: &mut Map<String, Value>,
    ) -> Checked<()> {
        for (name, value) in given {
            let name = if above.is_empty() { name.clone() } else { format!("{above}.{name}") };
            self.take(name.len())?;
            let value = match value {
                Value::Object(inner) => {
                    self.flatten(inner, &name, out)?;
                    continue;
                }
                Value::Null => Value::Null,
                Value::Array(list) => {
                    if list.iter().any(|value| value.is_null() || value.is_array() || value.is_object()) {
                        let reason = "only value lists are allowed in serialized settings";
                        return Err(Problem::bad("illegal_state_exception", reason));
                    }
                    list.iter().map(java_text).collect()
                }
                value => java_text(value).into(),
            };
            self.take(value.as_str().map_or(0, str::len))?;
            out.insert(name, value);
        }
        Ok(())
    }
}

fn too_large() -> Problem {
    let reason = format!("a plan of desired nodes may take at most {} KiB", MAX_BYTES >> 10);
    Problem::new(413, "illegal_argument_exception", reason)
}

/// The roles that a node is given, or `None` for all that there are.
fn roles(settings: &Map<String, Value>) -> Checked<Option<Vec<&str>>> {
    let roles: Vec<&str> = match settings.get(ROLES) {
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(list)) if !list.is_empty() => list.split(',').map(str::trim).collect(),
        _ => return Ok(None),
    };
    if let Some(role) = roles.iter().find(|role| !KNOWN_ROLES.contains(role)) {
        return Err(illegal(format!("unknown role [{role}]")));
    }
    if roles.contains(&"voting_only") && !roles.contains(&"master") {
        return Err(illegal("voting-only node must be master-eligible"));
    }
    Ok(Some(roles))
}

/// Reads one node, and returns it with its external id.
fn read_node(value: &Value, all_settings: &mut Settings) -> Checked<(String, Wanted)> {
    let Value::Object(given) = value else {
        return Err(unparsable(format!("[{NODE}] Expected START_OBJECT but was: {}", sort_of(value))));
    };
    only(NODE, given, &["settings", "processors", RANGE, "memory", "storage"])?;
    let settings = given.get("settings").map(|value| all_settings.read(value)).transpose()?;
    let exactly = given.get("processors").map(|value| read_processors(NODE, "processors", value));
    let range = given.get(RANGE).filter(|range| !range.is_null()).map(read_range).transpose()?;
    let size = |field: &str| given.get(field).map(|value| read_size(field, value)).transpose();
    let (exactly, memory, storage) = (exactly.transpose()?, size("memory")?, size("storage")?);
    let (Some(settings), Some(memory), Some(storage)) = (settings, memory, storage) else {
        let missing = ["settings", "memory", "storage"].into_iter().filter(|name| !given.contains_key(*name));
        return Err(illegal(format!("Required [{}]", missing.collect::<Vec<_>>().join(", "))));
    };
    let as_a_node = |mistake| as_a_whole(NODE, mistake);
    let processors = match (exactly, range) {
        (Some(number), None) => Processors::Exactly(number),
        (None, Some(range)) => range,
        (None, None) => {
            let reason = "processors or processors_range should be specified and none was specified";
            return Err(as_a_node(illegal(reason)));
        }
        (Some(_), Some(_)) => {
            let reason = "processors and processors_range were specified, but only one should be specified";
            return Err(as_a_node(illegal(reason)));
        }
    };
    // Nodes go by their names unless they are given something else.
    let id = [EXTERNAL_ID, NAME].iter().find_map(|name| settings.get(*name).filter(|id| !id.is_null()));
    let Some(id) = id.map(java_text).filter(|id| !id.trim().is_empty()) else {
        return Err(as_a_node(illegal(format!("[{NAME}] or [{EXTERNAL_ID}] is missing or empty"))));
    };
    roles(&settings).map_err(as_a_node)?;
    Ok((id, Wanted { settings, processors, memory, storage }))
}

/// Reads the nodes that a request wants, in its order.
fn read(body: &[u8]) -> Result<Vec<(String, Wanted)>> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(Problem::bad("parse_exception", "request body is required").into());
    }
    if body.len() > MAX_BYTES {
        return Err(too_large().into());
    }
    let whole = Body { text: body, name: REQUEST }.whole()?;
    let given: Map<String, Value> = serde_json::from_str(whole.get()).map_err(Error::internal)?;
    only(REQUEST, &given, &["nodes"])?;
    let nodes = match given.get("nodes") {
        None => return Err(illegal("Required [nodes]").into()),
        Some(Value::Array(nodes)) => nodes.as_slice(),
        Some(one @ Value::Object(_)) => std::slice::from_ref(one),
        Some(other) => return Err(unfit(REQUEST, "nodes", other).into()),
    };
    let mut settings = Settings { room: MAX_BYTES };
    let read = |node| {
        read_node(node, &mut settings).map_err(|mistake| match mistake.status {
            400 => within(REQUEST, "nodes", mistake),
            _ => mistake,
        })
    };
    Ok(nodes.iter().map(read).collect::<Checked<Vec<_>>>()?)
}

/// What a request puts, once it is known to make sense.
fn make(history: String, version: i64, nodes: Vec<(String, Wanted)>) -> Result<Plan> {
    let is_master = |wanted: &Wanted| match roles(&wanted.settings) {
        Ok(roles) => roles.is_none_or(|roles| roles.contains(&"master")),
        Err(_) => false,
    };
    let checks = [
        (history.trim().is_empty(), "historyID should not be empty"),
        (version < 0, "version must be positive"),
        (!nodes.iter().any(|(_, wanted)| is_master(wanted)), "nodes must contain at least one master node"),
    ];
    let wrong = checks.into_iter().filter(|(is_wrong, _)| *is_wrong);
    let wrong: String = wrong.enumerate().map(|(at, (_, what))| format!("{}: {what};", at + 1)).collect();
    if !wrong.is_empty() {
        let reason = format!("Validation Failed: {wrong}");
        return Err(Problem::bad("action_request_validation_exception", reason).into());
    }
    let (mut by_id, mut twice) = (BTreeMap::new(), BTreeSet::new());
    for (id, wanted) in nodes {
        if by_id.insert(id.clone(), wanted).is_some() {
            twice.insert(id);
        }
    }
    if !twice.is_empty() {
        let twice = twice.into_iter().collect::<Vec<_>>().join(", ");
        let reason = format!("Some nodes contain the same setting value [{twice}] for [{EXTERNAL_ID}]");
        return Err(Error::invalid(reason));
    }
    Ok(Plan { history, version, nodes: by_id, there: BTreeMap::new() })
}

/// Refuses parameters that an endpoint does not have, and times that are
/// none. There is no master to wait for, so they change nothing.
fn check(path: &str, params: &Params, known: &[&str]) -> Result<()> {
    only_known(path, params, known)?;
    for name in ["master_timeout", "timeout"] {
        if let Some(time) = params.get(name).filter(|time| *time != "-1") {
            parse_time(name, time)?;
        }
    }
    Ok(())
}

/// A plan as it is told, with whether each node is there where that is asked.
pub(super) fn describe(plan: &Plan, with_status: bool) -> Value {
    let size = |bytes: i64| u64::try_from(bytes).map_or_else(|_| "-1b".into(), size_text);
    let nodes = plan.nodes.iter().map(|(id, wanted)| {
        let mut out = json!({
            "settings": nest(wanted.settings.clone()),
            "memory": size(wanted.memory),
            "storage": size(wanted.storage),
        });
        match wanted.processors {
            Processors::Exactly(number) => out["processors"] = number.into(),
            Processors::Within { min, max: None } => out[RANGE] = json!({ "min": min }),
            Processors::Within { min, max } => out[RANGE] = json!({ "min": min, "max": max }),
        }
        if with_status {
            out["status"] = u8::from(plan.there.contains_key(id)).into();
        }
        out
    });
    json!({ "history_id": plan.history, "version": plan.version, "nodes": nodes.collect::<Vec<_>>() })
}

/// `GET /_internal/desired_nodes/_latest`.
pub(super) async fn latest(State(node): State<Node>, uri: Uri, Query(params): Query<Params>) -> ApiResult {
    check(uri.path(), &params, &["master_timeout"])?;
    match node.plan().await? {
        Some(plan) => Ok(Json(describe(&plan, false))),
        None => {
            let problem = Problem::new(404, "resource_not_found_exception", "Desired nodes not found");
            Err(Error::from(problem).into())
        }
    }
}

/// `PUT /_internal/desired_nodes/{history_id}/{version}`.
pub(super) async fn put(
    State(node): State<Node>,
    uri: Uri,
    Path((history, version)): Path<(String, String)>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    check(uri.path(), &params, &["dry_run", "master_timeout", "timeout"])?;
    let dry_run = strict_flag(&params, "dry_run")?.unwrap_or(false);
    let number = version.parse::<i64>().map_err(|_| {
        let cause = Problem::bad("number_format_exception", format!("For input string: \"{version}\""));
        illegal(format!("Failed to parse long parameter [version] with value [{version}]")).because(cause)
    });
    let plan = make(history, number.map_err(Error::from)?, read(&body)?)?;
    // A trial replaces nothing.
    let replaced = match dry_run {
        true => node.try_plan(&plan).await.map(|()| false)?,
        false => node.put_plan(&plan).await?,
    };
    Ok(Json(json!({ "replaced_existing_history_id": replaced, "dry_run": dry_run })))
}

/// `DELETE /_internal/desired_nodes`.
pub(super) async fn delete(
    State(node): State<Node>,
    uri: Uri,
    Query(params): Query<Params>,
) -> ApiResult<()> {
    check(uri.path(), &params, &["master_timeout", "timeout"])?;
    Ok(node.forget_plan().await?)
}

/// `POST /_internal/prevalidate_node_removal`: whether nodes can be taken
/// away, which they always can. Nodes only know of each other what the plan
/// says.
pub(super) async fn can_be_removed(
    State(node): State<Node>,
    uri: Uri,
    Query(params): Query<Params>,
) -> ApiResult {
    const WAYS: [(&str, &str); 3] =
        [("names", "node names"), ("ids", "node IDs"), ("external_ids", "node external IDs")];
    check(uri.path(), &params, &["names", "ids", "external_ids", "master_timeout", "timeout"])?;
    let given = |(name, what): (&'static str, _)| Some((name, what, params.get(name)?));
    let given: Vec<_> = WAYS.into_iter().filter_map(given).filter(|(.., list)| !list.is_empty()).collect();
    let [(way, what, list)] = given[..] else {
        let number = if given.is_empty() { "one" } else { "only one" };
        let reason = format!(
            "Validation Failed: 1: request must contain {number} of the parameters 'names', 'ids', or \
             'external_ids';"
        );
        return Err(Error::from(Problem::bad("action_request_validation_exception", reason)).into());
    };
    let mut there = node.plan().await?.map(|plan| plan.there).unwrap_or_default();
    there.insert(node.identity.name.clone(), node.identity.id.clone());
    let (mut found, mut unknown) = (BTreeMap::new(), BTreeSet::new());
    for asked in list.split(',') {
        // Their names are their external ids, too.
        match there.iter().find(|(name, id)| asked == if way == "ids" { *id } else { *name }) {
            Some((name, id)) => drop(found.insert(name, id)),
            None => drop(unknown.insert(asked)),
        }
    }
    if !unknown.is_empty() {
        let unknown = unknown.into_iter().collect::<Vec<_>>().join(", ");
        let reason = format!("could not resolve {what} [{unknown}]");
        return Err(Error::from(Problem::new(404, "resource_not_found_exception", reason)).into());
    }
    let result = json!({ "is_safe": true, "reason": "no_problems", "message": "" });
    let nodes = found
        .into_iter()
        .map(|(name, id)| json!({ "name": name, "id": id, "external_id": name, "result": result }));
    Ok(Json(json!({
        "is_safe": true,
        "message": "all that has been acknowledged is in the bucket, and any other node can serve it",
        "nodes": nodes.collect::<Vec<_>>(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(changes: Value) -> Value {
        let mut node = json!({
            "settings": { "node.name": "a" }, "processors": 8, "memory": "64gb", "storage": "128gb",
        });
        for (name, value) in changes.as_object().unwrap() {
            node[name] = value.clone();
        }
        json!({ "nodes": [node] })
    }

    fn plan(body: &Value) -> Result<Value> {
        let plan = make("h".into(), 1, read(body.to_string().as_bytes())?)?;
        Ok(describe(&plan, false)["nodes"][0].clone())
    }

    /// The answers are those of Elasticsearch 9.6.
    #[test]
    fn sizes_and_processors_as_they_are_shown() {
        for (given, shown) in [
            ("1024mb", "1gb"),
            ("1536mb", "1.5gb"),
            ("1.55gb", "1.5gb"),
            ("1k", "1kb"),
            ("1100b", "1kb"),
            ("0", "0b"),
            ("0.5gb", "512mb"),
            (".5gb", "512mb"),
            ("1.gb", "1gb"),
            ("2048gb", "2tb"),
            ("1 TB", "1tb"),
            ("123456789b", "117.7mb"),
            ("-1", "-1b"),
        ] {
            assert_eq!(plan(&node(json!({ "memory": given }))).unwrap()["memory"], shown, "{given}");
        }
        for (given, shown) in [
            (json!(8), 8.0),
            (json!(" 2.5 "), 2.5),
            (json!(8.1234567), 8.12346),
            (json!(8.123454), 8.12345),
            (json!(1e-6), 1e-5),
            (json!(1e300), 1e300),
        ] {
            assert_eq!(plan(&node(json!({ "processors": given }))).unwrap()["processors"], shown, "{given}");
        }
    }

    #[test]
    fn settings_however_they_are_nested() {
        let settings = json!({
            "node": { "name": 5, "attr": { "zone": 1, "on": true, "none": null, "few": ["p", 2] } },
            "l.0": "p", "l.1": "q", "l.3": "s", "deep": {},
        });
        let shown = plan(&node(json!({ "settings": settings }))).unwrap();
        let expected = json!({
            "node": { "name": "5", "attr": { "zone": "1", "on": "true", "none": null, "few": ["p", "2"] } },
            "l": ["p", "q"], "l.3": "s",
        });
        assert_eq!(shown["settings"], expected);
        // Each of them is short, but not its whole name.
        let mut deep = (0..50).map(|n| (n.to_string(), json!("x"))).collect::<Map<_, _>>();
        for _ in 0..60 {
            deep = Map::from_iter([("n".repeat(2000), deep.into())]);
        }
        deep.insert("node.name".into(), "a".into());
        let error = plan(&node(json!({ "settings": deep }))).unwrap_err().to_string();
        assert_eq!(error, too_large().reason);
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        let named = |more: Value| {
            let mut settings = json!({ "node.name": "a" });
            for (name, value) in more.as_object().unwrap() {
                settings[name] = value.clone();
            }
            json!({ "settings": settings })
        };
        let mut both = node(json!({ "processors_range": { "min": 1 } }));
        let mut neither = both.clone();
        both["nodes"][0]["processors"] = 1.into();
        neither["nodes"][0] = json!({ "settings": { "node.name": "a" }, "memory": "1b", "storage": "1b" });
        let mut twice = node(json!({}));
        let same = twice["nodes"][0].clone();
        twice["nodes"].as_array_mut().unwrap().push(same);
        for (body, why) in [
            (json!([]), "Expected START_OBJECT but was: START_ARRAY"),
            (json!({}), "Required [nodes]"),
            (json!({ "nodes": null }), "nodes doesn't support values of type: VALUE_NULL"),
            (json!({ "nodes": [] }), "1: nodes must contain at least one master node;"),
            (json!({ "nodes": {} }), "Required [settings, memory, storage]"),
            (json!({ "nodes": [1] }), "[desired_node] Expected START_OBJECT"),
            (node(json!({ "node_version": "9.0.0" })), "[desired_node] unknown field [node_version]"),
            (both, "processors and processors_range were specified"),
            (neither, "none was specified"),
            (twice, "Some nodes contain the same setting value [a] for [node.external_id]"),
            (node(json!({ "processors": 0 })), "[processors] are allowed and [0.000000] was provided"),
            (node(json!({ "processors": "NaN" })), "allowed and [NaN] was provided"),
            (node(json!({ "processors": null })), "processors doesn't support values of type: VALUE_NULL"),
            (node(json!({ "processors": "x" })), "For input string: \"x\""),
            (node(json!({ "memory": 5 })), "memory doesn't support values of type: VALUE_NUMBER"),
            (node(json!({ "memory": "5" })), "[memory] with value [5] as a size in bytes: unit is missing"),
            (node(json!({ "memory": "-5b" })), "Values less than -1 bytes are not supported: -5b"),
            (
                node(json!({ "storage": "1.555tb" })),
                "[storage] with more than two decimals in value [1.555tb]",
            ),
            (node(json!({ "storage": "9999999999999gb" })), "Values greater than 9223372036854775807 bytes"),
            (node(json!({ "storage": ".gb" })), "For input string: \".\""),
            (node(json!({ "storage": "1.5b" })), "For input string: \"1.5\""),
            (node(json!({ "settings": {} })), "[node.name] or [node.external_id] is missing or empty"),
            (node(named(json!({ "node.external_id": " " }))), "[node.external_id] is missing or empty"),
            (node(named(json!({ "x": [{}] }))), "only value lists are allowed"),
            (node(named(json!({ "node.roles": "master,cook" }))), "unknown role [cook]"),
            (node(named(json!({ "node.roles": ["voting_only"] }))), "must be master-eligible"),
            (
                node(named(json!({ "node.roles": ["data"] }))),
                "1: nodes must contain at least one master node;",
            ),
        ] {
            let error = plan(&body).unwrap_err();
            let mut last = match &error {
                Error::Problem(problem) => &**problem,
                error => &illegal(error.to_string()),
            };
            while let Some(cause) = &last.cause {
                last = cause;
            }
            assert!(last.reason.contains(why), "{body}: {error:?}");
        }
    }
}
