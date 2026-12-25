//! Index settings: what a request says, what is kept, what is returned.

use ruskdb_common::{AnalysisConfig, Error, IndexConfig, Problem, Result};
use ruskdb_metastore::Manifest;
use serde_json::{Map, Value, json};

/// Settings by their full name without `index.`. One that ends with a dot
/// stands for all that begin with it.
const KNOWN: &[&str] = &[
    "allocation.",
    "auto_expand_replicas",
    "blocks.",
    "codec",
    "compound_format",
    "creation_date",
    "default_pipeline",
    "final_pipeline",
    "flush_after_merge",
    "gc_deletes",
    "hidden",
    "highlight.max_analyzed_offset",
    "highlight.weight_matches_mode.enabled",
    "indexing.",
    "lifecycle.",
    "load_fixed_bitset_filters_eagerly",
    "mapping.array_objects.limit",
    "mapping.coerce",
    "mapping.depth.limit",
    "mapping.dimension_fields.limit",
    "mapping.exclude_source_vectors",
    "mapping.field_name_length.ignore_dynamic_beyond_limit",
    "mapping.field_name_length.limit",
    "mapping.ignore_above",
    "mapping.ignore_malformed",
    "mapping.nested_fields.limit",
    "mapping.nested_objects.limit",
    "mapping.source.mode",
    "mapping.synthetic_source_keep",
    "mapping.total_fields.ignore_dynamic_beyond_limit",
    "mapping.total_fields.limit",
    "max_adjacency_matrix_filters",
    "max_docvalue_fields_search",
    "max_inner_result_window",
    "max_ngram_diff",
    "max_refresh_listeners",
    "max_regex_length",
    "max_rescore_window",
    "max_result_window",
    "max_script_fields",
    "max_shingle_diff",
    "max_slices_per_scroll",
    "max_terms_count",
    "merge.",
    "mode",
    "number_of_replicas",
    "number_of_routing_shards",
    "number_of_shards",
    "priority",
    "provided_name",
    "queries.cache.enabled",
    "query.default_field",
    "query.parse.allow_unmapped_fields",
    "query_string.lenient",
    "recovery.",
    "refresh_interval",
    "requests.cache.enable",
    "routing.",
    "routing_partition_size",
    "routing_path",
    "search.",
    "shard.check_on_startup",
    "similarity.",
    "soft_deletes.",
    "sort.",
    "store.",
    "time_series.",
    "timestamp_field",
    "translog.",
    "unassigned.node_left.delayed_timeout",
    "uuid",
    "verified_before_close",
    "version.",
    "warmer.enabled",
    "write.wait_for_active_shards",
];

/// Settings that change what is stored or found in ways not built yet. An
/// index that quietly behaved otherwise would be worse than none.
const NOT_YET: &[&str] = &[
    "blocks.",
    "default_pipeline",
    "final_pipeline",
    "mapping.source.mode",
    "routing_partition_size",
    "routing_path",
    "similarity.",
    "sort.",
    "time_series.",
];

fn is_among(names: &[&str], name: &str) -> bool {
    names.iter().any(|known| match known.ends_with('.') {
        true => name.starts_with(known),
        false => name == *known,
    })
}

/// `{"index": {"a": {"b": 1}}}` as `a.b` and 1.
fn flatten(value: &Value, path: &str, out: &mut Map<String, Value>) {
    match value {
        Value::Object(inner) => {
            for (name, value) in inner {
                let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                flatten(value, &path, out);
            }
        }
        Value::Null => {}
        value => {
            out.insert(path.strip_prefix("index.").unwrap_or(path).to_string(), value.clone());
        }
    }
}

/// The `analysis` section wherever it stands. It is taken as it was nested,
/// not flattened: the names in it are the user's.
fn analysis(settings: &Value) -> Result<AnalysisConfig> {
    let found = settings.get("analysis").or_else(|| settings.pointer("/index/analysis"));
    match found.or_else(|| settings.get("index.analysis")) {
        None | Some(Value::Null) => Ok(AnalysisConfig::default()),
        Some(analysis) => serde_json::from_value(analysis.clone())
            .map_err(|e| Error::invalid(format!("invalid settings.analysis: {e}"))),
    }
}

