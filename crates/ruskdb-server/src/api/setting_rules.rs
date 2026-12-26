//! What values index settings take, whether they can be changed, and what
//! holds where nothing is said.

use std::num::IntErrorKind;

use crate::units::{parse_time, unit_of_time};
use ruskdb_common::{Error, Problem, Result};

use self::Change::{Always, Never, WhenClosed};
use self::Kind::{Flag, Long, Number, OneOf, Text, Time, TimeWithin};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Flag,
    /// From, up to `i32::MAX`.
    Number(i64),
    /// From, with no upper limit.
    Long(i64),
    Time,
    /// From and up to these.
    TimeWithin(&'static str, &'static str),
    OneOf(&'static [&'static str]),
    Text,
}

/// When a setting can be changed after the index has been created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Always,
    WhenClosed,
    Never,
}

#[derive(Debug, Clone, Copy)]
pub struct Rule {
    pub name: &'static str,
    pub default: &'static str,
    kind: Kind,
    change: Change,
}

const fn rule(name: &'static str, default: &'static str, kind: Kind, change: Change) -> Rule {
    Rule { name, default, kind, change }
}

pub const RULES: &[Rule] = &[
    rule("analyze.max_char_count", "1000000", Number(1), Always),
    rule("analyze.max_token_count", "10000", Number(1), Always),
    rule("auto_expand_replicas", "false", Text, Always),
    rule("blocks.metadata", "false", Flag, Always),
    rule("blocks.read", "false", Flag, Always),
    rule("blocks.read_only", "false", Flag, Always),
    rule("blocks.read_only_allow_delete", "false", Flag, Always),
    rule("blocks.write", "false", Flag, Always),
    rule("codec", "default", Text, WhenClosed),
    rule("default_pipeline", "_none", Text, Always),
    rule("final_pipeline", "_none", Text, Always),
    rule("gc_deletes", "60s", Time, Always),
    rule("hidden", "false", Flag, Always),
    rule("highlight.max_analyzed_offset", "1000000", Number(1), Always),
    rule("highlight.max_number_of_fragments", "10000", Number(1), Always),
    rule("disable_sequence_numbers", "false", Flag, Never),
    rule("lifecycle.indexing_complete", "false", Flag, Always),
    rule("lifecycle.name", "", Text, Always),
    rule("lifecycle.origination_date", "-1", Long(-1), Always),
    rule("lifecycle.parse_origination_date", "false", Flag, Always),
    rule("lifecycle.prefer_ilm", "true", Flag, Always),
    rule("lifecycle.rollover_alias", "", Text, Always),
    rule("lifecycle.skip", "false", Flag, Always),
    rule("lifecycle.step.wait_time_threshold", "12h", TimeWithin("1h", "106751d"), Always),
    rule("load_fixed_bitset_filters_eagerly", "true", Flag, WhenClosed),
    rule("look_ahead_time", "9m", TimeWithin("1m", "7d"), Always),
    rule("look_back_time", "2h", TimeWithin("1m", "7d"), Always),
    rule("mapping.array_objects.limit", "50000", Number(1), Always),
    rule("mapping.coerce", "true", Flag, WhenClosed),
    rule("mapping.depth.limit", "20", Number(1), Always),
    rule("mapping.dynamic_strings.auto_keyword_subfield", "true", Flag, Always),
    rule("mapping.dynamic_strings.auto_text", "true", Flag, Always),
    rule("mapping.exclude_source_vectors", "true", Flag, Never),
    rule("mapping.field_name_length.ignore_dynamic_beyond_limit", "false", Flag, Always),
    rule("mapping.field_name_length.limit", "9223372036854775807", Long(1), Always),
    rule("mapping.ignore_above", "2147483647", Number(0), WhenClosed),
    rule("mapping.ignore_malformed", "false", Flag, WhenClosed),
    rule("mapping.dimension_fields.limit", "32768", Number(0), Always),
    rule("mapping.nested_fields.limit", "100", Number(0), Always),
    rule("mapping.nested_objects.limit", "10000", Number(0), Always),
    rule("mapping.synthetic_id", "false", Flag, Never),
    rule("mapping.synthetic_source_keep", "none", OneOf(&["none", "arrays"]), WhenClosed),
    rule("mapping.total_fields.ignore_dynamic_beyond_limit", "false", Flag, Always),
    rule("mapping.total_fields.limit", "1000", Number(0), Always),
    rule("max_adjacency_matrix_filters", "100", Number(2), Always),
    rule("max_docvalue_fields_search", "100", Number(0), Always),
    rule("max_inner_result_window", "100", Number(1), Always),
    rule("max_ngram_diff", "1", Number(0), Always),
    rule("max_refresh_listeners", "1000", Number(0), Always),
    rule("max_regex_length", "1000", Number(1), Always),
    rule("max_rescore_window", "10000", Number(1), Always),
    rule("max_result_window", "10000", Number(1), Always),
    rule("max_script_fields", "32", Number(0), Always),
    rule("max_shingle_diff", "3", Number(0), Always),
    rule("max_slices_per_scroll", "1024", Number(1), Always),
    rule("max_terms_count", "65536", Number(1), Always),
    rule("mode", "standard", Text, Never),
    rule("number_of_replicas", "1", Number(0), Always),
    rule("number_of_routing_shards", "1", Number(1), Never),
    rule("number_of_shards", "1", Number(1), Never),
    rule("priority", "1", Number(0), Always),
    rule("queries.cache.enabled", "true", Flag, WhenClosed),
    rule("query_string.lenient", "false", Flag, WhenClosed),
    rule("refresh_interval", "1s", Time, Always),
    rule("requests.cache.enable", "true", Flag, Always),
    rule("search.idle.after", "30s", Time, Always),
    rule("translog.durability", "REQUEST", OneOf(&["request", "async"]), Always),
    rule("translog.sync_interval", "5s", Time, WhenClosed),
    rule("unassigned.node_left.delayed_timeout", "1m", Time, Always),
    rule("write.wait_for_active_shards", "1", Text, Always),
];

