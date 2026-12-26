//! Lifecycles of data streams: `/_data_stream/{names}/_lifecycle`, the same in
//! templates, and what they come to for each index.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, IndexConfig, Problem, Result};
use ruskdb_metastore::{
    Access, Expand, Expired, Expiry, Lifecycle, Manifest, Round, Row, Stream, Streams, now_ms,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::bulk::token;
use super::data_streams::{chosen, done, select};
use super::options::{Params, expand, flag};
use super::settings::date_text;
use super::stream_options::{not_built, read_flag, unreadable, within, wrong_kind};
use super::{ApiResult, json_body};
use crate::Node;
use crate::streams::{
    Aging, Limits, check, describe, lifecycle_of, named_policy, next_config, origin, parse_interval,
    policy_of, prefers_policy, thins_out,
};
use crate::templates::problem;
use crate::units::{parse_time, time_text};

/// What it is called in templates and answers.
pub(super) const LIFECYCLE: &str = "lifecycle";

const DOWNSAMPLING_METHODS: [&str; 2] = ["aggregate", "last_value"];

/// Where a lifecycle is read.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place {
    /// What it is called in errors there.
    pub name: &'static str,
    /// What it is the lifecycle of.
    pub row: Row,
    /// Whether `null` takes back what an earlier template says.
    pub resets: bool,
}

pub(super) const IN_TEMPLATE: Place = Place { name: "lifecycle_template", row: Row::Data, resets: true };

const IN_REQUEST: Place = Place { name: LIFECYCLE, row: Row::Data, resets: false };

fn read_round(value: &Value) -> Result<Round, Problem> {
    let place = "downsampling_round";
    let Value::Object(round) = value else {
        return Err(unreadable(format!("[{place}] Expected START_OBJECT but was: {}", token(value))));
    };
    let (mut after, mut fixed_interval) = (None, None);
    for (key, value) in round {
        let part = match key.as_str() {
            "after" => &mut after,
            "fixed_interval" => &mut fixed_interval,
            _ => return Err(unreadable(format!("[{place}] unknown field [{key}]"))),
        };
        let Value::String(text) = value else { return Err(wrong_kind(place, key, value)) };
        let read = if key == "after" { parse_time(key, text) } else { parse_interval(key, text) };
        within(place, key, read.map_err(problem))?;
        *part = Some(text.clone());
    }
    let missing = |name: &str| Problem::bad("illegal_argument_exception", format!("Required [{name}]"));
    let fixed_interval = fixed_interval.ok_or_else(|| missing("fixed_interval"))?;
    Ok(Round { after: after.ok_or_else(|| missing("after"))?, fixed_interval })
}

fn read_method(method: &str) -> Result<Value, Problem> {
    if DOWNSAMPLING_METHODS.contains(&method) {
        return Ok(method.into());
    }
    let known = DOWNSAMPLING_METHODS.join(", ");
    let reason = format!("Sampling method [{method}] is not one of the accepted methods [{known}].");
    Err(Problem::bad("illegal_argument_exception", reason))
}

impl Place {
    /// Reads a lifecycle and returns it with what goes without saying.
    pub fn read(&self, lifecycle: &Map<String, Value>) -> Result<Map<String, Value>, Problem> {
        let mut out = Map::from_iter([("enabled".to_string(), true.into())]);
        for (key, value) in lifecycle {
            let read = match (key.as_str(), value) {
                ("enabled", _) => read_flag(self.name, key, value)?,
                ("downsampling" | "frozen_after", Value::Null) if self.row == Row::Failures => continue,
                ("data_retention" | "downsampling" | "frozen_after", Value::Null) if !self.resets => continue,
                ("data_retention" | "downsampling" | "downsampling_method" | "frozen_after", Value::Null)
                    if self.resets =>
                {
                    Value::Null
                }
                ("data_retention" | "frozen_after", Value::String(text)) => {
                    within(self.name, key, parse_time(key, text).map_err(problem))?;
                    value.clone()
                }
                ("downsampling", _) if self.row == Row::Failures => {
                    let why = "Failure store lifecycle does not support downsampling, please remove the \
                               downsampling configuration.";
                    return Err(not_built(self.name, why));
                }
                ("downsampling", Value::Array(_) | Value::Object(_)) => {
                    let rounds = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
                    let rounds = rounds.iter().map(read_round).collect::<Result<Vec<_>, _>>();
                    json!(within(self.name, key, rounds)?)
                }
                ("downsampling_method", Value::String(method)) => {
                    within(self.name, key, read_method(method))?
                }
                ("data_retention" | "frozen_after" | "downsampling" | "downsampling_method", _) => {
                    return Err(wrong_kind(self.name, key, value));
                }
                _ => return Err(unreadable(format!("[{}] unknown field [{key}]", self.name))),
            };
            out.insert(key.clone(), read);
        }
        // Parts that a template takes back are none that it has.
        let lifecycle = to_lifecycle(&out).map_err(problem)?;
        check(&lifecycle).map_err(|why| not_built(self.name, &why))?;
        Ok(out)
    }

