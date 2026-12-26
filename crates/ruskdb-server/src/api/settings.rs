//! Index settings: what a request says, what is kept, what is returned.

use std::sync::Arc;

use ruskdb_analysis::{GramLimits, Limits, Registry};
use ruskdb_common::{AnalysisConfig, Error, IndexConfig, IndexMode, Problem, Result, check_mode};
use ruskdb_dates::DateFormat;
use ruskdb_metastore::names::matches;
use ruskdb_metastore::{Access, Manifest};
use serde_json::{Map, Value, json};

use super::options::{Params, flag};
use super::setting_rules::{self, Change};
use crate::templates::overlay_values;
use crate::warnings::about_filters;

/// Settings by their full name without `index.`. One that ends with a dot
/// stands for all that begin with it.
const KNOWN: &[&str] = &[
    "allocation.",
    "analyze.max_char_count",
    "analyze.max_token_count",
    "auto_expand_replicas",
    "blocks.metadata",
    "blocks.read",
    "blocks.read_only",
    "blocks.read_only_allow_delete",
    "blocks.write",
    "codec",
    "compound_format",
    "creation_date",
    "default_pipeline",
    "disable_sequence_numbers",
    "final_pipeline",
    "flush_after_merge",
    "gc_deletes",
    "hidden",
    "highlight.max_analyzed_offset",
    "highlight.max_number_of_fragments",
    "highlight.weight_matches_mode.enabled",
    "indexing.",
    "lifecycle.indexing_complete",
    "lifecycle.name",
    "lifecycle.origination_date",
    "lifecycle.parse_origination_date",
    "lifecycle.prefer_ilm",
    "lifecycle.rollover_alias",
    "lifecycle.skip",
    "lifecycle.step.wait_time_threshold",
    "load_fixed_bitset_filters_eagerly",
    "logsdb.route_on_sort_fields",
    "look_ahead_time",
    "look_back_time",
    "mapping.array_objects.limit",
    "mapping.coerce",
    "mapping.depth.limit",
    "mapping.dimension_fields.limit",
    "mapping.dynamic_strings.auto_keyword_subfield",
    "mapping.dynamic_strings.auto_text",
    "mapping.exclude_source_vectors",
    "mapping.field_name_length.ignore_dynamic_beyond_limit",
    "mapping.field_name_length.limit",
    "mapping.ignore_above",
    "mapping.ignore_malformed",
    "mapping.nested_fields.limit",
    "mapping.nested_objects.limit",
    "mapping.source.mode",
    "mapping.synthetic_id",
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
    "time_series.end_time",
    "time_series.start_time",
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
const NOT_YET: &[&str] = &["logsdb.route_on_sort_fields", "routing_partition_size", "similarity.", "sort."];

fn check_source_mode(mode: &str) -> Result<()> {
    check_mode(mode).map_err(Error::invalid)?;
    match mode.to_ascii_lowercase().as_str() {
        "columnar_stored" => Err(Error::invalid(
            "unsupported source mode [COLUMNAR_STORED] for index mode [standard]; supported values: \
             [DISABLED, STORED, SYNTHETIC]",
        )),
        _ => Ok(()),
    }
}

fn is_among(names: &[&str], name: &str) -> bool {
    names.iter().any(|known| match known.ends_with('.') {
        true => name.starts_with(known),
        false => name == *known,
    })
}

/// `{"index": {"a": {"b": 1}}}` as `a.b` and 1.
fn flatten(value: &Value, path: &str, out: &mut Map<String, Value>) {
    flatten_with(value, path, &mut |path, value| {
        out.insert(path.strip_prefix("index.").unwrap_or(path).to_string(), value.clone());
    });
}

fn flatten_with(value: &Value, path: &str, add: &mut impl FnMut(&str, &Value)) {
    match value {
        Value::Object(inner) => {
            for (name, value) in inner {
                let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                flatten_with(value, &path, add);
            }
        }
        value => add(path, value),
    }
}

/// `{"index": {"a": {"b": 1}}}` as `index.a.b` and 1, for those who tell
/// apart what is named in full and what is not.
pub(super) fn flatten_in_full(settings: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    flatten_with(settings, "", &mut |path, value| {
        out.insert(path.to_string(), value.clone());
    });
    out
}

fn unknown(name: &str) -> Error {
    Error::invalid(format!(
        "unknown setting [index.{name}] please check that any required plugins are installed, or check the \
         breaking changes documentation for removed settings"
    ))
}

/// The `analysis` section wherever it stands. It is taken as it was nested,
/// not flattened: the names in it are the user's. Written out in full, as in
/// `index.analysis.analyzer.name.type`, a name has no dots.
fn analysis(settings: &Value) -> Result<AnalysisConfig> {
    let mut found = json!({});
    for place in [Some(settings), settings.get("index")].into_iter().flatten().filter_map(Value::as_object) {
        for (name, value) in place {
            let name = name.strip_prefix("index.").unwrap_or(name);
            let Some(rest) = name.strip_prefix("analysis") else { continue };
            if value.is_null() || !(rest.is_empty() || rest.starts_with('.')) {
                continue;
            }
            if rest.is_empty() && !value.is_object() {
                return Err(unknown(name));
            }
            let path = rest.split('.').skip(1).collect::<Vec<_>>();
            let nested = path.iter().rev().fold(value.clone(), |inner, name| json!({ *name: inner }));
            overlay_values(&mut found, nested);
        }
    }
    serde_json::from_value(found).map_err(|e| Error::invalid(format!("invalid settings.analysis: {e}")))
}

/// Lays the definitions of `new` over those of the same name.
fn merge_analysis(old: &mut AnalysisConfig, new: AnalysisConfig) {
    for (old, new) in [
        (&mut old.analyzer, new.analyzer),
        (&mut old.normalizer, new.normalizer),
        (&mut old.tokenizer, new.tokenizer),
        (&mut old.filter, new.filter),
        (&mut old.char_filter, new.char_filter),
    ] {
        for (name, definition) in new {
            match (old.get_mut(&name), definition) {
                (Some(Value::Object(old)), Value::Object(new)) => old.extend(new),
                (_, definition) => {
                    old.insert(name, definition);
                }
            }
        }
    }
}

/// Puts what a request says about settings into the config, over what is
/// there. `null` takes a setting back.
pub(crate) fn apply(config: &mut IndexConfig, settings: &Value) -> Result<()> {
    if settings.is_null() {
        return Ok(());
    }
    if !settings.is_object() {
        return Err(Problem::bad("parse_exception", "key [settings] must be an object").into());
    }
    let given = analysis(settings)?;
    about_filters(given.filter.values());
    merge_analysis(&mut config.analysis, given);
    let mut flat = Map::new();
    flatten(settings, "", &mut flat);
    // In an index of time series they are refused for that.
    let is_series = match flat.get("mode").map(ruskdb_common::java_text) {
        Some(mode) => IndexMode::parse(&mode).is_ok_and(|mode| mode == IndexMode::TimeSeries),
        None => config.mode() == IndexMode::TimeSeries,
    };
    let sorts = is_series || flat.contains_key("sort.field");
    for (name, value) in flat {
        if name == "analysis" || name.starts_with("analysis.") {
            continue;
        }
        if value.is_null() && name.contains('*') {
            config.settings.retain(|known, _| !matches(&name, known));
            continue;
        }
        if !is_among(KNOWN, &name) {
            return Err(unknown(&name));
        }
        if value.is_null() {
            match name.as_str() {
                "timestamp_field" => config.timestamp_field = None,
                name => {
                    config.settings.remove(name);
                }
            }
            continue;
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
            "mode" => drop(IndexMode::parse(&text)?),
            "mapping.source.mode" => check_source_mode(&text)?,
            "mapping.synthetic_source_keep" if text.eq_ignore_ascii_case("all") => {
                return Err(Error::invalid(format!("index.{name} can't be set to [all]")));
            }
            "sort.order" | "sort.missing" | "sort.mode" if !sorts => {
                return Err(Error::invalid(format!(
                    "setting [index.{name}] requires [index.sort.field] to be configured"
                )));
            }
            name if is_among(NOT_YET, name)
                && text != "false"
                && !(is_series && is_among(&["routing_partition_size", "sort."], name)) =>
            {
                return Err(Error::invalid(format!("setting [index.{name}] is not supported yet")));
            }
            "soft_deletes.enabled" if text == "false" => {
                return Err(Error::invalid(format!(
                    "setting [index.{name}] can only be true: what is deleted is marked, and removed later"
                )));
            }
            name if name.starts_with("translog.retention.") => {
                let why = "there is no log that would be kept";
                return Err(Error::invalid(format!("setting [index.{name}] is not supported: {why}")));
            }
            "number_of_shards" if text.parse::<u32>().is_ok_and(|n| n > 1024) => {
                return Err(Error::invalid(format!(
                    "Failed to parse value [{text}] for setting [index.number_of_shards] must be <= 1024"
                )));
            }
            name => setting_rules::check(name, &text)?,
        }
        // Lists stay lists; everything else is kept the way it is returned.
        let value = if value.is_array() { value } else { text.into() };
        config.settings.insert(name, value);
    }
    Ok(())
}

/// Settings to change in indexes that are there already.
pub(crate) struct Update {
    settings: Value,
    /// By their full names.
    named: Map<String, Value>,
}

impl Update {
    /// Reads the body of a request: the settings, or an object that holds
    /// them as `settings`.
    pub(super) fn from_request(body: &Value) -> Result<Self> {
        let settings = match body.as_object() {
            None if body.is_null() => {
                return Err(Problem::bad("parse_exception", "request body is required").into());
            }
            None => return Err(Problem::bad("parse_exception", "settings must be an object").into()),
            Some(object) => match (object.len(), object.get("settings")) {
                (1, Some(inner @ Value::Object(_))) => inner,
                _ => body,
            },
        };
        let mut named = Map::new();
        flatten(settings, "", &mut named);
        if named.is_empty() {
            let reason = "Validation Failed: 1: no settings to update;";
            return Err(Problem::bad("action_request_validation_exception", reason).into());
        }
        Ok(Self { settings: settings.clone(), named })
    }

    /// Settings that came along with something else, if there are any.
    pub(crate) fn of(settings: &Value) -> Option<Self> {
        let mut named = Map::new();
        flatten(settings, "", &mut named);
        let is_empty = settings.is_null() || named.is_empty();
        (!is_empty).then(|| Self { settings: settings.clone(), named })
    }

    /// Refuses what has to be the same for an index and its copy.
    pub(crate) fn check_for_copy(&self) -> Result<()> {
        let mut fixed = self.that(Change::Never);
        // Has rules of its own.
        fixed.retain(|name| name != "[index.number_of_shards]");
        if fixed.is_empty() {
            return Ok(());
        }
        Err(Error::invalid(format!("can't change {} when copying an index", fixed.join(", "))))
    }

    /// The names of the settings of which this holds.
    fn that(&self, change: Change) -> Vec<String> {
        let those = self.named.keys().filter(|name| setting_rules::change_of(name) == change);
        those.map(|name| format!("[index.{name}]")).collect()
    }

    /// Refuses what these indexes do not let change.
    pub(crate) fn check(&self, indexes: &[Arc<Manifest>], reopen: bool) -> Result<()> {
        // What is wrong with the values is said first.
        apply(&mut IndexConfig::default(), &self.settings)?;
        let refuse = |names: Vec<String>, indexes: &[&Arc<Manifest>], hint: &str| {
            let names = names.join(", ");
            let indexes: Vec<String> =
                indexes.iter().map(|index| format!("[{}/{}]", index.config.name, index.uuid)).collect();
            Err(Error::invalid(format!(
                "Can't update non dynamic setting(s) [{names}] for open indices [{}]. {hint}",
                indexes.join(", ")
            )))
        };
        let fixed = self.that(Change::Never);
        if !fixed.is_empty() && !indexes.is_empty() {
            let all: Vec<&Arc<Manifest>> = indexes.iter().collect();
            return refuse(fixed, &all, "They are fixed when the index is created");
        }
        let open: Vec<&Arc<Manifest>> = indexes.iter().filter(|index| !index.config.closed).collect();
        let needs_closing = self.that(Change::WhenClosed);
        if !needs_closing.is_empty() && !open.is_empty() && !reopen {
            return refuse(needs_closing, &open, "Close the indices first, or add `?reopen=true`");
        }
        // Whoever forbids changes must be able to allow them again.
        let lifts_block = self.named.len() == 1
            && ["blocks.metadata", "blocks.read_only", "blocks.read_only_allow_delete"]
                .iter()
                .any(|name| self.named.contains_key(*name));
        if !lifts_block {
            indexes.iter().try_for_each(|index| index.check(Access::ChangeMetadata))?;
        }
        Ok(())
    }

    /// Changes the settings; with `preserve` only those that say nothing yet.
    pub(crate) fn make(&self, config: &mut IndexConfig, preserve: bool) -> Result<()> {
        let before = config.clone();
        apply(config, &self.settings)?;
        if preserve {
            config.settings.extend(before.settings.clone());
            merge_analysis(&mut config.analysis, before.analysis.clone());
        }
        ruskdb_split::check_times(&before, config)?;
        match config.analysis == before.analysis {
            true => Ok(()),
            false => check_analysis(config),
        }
    }
}

fn number(config: &IndexConfig, name: &str) -> Option<u64> {
    let given = config.settings.get(name)?;
    given.as_str().map_or_else(|| given.as_u64(), |text| text.parse().ok())
}

/// The name an index was asked for by, which may have had a date to fill in.
pub(crate) fn provided_name(config: &IndexConfig) -> &str {
    config.settings.get("provided_name").and_then(Value::as_str).unwrap_or(&config.name)
}

/// How many copies an index is said to have besides the first.
pub(crate) fn replicas(config: &IndexConfig) -> u64 {
    number(config, "number_of_replicas").unwrap_or(1)
}

/// Refuses definitions of analyzers and their parts that cannot work. An
/// index that is there already is opened with what it has.
pub(crate) fn check_analysis(config: &IndexConfig) -> Result<()> {
    Registry::strict(&config.analysis, gram_limits(config)).map(|_| ())
}

/// How far the sizes of n-grams and shingles may lie apart.
pub(super) fn gram_limits(config: &IndexConfig) -> GramLimits {
    let default = GramLimits::default();
    GramLimits {
        ngram: number(config, "max_ngram_diff").map_or(default.ngram, |n| n as usize),
        shingle: number(config, "max_shingle_diff").map_or(default.shingle, |n| n as usize),
    }
}

/// How much `_analyze` may do for an index.
pub(super) fn analyze_limits(config: &IndexConfig) -> Limits {
    let default = Limits::default();
    Limits {
        tokens: number(config, "analyze.max_token_count").map_or(default.tokens, |n| n as usize),
        chars: number(config, "analyze.max_char_count").map_or(default.chars, |n| n as usize),
    }
}

/// What is shown even of an index that nothing has been said about.
const USUAL: &[(&str, &str)] = &[("number_of_shards", "1"), ("number_of_replicas", "1")];

/// The settings that a request or a template has made, by their full names.
fn given(config: &IndexConfig) -> Map<String, Value> {
    let mut out = Map::new();
    let mut add = |name: &str, value: Value| out.insert(format!("index.{name}"), value);
    if let Some(field) = &config.timestamp_field {
        add("timestamp_field", field.clone().into());
    }
    for (name, value) in &config.settings {
        add(name, value.clone());
    }
    out
}

/// `{"a.b": 1}` as `{"a": {"b": 1}}`.
pub(super) fn nest(flat: Map<String, Value>) -> Value {
    let mut out = json!({});
    for (name, value) in flat {
        let (mut place, mut rest) = (&mut out, name.as_str());
        while let Some((part, inner)) = rest.split_once('.') {
            // A setting may have the name of a group of others, which then
            // keep that part of their names.
            if place.get(part).is_some_and(|there| !there.is_object()) {
                break;
            }
            (place, rest) = (&mut place[part], inner);
        }
        place[rest] = value;
    }
    out
}

/// The settings of an index by their full names.
fn all_of(manifest: &Manifest) -> Map<String, Value> {
    let config = &manifest.config;
    let mut settings = given(config);
    for (name, default) in USUAL {
        settings.entry(format!("index.{name}")).or_insert_with(|| (*default).into());
    }
    for (name, value) in [
        ("uuid", manifest.uuid.clone()),
        ("creation_date", config.created_at_ms.to_string()),
        // The layout of its files; the closest there is to a version.
        ("version.created", config.format.to_string()),
    ] {
        settings.insert(format!("index.{name}"), value.into());
    }
    settings.entry("index.provided_name").or_insert_with(|| provided_name(config).into());
    settings
}

/// How settings are to be shown.
#[derive(Default)]
pub(super) struct View {
    pub flat: bool,
    /// Also as text what is a number for machines.
    pub human: bool,
    /// Also those nobody has set.
    pub defaults: bool,
    /// Only these, by names that may be patterns.
    pub only: Option<Vec<String>>,
}

impl View {
    pub(super) fn of(params: &Params) -> Self {
        Self {
            flat: flag(params, "flat_settings"),
            human: flag(params, "human"),
            defaults: flag(params, "include_defaults"),
            only: None,
        }
    }

    fn shows(&self, name: &str) -> bool {
        self.only.iter().flatten().any(|pattern| pattern == "_all" || matches(pattern, name))
            || self.only.is_none()
    }

    /// The settings of an index, and the defaults if asked for.
    pub(super) fn show(&self, manifest: &Manifest) -> Result<(Value, Option<Value>)> {
        let mut settings = all_of(manifest);
        if self.human {
            let created = date_text(manifest.config.created_at_ms)?;
            settings.insert("index.creation_date_string".into(), created.into());
            let format = format!("format {}", manifest.config.format);
            settings.insert("index.version.created_string".into(), format.into());
        }
        let defaults = self.defaults.then(|| {
            let mode = manifest.config.mode();
            let usual = |rule: &setting_rules::Rule| mode.usual(rule.name).unwrap_or(rule.default);
            let missing =
                setting_rules::RULES.iter().map(|rule| (format!("index.{}", rule.name), usual(rule)));
            let missing = missing.filter(|(name, _)| !settings.contains_key(name) && self.shows(name));
            let missing = missing.map(|(name, default)| (name, default.into())).collect();
            if self.flat { Value::Object(missing) } else { nest(missing) }
        });
        if self.only.is_none() {
            return Ok((shape(settings, &manifest.config.analysis, self.flat), defaults));
        }
        let Value::Object(mut settings) = shape(settings, &manifest.config.analysis, true) else {
            return Err(Error::internal("settings are not an object"));
        };
        settings.retain(|name, _| self.shows(name));
        Ok((if self.flat { Value::Object(settings) } else { nest(settings) }, defaults))
    }
}

/// A moment in the usual format.
pub(super) fn date_text(millis: u64) -> Result<String> {
    let format = DateFormat::parse_pattern("strict_date_time").map_err(Error::internal)?;
    format.format(i128::from(millis) * 1_000_000, None).map_err(Error::internal)
}

/// The settings of an index that is yet to be created.
pub(super) fn describe_given(config: &IndexConfig, flat: bool, defaults: bool) -> Value {
    let mut settings = given(config);
    if defaults {
        for (name, default) in USUAL {
            settings.entry(format!("index.{name}")).or_insert_with(|| (*default).into());
        }
    }
    shape(settings, &config.analysis, flat)
}

/// Settings of a template in the form they are kept and returned in, checked.
pub(super) fn tidy(settings: &Value) -> Result<Value> {
    let mut config = IndexConfig::default();
    apply(&mut config, settings)?;
    let mut named = given(&config);
    let mut flat = Map::new();
    flatten(settings, "", &mut flat);
    // `null` still has to take back what another template says.
    let taken_back =
        flat.into_iter().filter(|(name, value)| value.is_null() && !name.starts_with("analysis"));
    named.extend(taken_back.map(|(name, value)| (format!("index.{name}"), value)));
    Ok(shape(named, &config.analysis, false))
}

/// The same with every setting by its full name.
pub(super) fn by_full_name(settings: &Value) -> Value {
    let mut flat = Map::new();
    flatten(settings, "", &mut flat);
    Value::Object(flat.into_iter().map(|(name, value)| (format!("index.{name}"), value)).collect())
}

fn shape(settings: Map<String, Value>, analysis: &AnalysisConfig, flat: bool) -> Value {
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
        for same in [
            json!({ "analysis": analyzer }),
            json!({ "index": { "analysis": analyzer } }),
            json!({ "index.analysis.analyzer.a.type": "standard" }),
        ] {
            assert_eq!(json!(read(same).unwrap().analysis), analyzer);
        }
        assert_eq!(read(json!({ "timestamp_field": "ts" })).unwrap().timestamp_field.as_deref(), Some("ts"));
        for bad in [
            json!({ "colour": 1 }),
            json!({ "sort.field": "a" }),
            json!({ "number_of_shards": 0 }),
            json!({ "analyze.max_token_count": 0 }),
            json!({ "max_ngram_diff": "x" }),
            json!({ "analysis": [] }),
            json!({ "timestamp_field": 1 }),
            json!({ "uuid": "x" }),
            json!({ "colour": null }),
            json!([]),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }

        // Later ones over earlier ones, as from several templates.
        let mut config = IndexConfig::default();
        for settings in [
            json!({ "priority": 1, "codec": "x", "analysis.analyzer.a": null, "analysis": { "analyzer": { "a": { "type": "standard" } } } }),
            json!({ "index": { "priority": null, "codec": "y", "analysis": { "analyzer": { "a": { "stopwords": [] } } } } }),
        ] {
            apply(&mut config, &tidy(&settings).unwrap()).unwrap();
        }
        assert_eq!(json!(config.settings), json!({ "codec": "y" }));
        let analyzer = json!({ "analyzer": { "a": { "type": "standard", "stopwords": [] } } });
        assert_eq!(json!(config.analysis), analyzer);
    }
}
