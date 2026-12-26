//! Where shards are, and requests to move them. The bucket holds the data of
//! all indexes and every node serves all of them, so there is nothing to
//! move, and no node whose vote would count.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use bytes::Bytes;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::{Expand, Manifest, Section};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::cluster::ROLES;
use super::options::{Params, strict_flag};
use super::{ApiResult, json_body, nodes};
use crate::warnings::warn;
use crate::{Node, machine};

const NO_MOVES: &str =
    "The bucket holds the data of every index and any node can serve it, so no shard has to be moved.";

/// Which shard a request wants to know about.
#[derive(Default)]
struct Asked {
    index: Option<String>,
    shard: Option<i64>,
    primary: Option<bool>,
    current_node: Option<String>,
}

const PARSER: &str = "cluster/allocation/explain";

impl Asked {
    fn read(params: &Params, body: &Value) -> Result<Self> {
        let refuse = |reason: String| Err(Problem::bad("x_content_parse_exception", reason).into());
        let mut asked = Self::default();
        let body = match body {
            Value::Null => return Self::from_params(params),
            Value::Object(body) if body.is_empty() => return Self::from_params(params),
            Value::Object(body) => body,
            _ => return refuse(format!("[{PARSER}] must be an object")),
        };
        for name in ["index", "shard", "primary", "current_node"] {
            if params.contains_key(name) {
                let reason = format!("request [/_{PARSER}] contains unrecognized parameter: [{name}]");
                return Err(Error::invalid(reason));
            }
        }
        for (name, value) in body {
            let understood = match name.as_str() {
                "index" => value.as_str().map(|index| asked.index = Some(index.into())),
                "current_node" => value.as_str().map(|node| asked.current_node = Some(node.into())),
                "shard" => {
                    let number = value.as_i64().or_else(|| value.as_str()?.parse().ok());
                    number.map(|shard| asked.shard = Some(shard))
                }
                "primary" => {
                    let flag = value.as_bool().or_else(|| value.as_str()?.parse().ok());
                    flag.map(|primary| asked.primary = Some(primary))
                }
                _ => return refuse(format!("[{PARSER}] unknown field [{name}]")),
            };
            if understood.is_none() {
                return refuse(format!("[{PARSER}] failed to parse field [{name}]"));
            }
        }
        Ok(asked)
    }

    fn from_params(params: &Params) -> Result<Self> {
        let shard = |text: &String| {
            text.parse().map_err(|_| {
                Error::invalid(format!("Failed to parse int parameter [shard] with value [{text}]"))
            })
        };
        Ok(Self {
            index: params.get("index").cloned(),
            shard: params.get("shard").map(shard).transpose()?,
            primary: strict_flag(params, "primary")?,
            current_node: params.get("current_node").cloned(),
        })
    }

    /// The shard, or `None` for any that is not in use and should be.
    fn shard(self) -> Result<Option<(String, i64, bool)>> {
        let missing =
            |(name, is_missing): (&str, bool)| is_missing.then(|| format!("{name} must be specified;"));
        match (self.index, self.shard, self.primary) {
            (None, None, None) => Ok(None),
            (Some(index), Some(shard), Some(primary)) => Ok(Some((index, shard, primary))),
            (index, shard, primary) => {
                let missing =
                    [("index", index.is_none()), ("shard", shard.is_none()), ("primary", primary.is_none())]
                        .into_iter()
                        .filter_map(missing);
                let missing: Vec<String> =
                    missing.enumerate().map(|(i, what)| format!("{}: {what}", i + 1)).collect();
                let reason = format!("Validation Failed: {}", missing.join(""));
                Err(Problem::bad("action_request_validation_exception", reason).into())
            }
        }
    }
}

fn disk_of(node: &Node) -> Value {
    let dir = &node.config.ingest.data_dir;
    let Some(disk) = machine::disk(dir) else { return json!({}) };
    let percent = |bytes: u64| (bytes as f64 * 1000.0 / disk.total.max(1) as f64).round() / 10.0;
    json!({
        "path": dir,
        "total_bytes": disk.total,
        "used_bytes": disk.used(),
        "free_bytes": disk.available,
        "free_disk_percent": percent(disk.available),
        "used_disk_percent": percent(disk.used()),
    })
}