/// Settings and groups of them that stay as they were when the index was
/// created, besides those with a rule.
const FIXED: &[&str] = &[
    "mapping.source.mode",
    "routing_partition_size",
    "routing_path",
    "sort.",
    "time_series.start_time",
    "timestamp_field",
];

/// Likewise those that only a closed index lets change.
const WHEN_CLOSED: &[&str] =
    &["analysis", "similarity.", "store.", "soft_deletes.", "shard.check_on_startup"];

fn find(name: &str) -> Option<&'static Rule> {
    RULES.iter().find(|rule| rule.name == name)
}

/// What holds where nothing is said.
pub fn usual(name: &str) -> Option<&'static str> {
    find(name).map(|rule| rule.default)
}

pub fn change_of(name: &str) -> Change {
    let is_in = |group: &&str| name == *group || group.ends_with('.') && name.starts_with(*group);
    match find(name) {
        Some(rule) => rule.change,
        None if FIXED.iter().any(is_in) => Never,
        None if name.starts_with("analysis.") || WHEN_CLOSED.iter().any(is_in) => WhenClosed,
        None => Always,
    }
}

/// Refuses a value that the setting cannot have.
pub fn check(name: &str, text: &str) -> Result<()> {
    let Some(rule) = find(name) else { return Ok(()) };
    let refuse = |why: &str| {
        Err(Error::invalid(format!("Failed to parse value [{text}] for setting [index.{name}] {why}")))
    };
    match rule.kind {
        Text => Ok(()),
        Flag if matches!(text, "true" | "false") => Ok(()),
        Flag => {
            let reason = format!("Failed to parse value [{text}] as only [true] or [false] are allowed.");
            Err(Error::invalid(reason))
        }
        OneOf(names) if names.iter().any(|known| known.eq_ignore_ascii_case(text)) => Ok(()),
        OneOf(names) => refuse(&format!("must be one of [{}]", names.join(", "))),
        Number(least) | Long(least) => match text.parse::<i64>() {
            Err(error) if *error.kind() == IntErrorKind::PosOverflow => {
                let most = if matches!(rule.kind, Number(_)) { i32::MAX.into() } else { i64::MAX };
                refuse(&format!("must be <= {most}"))
            }
            Err(_) => {
                let cause = Problem::bad("number_format_exception", format!("For input string: \"{text}\""));
                let reason = format!("Failed to parse value [{text}] for setting [index.{name}]");
                Err(Problem::bad("illegal_argument_exception", reason).because(cause).into())
            }
            Ok(number) if number < least => refuse(&format!("must be >= {least}")),
            Ok(number) if matches!(rule.kind, Number(_)) && number > i64::from(i32::MAX) => {
                refuse(&format!("must be <= {}", i32::MAX))
            }
            Ok(_) => Ok(()),
        },
        Time | TimeWithin(..) => {
            check_time(text).map_err(|why| {
                let what = format!("failed to parse setting [index.{name}] with value [{text}]");
                Error::invalid(format!("{what} as a time value: {why}"))
            })?;
            let TimeWithin(least, most) = rule.kind else { return Ok(()) };
            // Of the times without a unit only `-1` is not one.
            let length = |text: &str| parse_time(name, text).unwrap_or(0);
            let refuse = |why: &str, bound: &str| {
                let what = format!("failed to parse value [{text}] for setting [index.{name}]");
                Err(Error::invalid(format!("{what}, must be {why} [{bound}]")))
            };
            match length(text) {
                given if given < length(least) => refuse(">=", least),
                given if given > length(most) => refuse("<=", most),
                _ => Ok(()),
            }
        }
    }
}

