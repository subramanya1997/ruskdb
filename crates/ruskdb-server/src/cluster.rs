//! Settings of the whole cluster. What is set for good is kept in the
//! registry; what is transient only this node knows, and only until it stops.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use ruskdb_common::{Error, Problem, Result, java_text};
use ruskdb_metastore::Section;
use ruskdb_metastore::names::matches;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Node;
use crate::units::parse_size;

/// Settings by their full names, as text.
pub type Settings = BTreeMap<String, String>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Persistent {
    #[serde(default)]
    pub settings: Settings,
}

impl Section for Persistent {
    const NAME: &'static str = "cluster_settings";
}

pub(crate) type Transient = Arc<RwLock<Settings>>;

/// Whether names of indexes to be deleted or closed have to be written out.
const REQUIRES_NAME: &str = "action.destructive_requires_name";
/// Whether writing to an index that does not exist creates it: `true`,
/// `false`, or patterns, those with a `-` for names that are not created.
const CREATES_INDEXES: &str = "action.auto_create_index";

/// The largest a pipeline may be, how many there may be, and how large they
/// may be together.
pub(crate) const MAX_PIPELINE_SIZE: &str = "ingest.pipeline.max_pipeline_size";
pub(crate) const MAX_PIPELINES: &str = "ingest.pipeline.max_pipelines";
pub(crate) const MAX_PIPELINES_SIZE: &str = "ingest.pipeline.max_total_metadata_size";

/// The settings that do something, with their defaults.
pub const DEFAULTS: &[(&str, &str)] = &[
    (CREATES_INDEXES, "true"),
    (REQUIRES_NAME, "true"),
    (MAX_PIPELINE_SIZE, "1mb"),
    (MAX_PIPELINES, "10000"),
    // They share the registry, which takes twice that.
    (MAX_PIPELINES_SIZE, "8mb"),
];

/// Settings and groups of settings that are kept for clients that set them,
/// and change nothing: what they are about does not exist here (shards that
/// move, a master, copies made by nodes), is bounded by the node itself
/// (memory), or is a choice between ways to the same result.
const IDLE: &[&str] = &[
    "cluster.auto_shrink_voting_configuration",
    "cluster.info.update.",
    "cluster.max_shards_per_node",
    "cluster.max_shards_per_node.frozen",
    "cluster.no_master_block",
    "cluster.persistent_tasks.allocation.",
    "cluster.routing.",
    "cluster.service.slow_master_task_logging_threshold",
    "cluster.service.slow_task_logging_threshold",
    "indices.breaker.",
    "indices.mapping.dynamic_timeout",
    "indices.mapping.max_in_flight_updates",
    "indices.recovery.",
    "logger.",
    "network.breaker.",
    "search.aggs.rewrite_to_filter_by_filter",
    "search.low_level_cancellation",
    "search.query_phase_parallel_collection_enabled",
    "search.worker_threads_enabled",
];

/// What may be allowed or not elsewhere, and always is here.
const ALLOWED: &[&str] = &["search.allow_expensive_queries", "search.default_allow_partial_results"];

/// Settings that Elasticsearch has and that would change what users get.
const NOT_YET: &[&str] = &[
    "action.",
    "cluster.blocks.",
    "cluster.remote.",
    "data_stream.",
    "data_streams.",
    "indices.",
    "ingest.",
    "repositories.",
    "script.",
    "search.",
    "slm.",
    "snapshot.",
    "synonyms.",
    "xpack.",
];

/// What a node is told when it is started, there and here.
const AT_START: &[&str] = &[
    "bootstrap.",
    "cluster.initial_master_nodes",
    "cluster.name",
    "discovery.",
    "gateway.",
    "http.",
    "network.",
    "node.",
    "path.",
    "thread_pool.",
    "transport.",
];

const LEVELS: &[&str] = &["off", "fatal", "error", "warn", "info", "debug", "trace", "all"];

/// Index patterns one setting may have.
const MAX_PATTERNS: usize = 1000;

/// Whether a name is one of these, or in one of these groups.
fn is_among(name: &str, known: &[&str]) -> bool {
    known.iter().any(|known| *known == name || (known.ends_with('.') && name.starts_with(known)))
}