    /// The same, where it is part of something else.
    pub fn read_field(&self, whole: &str, key: &str, value: &Value) -> Result<Value> {
        let Value::Object(lifecycle) = value else { return Err(wrong_kind(whole, key, value).into()) };
        Ok(within(whole, key, self.read(lifecycle)).map(Value::Object)?)
    }
}

fn to_lifecycle(read: &Map<String, Value>) -> Result<Lifecycle> {
    Lifecycle::deserialize(read).map_err(Error::internal)
}

/// Adds to a lifecycle from a template what goes without saying.
pub(super) fn add_defaults(lifecycle: &mut Value) -> Result<()> {
    let read = Lifecycle::deserialize(&*lifecycle).map_err(Error::internal)?;
    let aging = Aging::of("", Row::Data, Some(&read), &Limits::default())?;
    lifecycle["rollover"] = describe(Some(&read), aging.as_ref(), true)["rollover"].take();
    Ok(())
}

/// The lifecycle of one row of a stream as it is shown. None if there is none.
pub(super) fn shown(
    name: &str,
    stream: &Stream,
    row: Row,
    limits: &Limits,
    defaults: bool,
) -> Result<Option<Value>> {
    let lifecycle = lifecycle_of(stream, row);
    let aging = Aging::of(name, row, lifecycle, limits)?;
    Ok((lifecycle.is_some() || aging.is_some()).then(|| describe(lifecycle, aging.as_ref(), defaults)))
}

/// `GET /_data_stream/{names}/_lifecycle`.
pub(super) async fn get(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let limits = node.limits(node.config.search.manifest_staleness).await?;
    let mut out = Vec::new();
    for (name, stream) in chosen(&node, &names, &params).await? {
        let mut described = json!({ "name": name });
        let lifecycle = shown(&name, &stream, Row::Data, &limits, flag(&params, "include_defaults"))?;
        if let Some(lifecycle) = lifecycle {
            described[LIFECYCLE] = lifecycle;
        }
        out.push(described);
    }
    Ok(Json(json!({ "data_streams": out, "global_retention": limits.describe() })))
}

/// `PUT /_data_stream/{names}/_lifecycle`. What is not said is as if it never
/// had been.
pub(super) async fn put(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let read = match json_body(&body)? {
        Value::Object(lifecycle) => IN_REQUEST.read(&lifecycle).map_err(Error::from)?,
        Value::Null => {
            return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
        }
        other => {
            let reason = format!("[{LIFECYCLE}] Expected START_OBJECT but was: {}", token(&other));
            return Err(Error::from(unreadable(reason)).into());
        }
    };
    change(&node, &names, &params, Some(to_lifecycle(&read)?)).await
}

/// `DELETE /_data_stream/{names}/_lifecycle`.
pub(super) async fn delete(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    change(&node, &names, &params, None).await
}

async fn change(node: &Node, names: &str, params: &Params, lifecycle: Option<Lifecycle>) -> ApiResult {
    let chosen = select(node, names, params, Duration::ZERO).await?;
    let templates = node.templates().await?;
    for (name, stream) in &chosen {
        let next = next_config(&templates, name, &stream.own).unwrap_or_default();
        if thins_out(lifecycle.as_ref(), next.mode()) {
            let reason = format!("[downsampling] of time series is not supported yet, as in [{name}]");
            return Err(Error::invalid(reason).into());
        }
    }
    let edit = |streams: &mut Streams| {
        chosen
            .iter()
            .try_for_each(|(name, _)| streams.change(name, |stream| stream.lifecycle.clone_from(&lifecycle)))
    };
    node.metastore.registry().update(edit).await?;
    done()
}

