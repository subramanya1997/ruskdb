//! Settings of the whole cluster. What is set for good is kept in the
//! registry; what is transient only this node knows, and only until it stops.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use ruskdb_common::{Error, MetricScripts, Problem, Result, java_text};
use ruskdb_metastore::names::matches;
use ruskdb_metastore::{Metastore, Section};
use ruskdb_search::{AggregationRules, KeepAlive, LONGEST_KEPT, MAX_BUCKETS, Rule};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Node;
use crate::synonyms::MAX_RULES;
use crate::units::{parse_size, parse_time, time_text};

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

/// Which data streams keep the documents that they cannot take, unless they
/// say so themselves: patterns for their names.
pub(crate) const KEEPS_FAILURES: &str = "data_streams.failure_store.enabled";

/// How long data streams with a lifecycle keep documents if they do not say
/// so, and at most, and how long failure stores do. `-1` is for ever.
pub(crate) const RETENTION: &str = "data_streams.lifecycle.retention.default";
pub(crate) const MAX_RETENTION: &str = "data_streams.lifecycle.retention.max";
pub(crate) const FAILURES_RETENTION: &str = "data_streams.lifecycle.retention.failures_default";
const FOR_EVER: &str = "-1";

/// The shortest such time, in nanoseconds: what is shorter is a mistake, and
/// would delete almost everything.
const SHORTEST_RETENTION: u128 = 10_000_000_000;

/// Whether scripted metrics may only have the scripts that are listed: those
/// that requests bring along by what they say, stored ones by their names.
const ONLY_ALLOWED_METRICS: &str = "search.aggs.only_allowed_metric_scripts";
const ALLOWED_INLINE_METRICS: &str = "search.aggs.allowed_inline_metric_scripts";
const ALLOWED_STORED_METRICS: &str = "search.aggs.allowed_stored_metric_scripts";

/// How many buckets an answer may have, which is never more than nodes have
/// memory for.
const MOST_BUCKETS: &str = "search.max_buckets";

/// Whether a search that does not say so itself may answer with what it has
/// although an index has failed, or ran out of time.
const TAKES_PARTS: &str = "search.default_allow_partial_results";

/// How long scrolls and points in time are kept that do not say so, and how
/// long they may ask for: never for longer than nodes can keep them.
const USUAL_KEEP_ALIVE: &str = "search.default_keep_alive";
const LONGEST_KEEP_ALIVE: &str = "search.max_keep_alive";

/// Whether counts of words may come from the dictionary of their field.
const READS_COUNTS: &str = "search.aggs.rewrite_to_filter_by_filter";

/// Settings whose values are lists, kept as JSON: there may be commas in
/// scripts.
const LISTS: &[&str] = &[ALLOWED_INLINE_METRICS, ALLOWED_STORED_METRICS, KEEPS_FAILURES];

/// The settings that do something, with their defaults.
pub const DEFAULTS: &[(&str, &str)] = &[
    (CREATES_INDEXES, "true"),
    (REQUIRES_NAME, "true"),
    (KEEPS_FAILURES, "[]"),
    (RETENTION, FOR_EVER),
    (MAX_RETENTION, FOR_EVER),
    (FAILURES_RETENTION, "30d"),
    (MAX_PIPELINE_SIZE, "1mb"),
    (MAX_PIPELINES, "10000"),
    // They share the registry, which takes twice that.
    (MAX_PIPELINES_SIZE, "8mb"),
    (ONLY_ALLOWED_METRICS, "false"),
    (ALLOWED_INLINE_METRICS, "[]"),
    (ALLOWED_STORED_METRICS, "[]"),
    (MAX_RULES, "100000"),
    (MOST_BUCKETS, "65536"),
    (TAKES_PARTS, "true"),
    (USUAL_KEEP_ALIVE, "5m"),
    (LONGEST_KEEP_ALIVE, "24h"),
    (READS_COUNTS, "true"),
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
    "search.low_level_cancellation",
    "search.query_phase_parallel_collection_enabled",
    "search.worker_threads_enabled",
];

/// What may be allowed or not elsewhere, and always is here.
const ALLOWED: &[&str] = &["search.allow_expensive_queries"];