/// How much room there is on the node, and how much the indexes take.
pub(super) fn cluster_info(node: &Node, found: &[Arc<Manifest>]) -> Value {
    let sizes = found
        .iter()
        .map(|manifest| (format!("[{}][0][p]_bytes", manifest.config.name), manifest.size_bytes().into()));
    let disk = disk_of(node);
    json!({
        "nodes": { &node.identity.id: {
            "node_name": node.identity.name, "least_available": disk, "most_available": disk,
        } },
        "shard_sizes": sizes.collect::<Map<_, _>>(),
    })
}

/// `_cluster/allocation/explain`: why a shard is where it is.
pub(super) async fn explain(
    State(node): State<Node>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let with_disk = strict_flag(&params, "include_disk_info")?.unwrap_or(false);
    let with_all = strict_flag(&params, "include_yes_decisions")?.unwrap_or(false);
    let asked = Asked::read(&params, &json_body(&body)?)?;
    if let Some(name) = &asked.current_node
        && !nodes::is_selected(&node, name)
    {
        return Err(Error::invalid(format!("failed to resolve [{name}], no matching nodes")).into());
    }
    let shard = asked.shard()?;
    let (found, damaged) = match &shard {
        None => node.survey_shards("*", &Expand::EVERYTHING).await?,
        Some((index, ..))
            if index.contains(['*', ',']) || index.starts_with(['-', '<']) || index == "_all" =>
        {
            return Err(Error::NotFound(format!("index [{index}]")).into());
        }
        Some((index, ..)) => {
            node.survey_shards(index, &Expand { closed: true, hidden: true, ..Expand::EXACTLY }).await?
        }
    };
    let mut out = match (shard, found.first(), damaged.into_iter().next()) {
        (Some((index, number, _)), ..) if number != 0 => {
            let problem = Problem::new(404, "shard_not_found_exception", "no such shard");
            let uuid = found.first().map_or("_na_", |manifest| &manifest.uuid);
            let problem = problem.with("index_uuid", uuid).with("shard", number.to_string());
            return Err(Error::from(problem.with("index", index)).into());
        }
        (Some((index, _, false)), ..) => {
            return Err(Error::invalid(format!(
                "unable to find any shards to explain: copies of index [{index}] are up to the bucket, so it has \
                 no replicas"
            ))
            .into());
        }
        (_, _, Some((index, error))) => json!({
            "index": index,
            "shard": 0,
            "primary": true,
            "current_state": "unassigned",
            "unassigned_info": { "reason": "ALLOCATION_FAILED", "details": error.to_string() },
            "can_allocate": "no",
            "allocate_explanation": match error {
                Error::Internal(_) => "The newest manifest of the index cannot be read, so no node can use it.",
                _ => "No node can use the index until that has changed, and it is opened again or \
                      [/_cluster/reroute?retry_failed] is called.",
            },
        }),
        (Some(_), Some(manifest), None) => started(&node, manifest, with_all),
        _ => {
            return Err(Error::invalid(
                "there are no unassigned shards to explain; to be told about another one, give its [index], \
                 [shard] and [primary]",
            )
            .into());
        }
    };
    if with_disk {
        out["cluster_info"] = cluster_info(&node, &found);
    }
    Ok(Json(out))
}

fn started(node: &Node, manifest: &Manifest, with_all: bool) -> Value {
    let who = &node.identity;
    let mut out = json!({
        "index": manifest.config.name,
        "shard": 0,
        "primary": true,
        "current_state": "started",
        "current_node": {
            "id": who.id,
            "name": who.name,
            "transport_address": who.address(),
            "attributes": {},
            "roles": ROLES,
        },
        "can_remain_on_current_node": "yes",
        "can_rebalance_cluster": "no",
        "can_rebalance_to_other_node": "no",
        "rebalance_explanation": NO_MOVES,
    });
    if with_all {
        // There are no rules that could have decided otherwise.
        out["can_remain_decisions"] = json!([]);
    }
    out
}

/// What each command to move a shard takes besides the index and the shard,
/// with what a flag is unless it is given.
const COMMANDS: &[(&str, &[&str], Option<&str>)] = &[
    ("move", &["from_node", "to_node"], None),
    ("cancel", &["node"], Some("allow_primary")),
    ("allocate_replica", &["node"], None),
    ("allocate_stale_primary", &["node"], Some("accept_data_loss")),
    ("allocate_empty_primary", &["node"], Some("accept_data_loss")),
];