/// Why the lifecycle of its data stream does nothing to an index.
fn why_unmanaged(
    index: &str,
    of: Option<(&str, &Stream, Row)>,
    config: &IndexConfig,
    given_up: Option<&Expiry>,
) -> Option<String> {
    let Some((name, stream, row)) = of else {
        if let Some(Expiry { stream, retention, .. }) = given_up {
            return Some(format!(
                "Index [{index}] is about to be deleted: data stream [{stream}] has given it up, as it was older \
                 than [{retention}]."
            ));
        }
        return Some(format!(
            "Index [{index}] does not belong to a data stream, so it cannot be managed by data stream lifecycle."
        ));
    };
    let belongs = format!("Index [{index}] belongs to data stream [{name}] which");
    match lifecycle_of(stream, row) {
        None if row == Row::Data => {
            Some(format!("{belongs} does not have data stream lifecycle configuration."))
        }
        Some(lifecycle) if !lifecycle.enabled => {
            Some(format!("{belongs} has disabled data stream lifecycle."))
        }
        _ => policy_of(config).map(|policy| {
            format!(
                "Index [{index}] is to be managed by the lifecycle policy [{policy}], and there are none here; its \
                 data stream does it if [index.lifecycle.prefer_ilm] is [false]."
            )
        }),
    }
}

/// `GET /{index}/_lifecycle/explain`.
pub(super) async fn explain(
    State(node): State<Node>,
    Path(index): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let staleness = node.config.search.manifest_staleness;
    let (streams, expired) = node.metastore.registry().read_both::<Streams, Expired>(staleness).await?;
    let limits = node.limits(staleness).await?;
    let (defaults, human, now) = (flag(&params, "include_defaults"), flag(&params, "human"), now_ms());
    let of = |index: &str| {
        streams.of(index).map(|(name, stream)| {
            let is_failure = stream.failures.indexes.iter().any(|backing| backing.index == index);
            (name, stream, if is_failure { Row::Failures } else { Row::Data })
        })
    };
    // `last_change` is for an index that has come into its row in another way
    // than by a rollover: then that is what its age counts from.
    let explained = |manifest: &Manifest, last_change: Option<u64>| -> Result<Value> {
        let index = manifest.config.name.as_str();
        let of = of(index);
        let given_up = expired.of(index, &manifest.uuid);
        let reason = why_unmanaged(index, of, &manifest.config, given_up);
        let mut out = json!({ "index": index, "managed_by_lifecycle": reason.is_none() });
        let Some((name, stream, row)) = of.filter(|_| reason.is_none()) else {
            out["unmanaged_reason"] = reason.into();
            return Ok(out);
        };
        let mut say_when = |what: &str, since: &str, at: u64| -> Result<()> {
            out[format!("{what}_millis")] = at.into();
            if human {
                out[what] = date_text(at)?.into();
            }
            out[since] = since_then(at, now).into();
            Ok(())
        };
        let created_at = manifest.config.created_at_ms;
        say_when("index_creation_date", "time_since_index_creation", created_at)?;
        let backing = stream.row(row).iter().find(|backing| backing.index == index);
        let ended_at = backing.and_then(|backing| backing.ended_at_ms);
        if let Some(ended_at) = ended_at {
            say_when("rollover_date", "time_since_rollover", ended_at)?;
        }
        if let Some(changed_at) = ended_at.or(last_change) {
            // Earlier builds have accepted any text for the date.
            let since = origin(&manifest.config).ok().flatten().unwrap_or(changed_at);
            out["generation_time"] = since_then(since, now).into();
        }
        let after = lifecycle_of(stream, row).and_then(|lifecycle| lifecycle.frozen_after.as_ref());
        if let Some(after) = after {
            // Nothing happens then: old documents are in the bucket like all
            // others. So there is nothing to say about it afterwards.
            let age = u128::from(now.saturating_sub(ended_at.unwrap_or(now))) * 1_000_000;
            if age < parse_time("frozen_after", after)? {
                out["frozen_transition_status"] = "waiting".into();
            }
        }
        if let Some(lifecycle) = shown(name, stream, row, &limits, defaults)? {
            out[LIFECYCLE] = lifecycle;
        }
        Ok(out)
    };
    let mut out = Map::new();
    for manifest in node.metastore.find(&index, &expand(&params, Expand::INDEXES)?, staleness).await? {
        manifest.check(Access::ReadMetadata)?;
        let index = manifest.config.name.as_str();
        let is_followed = of(index).is_some_and(|(_, stream, row)| {
            let before_last = stream.row(row).split_last().map_or(&[][..], |(_, before)| before);
            before_last.iter().any(|it| it.index == index && it.ended_at_ms.is_none())
        });
        let last_change = match is_followed {
            true => node.metastore.last_change(index).await.map(Some),
            false => Ok(None),
        };
        let last_change = match last_change {
            // It has just been deleted.
            Err(Error::NotFound(_)) => None,
            last_change => last_change?,
        };
        out.insert(index.to_string(), explained(&manifest, last_change)?);
    }
    Ok(Json(json!({ "indices": out })))
}