fn check(kind: &str, name: &str, value: &str) -> Result<()> {
    let is_flag = matches!(value, "true" | "false");
    match name {
        REQUIRES_NAME if is_flag => Ok(()),
        REQUIRES_NAME => {
            let reason = format!("Failed to parse value [{value}] as only [true] or [false] are allowed.");
            Err(Error::invalid(reason))
        }
        CREATES_INDEXES if value.split(',').count() > MAX_PATTERNS => {
            Err(Error::invalid(format!("[{name}] takes at most {MAX_PATTERNS} patterns")))
        }
        CREATES_INDEXES => Ok(()),
        MAX_PIPELINE_SIZE | MAX_PIPELINES_SIZE => parse_size(name, value).map(drop),
        MAX_PIPELINES => match value.parse::<u32>() {
            Ok(_) => Ok(()),
            Err(_) => Err(Error::invalid(format!("Failed to parse value [{value}] for setting [{name}]"))),
        },
        _ if name.starts_with("logger.") && !LEVELS.contains(&value.to_ascii_lowercase().as_str()) => {
            Err(Error::invalid(format!("Unknown level constant [{}].", value.to_uppercase())))
        }
        _ if is_among(name, IDLE) || (value == "true" && ALLOWED.contains(&name)) => Ok(()),
        _ if is_among(name, NOT_YET) => {
            Err(Error::invalid(format!("{kind} setting [{name}] is not supported yet")))
        }
        _ if is_among(name, AT_START) => {
            Err(Error::invalid(format!("{kind} setting [{name}], not dynamically updateable")))
        }
        _ => Err(Error::invalid(format!("{kind} setting [{name}], not recognized"))),
    }
}

/// `{"a": {"b": 1}}` as `a.b` and 1.
fn flatten(value: &Value, path: String, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(inner) => {
            for (name, value) in inner {
                let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                flatten(value, path, out);
            }
        }
        value => out.push((path, value.clone())),
    }
}

/// Settings to change, `None` for those to take back, possibly several by a
/// pattern.
type Changes = Vec<(String, Option<String>)>;

fn read_changes(kind: &str, value: Option<&Value>) -> Result<Changes> {
    let flat = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(value @ Value::Object(_)) => {
            let mut flat = Vec::new();
            flatten(value, String::new(), &mut flat);
            flat
        }
        Some(_) => return Err(Problem::bad("parse_exception", format!("[{kind}] must be an object")).into()),
    };
    let change = |(name, value): (String, Value)| {
        let value = match value {
            Value::Null => None,
            Value::Array(list) => Some(list.iter().map(java_text).collect::<Vec<_>>().join(",")),
            value => Some(java_text(&value)),
        };
        if let Some(value) = &value {
            check(kind, &name, value)?;
        }
        Ok((name, value))
    };
    flat.into_iter().map(change).collect()
}

fn make(settings: &mut Settings, changes: &Changes) {
    for (name, value) in changes {
        match value {
            Some(value) => {
                settings.insert(name.clone(), value.clone());
            }
            None => settings.retain(|known, _| !matches(name, known)),
        }
    }
}

impl Node {
    pub async fn persistent_settings(&self, max_staleness: Duration) -> Result<Arc<Persistent>> {
        self.metastore.registry().read(max_staleness).await
    }

    pub fn transient_settings(&self) -> Settings {
        self.transient.read().clone()
    }

    /// Changes settings, given as `{"persistent": {...}, "transient": {...}}`.
    /// Returns those that have been given a value, of each kind.
    pub async fn change_settings(&self, body: &Value) -> Result<(Settings, Settings)> {
        let persistent = read_changes("persistent", body.get("persistent"))?;
        let transient = read_changes("transient", body.get("transient"))?;
        if persistent.is_empty() && transient.is_empty() {
            let reason = "Validation Failed: 1: no settings to update;";
            return Err(Problem::bad("action_request_validation_exception", reason).into());
        }
        if !persistent.is_empty() {
            let edit = |all: &mut Persistent| {
                make(&mut all.settings, &persistent);
                Ok(())
            };
            self.metastore.registry().update(edit).await?;
        }
        make(&mut self.transient.write(), &transient);
        let given = |changes: Changes| {
            changes.into_iter().filter_map(|(name, value)| Some((name, value?))).collect::<Settings>()
        };
        Ok((given(persistent), given(transient)))
    }