/// Puts what a request says about settings into the config.
pub(super) fn apply(config: &mut IndexConfig, settings: &Value) -> Result<()> {
    if settings.is_null() {
        return Ok(());
    }
    if !settings.is_object() {
        return Err(Problem::bad("parse_exception", "key [settings] must be an object").into());
    }
    config.analysis = analysis(settings)?;
    let mut flat = Map::new();
    flatten(settings, "", &mut flat);
    for (name, value) in flat {
        if name.starts_with("analysis.") {
            // Spelled out in full, it would go unnoticed.
            let nested = |key: &str| settings.get("analysis").or_else(|| settings.pointer(key)).is_some();
            if nested("/index/analysis") {
                continue;
            }
            return Err(Error::invalid(format!("write [index.{name}] nested, as [analysis]")));
        }
        if !is_among(KNOWN, &name) {
            return Err(Error::invalid(format!(
                "unknown setting [index.{name}] please check that any required plugins are installed, or check \
                 the breaking changes documentation for removed settings"
            )));
        }
        let text = ruskdb_common::java_text(&value);
        match name.as_str() {
            "timestamp_field" => {
                let Value::String(field) = value else {
                    return Err(Error::invalid(format!(
                        "settings.timestamp_field must be a string, got {value}"
                    )));
                };
                config.timestamp_field = Some(field);
                continue;
            }
            "uuid" | "creation_date" | "provided_name" | "version.created" => {
                return Err(Error::invalid(format!(
                    "private index setting [index.{name}] can not be set explicitly"
                )));
            }
            "mode" if text != "standard" => {
                return Err(Error::invalid(format!("[index.mode={text}] is not supported yet")));
            }
            name if is_among(NOT_YET, name) && text != "false" => {
                return Err(Error::invalid(format!("setting [index.{name}] is not supported yet")));
            }
            "mapping.array_objects.limit" | "mapping.field_name_length.limit" => {
                let limit: Result<i64, _> = text.parse();
                let reason = format!("Failed to parse value [{text}] for setting [index.{name}]");
                match limit {
                    Ok(1..) => {}
                    Ok(_) => return Err(Error::invalid(format!("{reason} must be >= 1"))),
                    Err(_) => {
                        let why = format!("For input string: \"{text}\"");
                        let cause = Problem::bad("number_format_exception", why);
                        return Err(Problem::bad("illegal_argument_exception", reason).because(cause).into());
                    }
                }
            }
            "number_of_shards" if !text.parse::<u32>().is_ok_and(|n| (1..=1024).contains(&n)) => {
                return Err(Error::invalid(format!(
                    "Failed to parse value [{text}] for setting [index.number_of_shards] must be >= 1"
                )));
            }
            _ => {}
        }
        // Lists stay lists; everything else is kept the way it is returned.
        let value = if value.is_array() { value } else { text.into() };
        config.settings.insert(name, value);
    }
    Ok(())
}

/// How many copies an index is said to have besides the first.
pub(super) fn replicas(config: &IndexConfig) -> u64 {
    let given = config.settings.get("number_of_replicas");
    given
        .and_then(|given| given.as_str().map_or_else(|| given.as_u64(), |text| text.parse().ok()))
        .unwrap_or(1)
}

/// All settings of an index by their full names.
fn full(manifest: &Manifest, defaults: bool) -> Map<String, Value> {
    let config = &manifest.config;
    let mut out = Map::new();
    let mut add = |name: &str, value: Value| out.insert(format!("index.{name}"), value);
    if defaults {
        add("number_of_shards", "1".into());
        add("number_of_replicas", "1".into());
    }
    add("uuid", manifest.uuid.clone().into());
    add("provided_name", config.name.clone().into());
    add("creation_date", config.created_at_ms.to_string().into());
    if let Some(field) = &config.timestamp_field {
        add("timestamp_field", field.clone().into());
    }
    for (name, value) in &config.settings {
        add(name, value.clone());
    }
    out
}

/// `{"a.b": 1}` as `{"a": {"b": 1}}`.
fn nest(flat: Map<String, Value>) -> Value {
    let mut out = json!({});
    for (name, value) in flat {
        let mut place = &mut out;
        for part in name.split('.') {
            // A setting may have the name of a group of others.
            if !place.is_object() {
                *place = json!({});
            }
            place = &mut place[part];
        }
        *place = value;
    }
    out
}

/// The settings of an index as they are returned.
pub(super) fn describe(manifest: &Manifest, flat: bool) -> Value {
    let settings = full(manifest, true);
    let analysis = &manifest.config.analysis;
    if flat {
        let mut settings = settings;
        if !analysis.is_empty() {
            let mut names = Map::new();
            flatten(&json!({ "analysis": analysis }), "", &mut names);
            settings.extend(names.into_iter().map(|(name, value)| (format!("index.{name}"), value)));
        }
        return Value::Object(settings);
    }
    let mut out = nest(settings);
    if !analysis.is_empty() {
        out["index"]["analysis"] = json!(analysis);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_taken_in_any_shape() {
        let read = |settings: Value| {
            let mut config = IndexConfig::default();
            apply(&mut config, &settings).map(|()| config)
        };
        for same in [
            json!({ "number_of_shards": 2, "mapping": { "total_fields": { "limit": 9 } } }),
            json!({ "index": { "number_of_shards": "2", "mapping.total_fields.limit": 9 } }),
            json!({ "index.number_of_shards": 2, "index.mapping.total_fields.limit": "9" }),
        ] {
            let config = read(same).unwrap();
            assert_eq!(
                json!(config.settings),
                json!({ "number_of_shards": "2", "mapping.total_fields.limit": "9" })
            );
            assert_eq!(config.max_fields(), 9);
        }
        let analyzer = json!({ "analyzer": { "a": { "type": "standard" } } });
        for same in [json!({ "analysis": analyzer }), json!({ "index": { "analysis": analyzer } })] {
            assert_eq!(json!(read(same).unwrap().analysis), analyzer);
        }
        assert_eq!(read(json!({ "timestamp_field": "ts" })).unwrap().timestamp_field.as_deref(), Some("ts"));
        for bad in [
            json!({ "colour": 1 }),
            json!({ "sort.field": "a" }),
            json!({ "number_of_shards": 0 }),
            json!({ "timestamp_field": 1 }),
            json!({ "uuid": "x" }),
            json!([]),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }
    }
}