/// `-1` for never, `0`, or a number and its unit.
fn check_time(text: &str) -> Result<(), &'static str> {
    let text = text.trim();
    if text == "-1" || text == "0" {
        return Ok(());
    }
    if text.starts_with('-') {
        return Err("negative durations are not supported");
    }
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    if unit_of_time(&text[digits..]).is_none() {
        return Err("unit is missing or unrecognized");
    }
    text[..digits].parse::<i64>().map(|_| ()).map_err(|_| "failed to parse the number")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_changes() {
        for rule in RULES {
            assert!(check(rule.name, rule.default).is_ok(), "{rule:?}");
        }
        for (name, text) in [
            ("priority", "x"),
            ("priority", "-1"),
            ("number_of_replicas", "1.5"),
            ("max_result_window", "99999999999"),
            ("max_result_window", "99999999999999999999"),
            ("lifecycle.origination_date", "soon"),
            ("lifecycle.origination_date", "-2"),
            ("lifecycle.origination_date", "9223372036854775808"),
            ("lifecycle.step.wait_time_threshold", "59m"),
            ("lifecycle.step.wait_time_threshold", "2M"),
            ("hidden", "maybe"),
            ("refresh_interval", "5"),
            ("refresh_interval", "-3s"),
            ("refresh_interval", "s"),
            ("refresh_interval", "5é"),
            ("translog.durability", "foo"),
        ] {
            assert!(check(name, text).is_err(), "{name} {text}");
        }
        assert!(check("refresh_interval", "-1").is_ok() && check("merge.x", "any").is_ok());
        for (name, change) in [
            ("priority", Always),
            ("merge.scheduler.max_thread_count", Always),
            ("codec", WhenClosed),
            ("analysis.analyzer.a.type", WhenClosed),
            ("sort.field", Never),
            ("timestamp_field", Never),
        ] {
            assert_eq!(change_of(name), change, "{name}");
        }
    }
}