fn since_then(at: u64, now: u64) -> String {
    time_text(u128::from(now.saturating_sub(at)) * 1_000_000)
}

/// Who sees to the age of an index, or would if it were there.
pub(super) fn managed_by(config: Option<&IndexConfig>, aging: Option<&Aging>) -> &'static str {
    match aging.is_some() && config.is_none_or(|config| policy_of(config).is_none()) {
        true => "Data stream lifecycle",
        false => "Unmanaged",
    }
}

/// Adds what the settings of an index say about policies.
pub(super) fn add_policy(out: &mut Value, config: Option<&IndexConfig>) {
    out["prefer_ilm"] = config.is_none_or(prefers_policy).into();
    if let Some(policy) = config.and_then(named_policy) {
        out["ilm_policy"] = policy.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As in Elasticsearch 9.6.
    #[test]
    fn lifecycles_are_read() {
        let round = json!({ "after": "1d", "fixed_interval": "1h" });
        for (given, request, template) in [
            (json!({}), json!({ "enabled": true }), json!({ "enabled": true })),
            (json!({ "enabled": "false" }), json!({ "enabled": false }), json!({ "enabled": false })),
            (
                json!({ "data_retention": null, "downsampling": null, "frozen_after": null }),
                json!({ "enabled": true }),
                json!({ "enabled": true, "data_retention": null, "downsampling": null, "frozen_after": null }),
            ),
            (
                json!({ "downsampling": round, "downsampling_method": "last_value", "frozen_after": "2d" }),
                json!({ "enabled": true, "downsampling": [round], "downsampling_method": "last_value",
                        "frozen_after": "2d" }),
                json!({ "enabled": true, "downsampling": [round], "downsampling_method": "last_value",
                        "frozen_after": "2d" }),
            ),
        ] {
            let given = given.as_object().unwrap();
            assert_eq!(Value::Object(IN_REQUEST.read(given).unwrap()), request);
            assert_eq!(Value::Object(IN_TEMPLATE.read(given).unwrap()), template);
        }
        for (wrong, why) in [
            (json!({ "x": 1 }), "[lifecycle] unknown field [x]"),
            (json!({ "enabled": null }), "enabled doesn't support values of type: VALUE_NULL"),
            (json!({ "data_retention": 5 }), "data_retention doesn't support values of type: VALUE_NUMBER"),
            (json!({ "data_retention": "-1" }), "negative durations are not supported"),
            (
                json!({ "frozen_after": "0d" }),
                "Failed to build [lifecycle] after last required field arrived",
            ),
            (json!({ "downsampling": {} }), "Required [fixed_interval]"),
            (json!({ "downsampling": [{ "fixed_interval": "1h" }] }), "Required [after]"),
            (json!({ "downsampling": [5] }), "[downsampling_round] Expected START_OBJECT"),
            (json!({ "downsampling": [{ "x": 5 }] }), "[downsampling_round] unknown field [x]"),
            (json!({ "downsampling": [] }), "at least one round"),
            (json!({ "downsampling_method": null }), "doesn't support values of type: VALUE_NULL"),
            (json!({ "downsampling_method": "x" }), "[x] is not one of the accepted methods"),
            (json!({ "downsampling_method": "aggregate" }), "when there is at least one downsampling round"),
        ] {
            let error = json!(IN_REQUEST.read(wrong.as_object().unwrap()).unwrap_err()).to_string();
            assert!(error.contains(why), "{wrong}: {error}");
        }
    }
}