/// Reads a command, and returns its name and parameters.
fn read_command(command: &Value) -> Result<(&'static str, Value)> {
    let refuse = |reason: String| Err(Problem::bad("parsing_exception", reason).into());
    let only =
        command.as_object().filter(|command| command.len() == 1).and_then(|command| command.iter().next());
    let Some((name, given)) = only else {
        return refuse("a command must be an object with its name as the only field".into());
    };
    let Some((name, nodes, flag)) = COMMANDS.iter().find(|(known, ..)| known == name) else {
        return refuse(format!("Unknown allocation command [{name}]"));
    };
    let Value::Object(given) = given else { return refuse(format!("[{name}] must be an object")) };
    if let Some(field) = given.keys().find(|field| {
        !["index", "shard"].contains(&field.as_str())
            && !nodes.contains(&field.as_str())
            && *flag != Some(field.as_str())
    }) {
        return refuse(format!("[{name}] unknown field [{field}]"));
    }
    let mut parameters = Map::new();
    for field in ["index", "shard"].iter().chain(*nodes) {
        match given.get(*field) {
            Some(value @ (Value::String(_) | Value::Number(_))) => {
                parameters.insert((*field).into(), value.clone())
            }
            _ => return refuse(format!("[{name}] missing [{field}] parameter")),
        };
    }
    if let Some(flag) = flag {
        let value = given.get(*flag).cloned().unwrap_or(Value::Bool(false));
        parameters.insert((*flag).into(), value);
    }
    Ok((name, parameters.into()))
}

/// `POST /_cluster/reroute`. Without commands it asks to look again at what
/// could be placed better, which is nothing, and with `retry_failed` at the
/// indexes that could not be used.
pub(super) async fn reroute(
    State(node): State<Node>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let dry_run = strict_flag(&params, "dry_run")?.unwrap_or(false);
    let retry_failed = strict_flag(&params, "retry_failed")?.unwrap_or(false);
    if params.contains_key("metric") {
        warn(
            "the [?metric] query parameter to the [POST /_cluster/reroute] API has no effect; its use will be \
             forbidden in a future version"
                .into(),
        );
    }
    let body = json_body(&body)?;
    if let Some(field) = body.as_object().and_then(|body| body.keys().find(|name| *name != "commands")) {
        let reason = format!("[cluster_reroute] unknown field [{field}]");
        return Err(Error::from(Problem::bad("x_content_parse_exception", reason)).into());
    }
    let commands = match body.get("commands") {
        None => &Vec::new(),
        Some(Value::Array(commands)) => commands,
        Some(_) => return Err(Error::invalid("[commands] must be an array").into()),
    };
    let commands = commands.iter().map(read_command).collect::<Result<Vec<_>>>()?;
    let mut out = json!({ "acknowledged": true });
    if strict_flag(&params, "explain")?.unwrap_or(false) {
        let explain = |(name, parameters): (&str, Value)| {
            let decider = format!("{name}_allocation_command");
            let decision = json!({ "decider": decider, "decision": "NO", "explanation": NO_MOVES });
            json!({ "command": name, "parameters": parameters, "decisions": [decision] })
        };
        out["explanations"] = commands.into_iter().map(explain).collect();
    } else if let Some((name, _)) = commands.first() {
        return Err(Error::invalid(format!("[{name}] cannot be done. {NO_MOVES}")).into());
    }
    if retry_failed && !dry_run {
        node.retry_unusable().await?;
    }
    Ok(Json(out))
}

/// Nodes that are not to vote on who is master. None ever does, so leaving
/// one out takes no waiting and changes nothing; they are only remembered.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct NotVoting {
    #[serde(default)]
    pub nodes: Vec<Excluded>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Excluded {
    node_id: String,
    node_name: String,
}

impl Section for NotVoting {
    const NAME: &'static str = "voting_config_exclusions";
}

/// Nodes that can be left out at a time, and how long their names may be.
const MAX_EXCLUDED: usize = 10;
const MAX_NAME: usize = 256;