/// Settings that Elasticsearch has and that would change what users get.
const NOT_YET: &[&str] = &[
    "action.",
    "cluster.blocks.",
    "cluster.lifecycle.",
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
        REQUIRES_NAME | ONLY_ALLOWED_METRICS | TAKES_PARTS | READS_COUNTS if is_flag => Ok(()),
        REQUIRES_NAME | ONLY_ALLOWED_METRICS | TAKES_PARTS | READS_COUNTS => {
            let reason = format!("Failed to parse value [{value}] as only [true] or [false] are allowed.");
            Err(Error::invalid(reason))
        }
        CREATES_INDEXES if value.split(',').count() > MAX_PATTERNS => {
            Err(Error::invalid(format!("[{name}] takes at most {MAX_PATTERNS} patterns")))
        }
        KEEPS_FAILURES if read_list(value).len() > MAX_PATTERNS => {
            Err(Error::invalid(format!("[{name}] takes at most {MAX_PATTERNS} patterns")))
        }
        CREATES_INDEXES | KEEPS_FAILURES | ALLOWED_INLINE_METRICS | ALLOWED_STORED_METRICS => Ok(()),
        MAX_PIPELINE_SIZE | MAX_PIPELINES_SIZE => parse_size(name, value).map(drop),
        RETENTION | MAX_RETENTION | FAILURES_RETENTION if kind != "persistent" => {
            Err(Error::invalid(format!(
                "{kind} setting [{name}] is not supported: every node deletes old documents by it, so it has to be \
             persistent"
            )))
        }
        RETENTION | MAX_RETENTION | FAILURES_RETENTION if value == FOR_EVER => Ok(()),
        RETENTION | MAX_RETENTION | FAILURES_RETENTION => match parse_time(name, value)? {
            nanos if nanos >= SHORTEST_RETENTION => Ok(()),
            _ => Err(Error::invalid(format!("[{name}] has to be at least [10s], and not [{value}]"))),
        },
        MAX_PIPELINES | MAX_RULES => match value.parse::<u32>() {
            Ok(_) => Ok(()),
            Err(_) => Err(Error::invalid(format!("Failed to parse value [{value}] for setting [{name}]"))),
        },
        MOST_BUCKETS => match value.parse::<i64>() {
            Err(_) => Err(Error::invalid(format!("Failed to parse value [{value}] for setting [{name}]"))),
            Ok(..0) => Err(Error::invalid(format!(
                "Failed to parse value [{value}] for setting [{name}] must be >= 0"
            ))),
            Ok(most) if most > MAX_BUCKETS as i64 => Err(Error::invalid(format!(
                "{kind} setting [{name}] with more than [{MAX_BUCKETS}] is not supported yet"
            ))),
            Ok(_) => Ok(()),
        },
        USUAL_KEEP_ALIVE | LONGEST_KEEP_ALIVE => match parse_time(name, value)? {
            time if time > LONGEST_KEPT.as_nanos() => Err(Error::invalid(format!(
                "{kind} setting [{name}] with more than [{}] is not supported yet",
                time_text(LONGEST_KEPT.as_nanos())
            ))),
            _ => Ok(()),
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
            value if LISTS.contains(&name.as_str()) => Some(json!(list_of(&value)).to_string()),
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

/// The elements of a list, which may also be given as text with commas.
fn list_of(value: &Value) -> Vec<String> {
    match value {
        Value::Array(list) => list.iter().map(java_text).collect(),
        value => match java_text(value) {
            text if text.is_empty() => Vec::new(),
            text => text.split(',').map(|element| element.trim().to_string()).collect(),
        },
    }
}

fn read_list(kept: &str) -> Vec<String> {
    serde_json::from_str(kept).unwrap_or_default()
}

/// The value of a setting as it is shown.
pub(crate) fn shown(name: &str, value: &str) -> Value {
    if LISTS.contains(&name) { read_list(value).into() } else { value.into() }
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

/// Finds a setting: a transient one comes first, then a persistent one.
fn find(name: &str, transient: &Settings, persistent: &Settings) -> String {
    let default = || DEFAULTS.iter().find(|(known, _)| *known == name).map(|(_, value)| value.to_string());
    transient.get(name).or(persistent.get(name)).cloned().or_else(default).unwrap_or_default()
}

/// One of the times for which data streams keep documents, by the settings of
/// the cluster. `None` is for ever.
pub(crate) fn retention(name: &str, persistent: &Settings) -> Option<String> {
    Some(find(name, &Settings::new(), persistent)).filter(|time| time != FOR_EVER)
}

/// Finds the value of a setting by its name.
type Settled<'a> = dyn Fn(&str) -> String + 'a;

/// What `read` makes of the settings of the cluster, which it is given by
/// name. Those of other nodes count once they are `max_staleness` old.
fn rule<T: 'static>(
    metastore: &Metastore,
    transient: &Transient,
    max_staleness: Duration,
    read: fn(&Settled<'_>) -> T,
) -> Rule<T> {
    let (metastore, transient) = (metastore.clone(), transient.clone());
    Box::new(move || {
        let (metastore, transient) = (metastore.clone(), transient.clone());
        Box::pin(async move {
            let persistent = metastore.registry().read::<Persistent>(max_staleness).await?;
            let transient = transient.read();
            Ok(read(&|name| find(name, &transient, &persistent.settings)))
        })
    })
}

/// Which scripts scripted metrics may have.
pub(crate) fn metric_rules(
    metastore: &Metastore,
    transient: &Transient,
    max_staleness: Duration,
) -> Rule<MetricScripts> {
    rule(metastore, transient, max_staleness, |find| {
        let list = |name: &str| read_list(&find(name)).into_iter().collect();
        match find(ONLY_ALLOWED_METRICS) == "true" {
            true => MetricScripts::Only {
                inline: list(ALLOWED_INLINE_METRICS),
                stored: list(ALLOWED_STORED_METRICS),
            },
            false => MetricScripts::All,
        }
    })
}

pub(crate) fn aggregation_rules(
    metastore: &Metastore,
    transient: &Transient,
    max_staleness: Duration,
) -> Rule<AggregationRules> {
    rule(metastore, transient, max_staleness, |find| AggregationRules {
        most_buckets: find(MOST_BUCKETS).parse().unwrap_or(MAX_BUCKETS),
        reads_counts: find(READS_COUNTS) != "false",
    })
}

/// Whether searches may answer although some of it has failed.
pub(crate) fn partial_rule(
    metastore: &Metastore,
    transient: &Transient,
    max_staleness: Duration,
) -> Rule<bool> {
    rule(metastore, transient, max_staleness, |find| find(TAKES_PARTS) != "false")
}

fn keep_alive(find: &Settled<'_>) -> KeepAlive {
    let time = |name: &str| {
        let nanos = parse_time(name, &find(name)).unwrap_or_default();
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    };
    KeepAlive { usual: time(USUAL_KEEP_ALIVE), longest: time(LONGEST_KEEP_ALIVE) }
}

/// How long scrolls and points in time are kept.
pub(crate) fn keep_alive_rule(
    metastore: &Metastore,
    transient: &Transient,
    max_staleness: Duration,
) -> Rule<KeepAlive> {
    rule(metastore, transient, max_staleness, keep_alive)
}

/// Refuses settings that do not go together.
fn check_together(transient: &Settings, persistent: &Settings) -> Result<()> {
    let KeepAlive { usual, longest } = keep_alive(&|name| find(name, transient, persistent));
    if usual <= longest {
        return Ok(());
    }
    let [usual, longest] = [usual, longest].map(|time| time_text(time.as_nanos()));
    Err(Error::invalid(format!(
        "Default keep alive setting for request [{USUAL_KEEP_ALIVE}] should be smaller than max keep alive \
         [{LONGEST_KEEP_ALIVE}], was ({usual} > {longest})"
    )))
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
        let mut settled = self.transient_settings();
        make(&mut settled, &transient);
        if persistent.is_empty() {
            check_together(&settled, &self.persistent_settings(Duration::ZERO).await?.settings)?;
        } else {
            let edit = |all: &mut Persistent| {
                make(&mut all.settings, &persistent);
                check_together(&settled, &all.settings)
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
        Ok(find(name, &Settings::new(), &persistent.settings))
    }

    /// Whether one of the patterns in a setting is for this name.
    pub(crate) async fn setting_names(&self, setting: &str, name: &str) -> Result<bool> {
        let patterns = read_list(&self.setting(setting).await?);
        Ok(patterns.iter().any(|pattern| matches(pattern, name)))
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
    use super::*;

    #[test]
    fn lists_keep_their_commas() {
        let mut settings = Settings::new();
        for (given, kept) in [
            (json!(["f(a, b)", "[1]"]), json!(["f(a, b)", "[1]"])),
            (json!("a, b"), json!(["a", "b"])),
            (json!([]), json!([])),
            (json!(""), json!([])),
        ] {
            let changes = json!({ "search.aggs": { "allowed_inline_metric_scripts": given } });
            make(&mut settings, &read_changes("transient", Some(&changes)).unwrap());
            let found = find(ALLOWED_INLINE_METRICS, &settings, &Settings::new());
            assert_eq!(shown(ALLOWED_INLINE_METRICS, &found), kept);
        }
    }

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
            (json!({ "search": { "max_buckets": 65537 } }), "not supported yet"),
            (json!({ "search": { "max_buckets": -1 } }), "must be >= 0"),
            (json!({ "search.default_allow_partial_results": "no" }), "Failed to parse"),
            (json!({ "search.max_keep_alive": "25h" }), "more than [1d] is not supported yet"),
            (json!({ "search.default_keep_alive": "-2s" }), "negative durations"),
            (json!({ "action.destructive_requires_name": 1 }), "Failed to parse"),
            (json!({ "search.aggs.only_allowed_metric_scripts": "yes" }), "Failed to parse"),
            (json!({ "logger.a": "loud" }), "[LOUD]"),
            (json!({ "data_streams.lifecycle.retention.max": "9s" }), "at least [10s]"),
            (json!({ "data_streams.lifecycle.retention.default": "soon" }), "[soon] as a time value"),
            (json!(1), "must be an object"),
        ] {
            let error = read(bad.clone()).unwrap_err().to_string();
            assert!(error.contains(reason), "{bad}: {error}");
        }
        let without_effect = json!({
            "logger.a": "DEBUG", "indices.breaker.total.limit": "70%", "search.allow_expensive_queries": true,
        });
        read(without_effect).unwrap();
    }

    #[test]
    fn contexts_are_not_kept_for_longer_than_allowed_unless_told_so() {
        let of = |longest: &str| Settings::from([(LONGEST_KEEP_ALIVE.to_string(), longest.to_string())]);
        let none = Settings::new();
        assert!(check_together(&none, &none).is_ok() && check_together(&none, &of("5m")).is_ok());
        let error = check_together(&none, &of("1m")).unwrap_err().to_string();
        assert!(error.contains("was (5m > 1m)"), "{error}");
        // A transient one counts more.
        assert!(check_together(&of("1h"), &of("1m")).is_ok());
    }
}
