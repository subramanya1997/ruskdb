//! Options of data streams: `/_data_stream/{names}/_options`, and the same in
//! templates. So far there are those of the failure store.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::{FailureOptions, Streams};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::bulk::token;
use super::conditions::validation_failed;
use super::data_streams::{chosen, done, select};
use super::options::Params;
use super::{ApiResult, json_body};
use crate::Node;
use crate::units::parse_time;

/// Where options are read, and what the parts are called in errors there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place {
    whole: &'static str,
    store: &'static str,
    lifecycle: &'static str,
    /// Whether `null` takes back what an earlier template says.
    resets: bool,
}

pub(super) const IN_TEMPLATE: Place = Place {
    whole: "data_stream_options_template",
    store: "failure_store_template",
    lifecycle: "lifecycle_template",
    resets: true,
};

const IN_REQUEST: Place = Place {
    whole: "put_data_stream_options_request",
    store: "failure_store",
    lifecycle: "lifecycle",
    resets: false,
};

fn unreadable(reason: String) -> Problem {
    Problem::bad("x_content_parse_exception", reason)
}

fn wrong_kind(place: &str, key: &str, value: &Value) -> Problem {
    unreadable(format!("[{place}] {key} doesn't support values of type: {}", token(value)))
}

fn within<T>(place: &str, key: &str, read: Result<T, Problem>) -> Result<T, Problem> {
    read.map_err(|cause| unreadable(format!("[{place}] failed to parse field [{key}]")).because(cause))
}

/// What is there makes no sense together.
fn not_built(place: &str, why: &str) -> Problem {
    let reason = format!("Failed to build [{place}] after last required field arrived");
    unreadable(reason).because(Problem::bad("illegal_argument_exception", why))
}

fn flag(place: &str, key: &str, value: &Value) -> Result<Value, Problem> {
    match value {
        Value::Bool(_) => Ok(value.clone()),
        Value::String(text) if text == "true" || text == "false" => Ok((text == "true").into()),
        Value::String(text) => {
            let reason = format!("Failed to parse value [{text}] as only [true] or [false] are allowed.");
            within(place, key, Err(Problem::bad("illegal_argument_exception", reason)))
        }
        _ => Err(wrong_kind(place, key, value)),
    }
}

impl Place {
    /// Reads `{"failure_store": {...}}` and returns it with all that goes
    /// without saying.
    pub fn read(&self, options: &Value) -> Result<Value> {
        let lifecycle = options.pointer("/failure_store/lifecycle");
        if lifecycle.and_then(|lifecycle| lifecycle.get("frozen_after")).is_some_and(|it| !it.is_null()) {
            let reason = "Failure store lifecycle does not support freezing, please remove the frozen_after \
                          configuration.";
            return Err(validation_failed(&[reason.into()]));
        }
        let mut out = Map::new();
        let Some(options) = options.as_object() else {
            let found = token(options);
            let reason = format!("[{}] Expected START_OBJECT but was: {found}", self.whole);
            return Err(unreadable(reason).into());
        };
        for (key, value) in options {
            let read = match (key.as_str(), value) {
                ("failure_store", Value::Object(store)) => {
                    within(self.whole, key, self.read_store(store).map(Value::Object))?
                }
                ("failure_store", Value::Null) => Value::Null,
                ("failure_store", _) => return Err(wrong_kind(self.whole, key, value).into()),
                _ => return Err(unreadable(format!("[{}] unknown field [{key}]", self.whole)).into()),
            };
            out.insert(key.clone(), read);
        }
        Ok(out.into())
    }

    fn read_store(&self, store: &Map<String, Value>) -> Result<Map<String, Value>, Problem> {
        let mut out = Map::new();
        for (key, value) in store {
            let read = match (key.as_str(), value) {
                ("enabled" | "lifecycle", Value::Null) if self.resets => Value::Null,
                ("enabled", _) => flag(self.store, key, value)?,
                ("lifecycle", Value::Object(lifecycle)) => {
                    within(self.store, key, self.read_lifecycle(lifecycle).map(Value::Object))?
                }
                ("lifecycle", _) => return Err(wrong_kind(self.store, key, value)),
                _ => return Err(unreadable(format!("[{}] unknown field [{key}]", self.store))),
            };
            out.insert(key.clone(), read);
        }
        if out.is_empty() {
            let why = "Failure store configuration should have at least one non-null configuration value.";
            return Err(not_built(self.store, why));
        }
        Ok(out)
    }