/// `POST /_cluster/voting_config_exclusions`.
pub(super) async fn exclude_from_voting(
    State(node): State<Node>,
    Query(params): Query<Params>,
) -> ApiResult<()> {
    let given = |name: &str| params.get(name).filter(|list| !list.is_empty());
    let (list, by_id) = match (given("node_ids"), given("node_names")) {
        (Some(ids), None) => (ids, true),
        (None, Some(names)) => (names, false),
        _ => {
            return Err(Error::invalid(
                "Please set node identifiers correctly. One and only one of [node_name], [node_names] and \
                 [node_ids] has to be set",
            )
            .into());
        }
    };
    let who = &node.identity;
    let absent = || "_absent_".to_string();
    let mut excluded: Vec<Excluded> = Vec::new();
    for name in list.split(',').map(str::trim) {
        if name.is_empty() || name.len() > MAX_NAME {
            return Err(Error::invalid(format!("a node has a name of 1 to {MAX_NAME} bytes")).into());
        }
        let is_this = name == if by_id { &who.id } else { &who.name };
        let one = match (is_this, by_id) {
            (true, _) => Excluded { node_id: who.id.clone(), node_name: who.name.clone() },
            (false, true) => Excluded { node_id: name.into(), node_name: absent() },
            (false, false) => Excluded { node_id: absent(), node_name: name.into() },
        };
        if !excluded.contains(&one) {
            excluded.push(one);
        }
        if excluded.len() > MAX_EXCLUDED {
            break;
        }
    }
    let edit = |known: &mut NotVoting| {
        let new: Vec<&Excluded> = excluded.iter().filter(|one| !known.nodes.contains(one)).collect();
        let count = known.nodes.len();
        if count + new.len() > MAX_EXCLUDED {
            return Err(Error::invalid(format!(
                "add voting config exclusions request for [{list}] would add [{}] exclusions to the existing \
                 [{count}] which would exceed the maximum of [{MAX_EXCLUDED}]",
                new.len()
            )));
        }
        let new: Vec<Excluded> = new.into_iter().cloned().collect();
        known.nodes.extend(new);
        Ok(())
    };
    Ok(node.metastore.registry().update(edit).await?)
}

/// `DELETE /_cluster/voting_config_exclusions`.
pub(super) async fn forget_exclusions(
    State(node): State<Node>,
    Query(params): Query<Params>,
) -> ApiResult<()> {
    strict_flag(&params, "wait_for_removal")?;
    let edit = |known: &mut NotVoting| {
        known.nodes.clear();
        Ok(())
    };
    Ok(node.metastore.registry().update(edit).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shards_are_asked_about_in_full_or_not_at_all() {
        let ask = |body: Value| Asked::read(&Params::new(), &body).and_then(Asked::shard);
        assert!(ask(Value::Null).unwrap().is_none() && ask(json!({})).unwrap().is_none());
        let all = json!({ "index": "a", "shard": "0", "primary": "true" });
        assert_eq!(ask(all).unwrap(), Some(("a".into(), 0, true)));
        let error = ask(json!({ "shard": 1 })).unwrap_err().to_string();
        assert!(error.contains("1: index must be specified;2: primary must be specified;"), "{error}");
        for bad in [json!([]), json!({ "a": 1 }), json!({ "shard": null }), json!({ "primary": "maybe" })] {
            assert!(ask(bad.clone()).is_err(), "{bad}");
        }
        let params: Params = [("index".to_string(), "a".to_string())].into();
        assert!(Asked::read(&params, &json!({ "shard": 0 })).is_err(), "one place or the other");
    }

    #[test]
    fn commands() {
        let cancel = json!({ "cancel": { "index": "a", "shard": 9, "node": "n" } });
        let (name, parameters) = read_command(&cancel).unwrap();
        assert_eq!(name, "cancel");
        assert_eq!(parameters, json!({ "index": "a", "shard": 9, "node": "n", "allow_primary": false }));
        for bad in [
            json!(1),
            json!({}),
            json!({ "drop": {} }),
            json!({ "move": {}, "cancel": {} }),
            json!({ "move": { "index": "a", "shard": 0, "from_node": "n" } }),
            json!({ "cancel": { "index": "a", "shard": 0, "node": "n", "colour": 1 } }),
        ] {
            assert!(read_command(&bad).is_err(), "{bad}");
        }
    }
}
