//! `POST /{alias}/_rollover`.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_metastore::names::{date_name, row_of};
use ruskdb_metastore::{Row, now_ms};
use serde_json::{Value, json};

use super::aliases::read_aliases;
use super::conditions::validation_failed;
use super::error::describe;
use super::options::{Params, flag};
use super::{ApiResult, json_body};
use crate::Node;
use crate::rollover::{Condition, Measure};
use crate::templates::Content;
use crate::units::{parse_size, parse_time};
use crate::warnings::warn;

pub(super) async fn roll_over(
    state: State<Node>,
    Path(alias): Path<String>,
    params: Query<Params>,
    body: Bytes,
) -> ApiResult {
    make(state, &alias, None, params, &body).await
}

pub(super) async fn roll_over_to(
    state: State<Node>,
    Path((alias, index)): Path<(String, String)>,
    params: Query<Params>,
    body: Bytes,
) -> ApiResult {
    make(state, &alias, Some(&index), params, &body).await
}

async fn make(
    State(node): State<Node>,
    alias: &str,
    index: Option<&str>,
    Query(params): Query<Params>,
    body: &Bytes,
) -> ApiResult {
    let (lazy, dry_run) = (flag(&params, "lazy"), flag(&params, "dry_run"));
    let (request, conditions) = read(&json_body(body)?)?;
    let refuse = |reason: &str| Err(Error::invalid(reason).into());
    if lazy && !conditions.is_empty() {
        return refuse(
            "Lazy rollover can be used only without any conditions. Please remove the conditions from the request \
             body or the query parameter 'lazy'.",
        );
    }
    let (alias, row) = row_of(alias).map_err(|error| validation_failed(&[describe(&error).reason]))?;
    let target = date_name(alias, now_ms())?;
    let is_stream = node.metastore.streams(Duration::ZERO).await?.get(&target).is_some();
    let outcome = match is_stream {
        true if index.is_some() => {
            return refuse("new index name may not be specified when rolling over a data stream");
        }
        true if request != Content::default() => {
            return refuse(
                "aliases, mappings, and index settings may not be specified when rolling over a data stream",
            );
        }
        true => node.roll_over_stream(&target, row, &conditions, lazy, dry_run).await?,
        false if row == Row::Failures => {
            // Which may be refused for more than that.
            node.roll_over(alias, index, &request, &conditions, true).await?;
            return refuse("aliases/indices on the failure store is not supported");
        }
        false if lazy => {
            return refuse(
                "Lazy rollover can be applied only on a data stream. Please remove the query parameter 'lazy'.",
            );
        }
        false => node.roll_over(alias, index, &request, &conditions, dry_run).await?,
    };
    Ok(Json(json!({
        "acknowledged": outcome.done || outcome.postponed,
        "shards_acknowledged": outcome.done && node.is_usable(&outcome.new),
        "old_index": outcome.old.as_deref().unwrap_or("_none_"),
        "new_index": outcome.new,
        "rolled_over": outcome.done,
        "dry_run": dry_run,
        "lazy": lazy,
        "conditions": outcome.conditions,
    })))
}

fn unknown_field(place: &str, name: &str) -> Error {
    Problem::bad("x_content_parse_exception", format!("[{place}] unknown field [{name}]")).into()
}

fn read(body: &Value) -> Result<(Content, Vec<Condition>)> {
    let is_empty = |value: &Value| value.as_object().is_some_and(|value| value.is_empty());
    let mut request = Content::default();
    let mut conditions = Vec::new();
    for (key, value) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "settings" if !is_empty(value) => request.settings = Some(value.clone()),
            "mappings" if !is_empty(value) => request.mappings = Some(value.clone()),
            "aliases" if !is_empty(value) => request.aliases = Some(read_aliases(value)?),
            "settings" | "mappings" | "aliases" => {}
            "conditions" => conditions = read_conditions(value)?,
            other => return Err(unknown_field("rollover", other)),
        }
    }
    if !conditions.is_empty() && conditions.iter().all(|condition| condition.required) {
        let reason = "Validation Failed: 1: at least one max_* rollover condition must be set when using min_* \
                      conditions;";
        return Err(Problem::bad("action_request_validation_exception", reason).into());
    }
    Ok((request, conditions))
}

fn read_conditions(conditions: &Value) -> Result<Vec<Condition>> {
    let failed = |cause: Error| -> Error {
        let cause = match cause {
            Error::Problem(cause) => *cause,
            cause => Problem::bad("illegal_argument_exception", cause.to_string()),
        };
        let reason = "[rollover] failed to parse field [conditions]";
        Problem::bad("x_content_parse_exception", reason).because(cause).into()
    };
    let Some(conditions) = conditions.as_object() else {
        return Err(failed(Error::invalid("[conditions] must be an object")));
    };
    let read = |(name, value): (&String, &Value)| {
        let kind = name.split_once('_').and_then(|(kind, rest)| {
            let measure = Measure::ALL.into_iter().find(|measure| measure.name() == rest)?;
            matches!(kind, "min" | "max").then_some((kind == "min", measure))
        });
        let (required, measure) = kind.ok_or_else(|| unknown_field("rollover_conditions", name))?;
        if name == "max_size" {
            let text = "Use of the [max_size] rollover condition has been deprecated in favour of the \
                        [max_primary_shard_size] condition and will be removed in a later version";
            warn(text.into());
        }
        let text = java_text(value);
        let limit = match measure {
            Measure::Age => parse_time(name, &text)?,
            Measure::Size | Measure::ShardSize => parse_size(name, &text)?.into(),
            Measure::Docs | Measure::ShardDocs => text.parse::<u64>().map(u128::from).map_err(|_| {
                Error::invalid(format!("failed to parse field [{name}]: For input string: \"{text}\""))
            })?,
        };
        Ok(Condition { measure, required, limit })
    };
    conditions.iter().map(read).collect::<Result<_>>().map_err(failed)
}