    fn read_lifecycle(&self, lifecycle: &Map<String, Value>) -> Result<Map<String, Value>, Problem> {
        let mut out = Map::from_iter([("enabled".to_string(), true.into())]);
        for (key, value) in lifecycle {
            match (key.as_str(), value) {
                ("enabled", _) => {
                    out.insert(key.clone(), flag(self.lifecycle, key, value)?);
                }
                ("data_retention", Value::Null) if self.resets => {
                    out.insert(key.clone(), Value::Null);
                }
                ("data_retention" | "downsampling" | "frozen_after", Value::Null) => {}
                ("data_retention", Value::String(text)) => {
                    let known = parse_time(key, text).map_err(crate::templates::problem);
                    within(self.lifecycle, key, known)?;
                    out.insert(key.clone(), text.clone().into());
                }
                ("data_retention", _) => return Err(wrong_kind(self.lifecycle, key, value)),
                ("downsampling", _) => {
                    let why = "Failure store lifecycle does not support downsampling, please remove the \
                               downsampling configuration.";
                    return Err(not_built(self.lifecycle, why));
                }
                _ => return Err(unreadable(format!("[{}] unknown field [{key}]", self.lifecycle))),
            }
        }
        Ok(out)
    }
}

/// `GET /_data_stream/{names}/_options`.
pub(super) async fn get(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    let describe = |(name, stream): (String, ruskdb_metastore::Stream)| {
        let mut out = json!({ "name": name });
        if let Some(options) = stream.failures.options {
            out["options"] = json!({ "failure_store": options });
        }
        out
    };
    let streams = chosen(&node, &names, &params).await?.into_iter().map(describe);
    Ok(Json(json!({ "data_streams": streams.collect::<Vec<_>>() })))
}

/// `PUT /_data_stream/{names}/_options`. What is not said is as if it never
/// had been.
pub(super) async fn put(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
    body: Bytes,
) -> ApiResult {
    let options = match json_body(&body)? {
        Value::Null => {
            return Err(Error::from(Problem::bad("parse_exception", "request body is required")).into());
        }
        options => IN_REQUEST.read(&options)?,
    };
    let Some(store) = options.get("failure_store").filter(|store| !store.is_null()) else {
        return Err(validation_failed(&["At least one option needs to be provided".into()]).into());
    };
    let options = FailureOptions::deserialize(store).map_err(Error::internal)?;
    change(&node, &names, &params, Some(options)).await
}

/// `DELETE /_data_stream/{names}/_options`.
pub(super) async fn delete(
    State(node): State<Node>,
    Path(names): Path<String>,
    Query(params): Query<Params>,
) -> ApiResult {
    change(&node, &names, &params, None).await
}

async fn change(node: &Node, names: &str, params: &Params, options: Option<FailureOptions>) -> ApiResult {
    let chosen = select(node, names, params, Duration::ZERO).await?;
    let edit = |streams: &mut Streams| {
        chosen.iter().try_for_each(|(name, _)| {
            streams.change(name, |stream| stream.failures.options.clone_from(&options))
        })
    };
    node.metastore.registry().update(edit).await?;
    done()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As in Elasticsearch 9.6.
    #[test]
    fn options_are_read() {
        let kept = json!({ "failure_store": { "lifecycle": { "enabled": true, "data_retention": "7d" } } });
        let short = json!({ "failure_store": { "lifecycle": { "data_retention": "7d" } } });
        assert_eq!(IN_REQUEST.read(&short).unwrap(), kept);
        for resets in [
            json!({ "failure_store": { "enabled": null, "lifecycle": null } }),
            json!({ "failure_store": null }),
            json!({ "failure_store": { "lifecycle": { "enabled": true, "data_retention": null } } }),
        ] {
            assert_eq!(IN_TEMPLATE.read(&resets).unwrap(), resets);
        }
        let store = |of: Value| json!({ "failure_store": of });
        let lifecycle = |of: Value| store(json!({ "lifecycle": of }));
        for (wrong, why) in [
            (json!([1]), "Expected START_OBJECT but was: START_ARRAY"),
            (json!({ "x": 1 }), "[put_data_stream_options_request] unknown field [x]"),
            (store(json!(5)), "failure_store doesn't support values of type: VALUE_NUMBER"),
            (store(json!({})), "at least one non-null configuration value"),
            (store(json!({ "enabled": null })), "enabled doesn't support values of type: VALUE_NULL"),
            (store(json!({ "enabled": "yes" })), "Failed to parse value [yes]"),
            (lifecycle(json!({ "data_retention": 5 })), "doesn't support values of type: VALUE_NUMBER"),
            (lifecycle(json!({ "data_retention": "5x" })), "with value [5x] as a time value"),
            (lifecycle(json!({ "data_retention": "-1" })), "negative durations are not supported"),
            (lifecycle(json!({ "downsampling": [] })), "does not support downsampling"),
            (lifecycle(json!({ "frozen_after": "1d" })), "does not support freezing"),
        ] {
            let error = json!(crate::api::describe(&IN_REQUEST.read(&wrong).unwrap_err())).to_string();
            assert!(error.contains(why), "{wrong}: {error}");
        }
    }
}