    pub(crate) async fn setting(&self, name: &str) -> Result<String> {
        if let Some(value) = self.transient.read().get(name) {
            return Ok(value.clone());
        }
        let persistent = self.persistent_settings(self.config.search.manifest_staleness).await?;
        let default =
            || DEFAULTS.iter().find(|(known, _)| *known == name).map(|(_, value)| value.to_string());
        Ok(persistent.settings.get(name).cloned().or_else(default).unwrap_or_default())
    }

    /// Refuses patterns, unless a setting allows them, for what cannot be
    /// undone or stops an index from being used: that is too easily done to
    /// more indexes than was meant.
    pub(crate) async fn require_names(&self, expression: &str) -> Result<()> {
        let all = expression.is_empty() || expression == "_all" || expression.contains('*');
        if all && self.setting(REQUIRES_NAME).await? == "true" {
            return Err(Error::invalid("Wildcard expressions or all indices are not allowed"));
        }
        Ok(())
    }

    /// Refuses to create an index that nobody has asked for, if the settings
    /// say so. A template of its own that allows it has the last word.
    pub(crate) async fn require_creation(&self, index: &str, allowed: Option<bool>) -> Result<()> {
        let setting = self.setting(CREATES_INDEXES).await?;
        let refuse = |why: String| {
            let reason = format!("no such index [{index}] and {why}");
            let problem = Problem::new(404, "index_not_found_exception", reason);
            Err(problem.with("index_uuid", "_na_").with("index", index).into())
        };
        if allowed == Some(true) || setting == "true" {
            return Ok(());
        }
        if setting == "false" {
            return refuse(format!("[{CREATES_INDEXES}] is [false]"));
        }
        for pattern in setting.split(',').map(str::trim) {
            let (creates, pattern) = match pattern.strip_prefix('-') {
                Some(pattern) => (false, pattern),
                None => (true, pattern.strip_prefix('+').unwrap_or(pattern)),
            };
            if matches(pattern, index) {
                return match creates {
                    true => Ok(()),
                    false => refuse(format!(
                        "[{CREATES_INDEXES}] contains [-{pattern}] which forbids automatic creation of the index"
                    )),
                };
            }
        }
        refuse(format!("[{CREATES_INDEXES}] ([{setting}]) doesn't match"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn settings_are_changed_and_taken_back() {
        let mut settings = Settings::new();
        let read = |value: Value| read_changes("persistent", Some(&value));
        let first = json!({
            "cluster": { "routing": { "allocation.enable": "none" } }, "action.auto_create_index": ["a*", "-b"],
        });
        make(&mut settings, &read(first).unwrap());
        assert_eq!(
            json!(settings),
            json!({ "action.auto_create_index": "a*,-b", "cluster.routing.allocation.enable": "none" })
        );
        make(&mut settings, &read(json!({ "cluster.*": null })).unwrap());
        assert_eq!(settings.len(), 1);
        for (bad, reason) in [
            (json!({ "cluster.name": "x" }), "not dynamically updateable"),
            (json!({ "colour": 1 }), "not recognized"),
            (json!({ "indices.breakers": 1 }), "not supported yet"),
            (json!({ "search": { "max_buckets": 3 } }), "not supported yet"),
            (json!({ "search.default_allow_partial_results": false }), "not supported yet"),
            (json!({ "action.destructive_requires_name": 1 }), "Failed to parse"),
            (json!({ "logger.a": "loud" }), "[LOUD]"),
            (json!(1), "must be an object"),
        ] {
            let error = read(bad.clone()).unwrap_err().to_string();
            assert!(error.contains(reason), "{bad}: {error}");
        }
        let without_effect = json!({
            "logger.a": "DEBUG", "indices.breaker.total.limit": "70%", "search.default_allow_partial_results": true,
        });
        read(without_effect).unwrap();
    }
}
