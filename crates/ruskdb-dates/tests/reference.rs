//! Compares the crate with what an Elasticsearch 9.6 server answered.
//!
//! `data/` has one JSON array per line: the inputs, and after them what
//! came back. Moments are in milliseconds, `null` stands for an error.
//! The inputs were made up for this, and the answers were read from the
//! server's search results. Where the two are known to differ, the lines
//! were left out.

use std::collections::BTreeSet;
use std::path::Path;

use ruskdb_dates::{DateError, DateFormat, Interval, Locale, Rounding, TimeZone, parse_offset};
use serde_json::Value;

fn rows(name: &str) -> Vec<Vec<Value>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(name);
    let text = std::fs::read_to_string(path).unwrap();
    let rows: Vec<Vec<Value>> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(!rows.is_empty());
    rows
}

/// Checks every line, to show all differences at once.
fn check(name: &str, mut difference: impl FnMut(&[Value]) -> Option<String>) {
    let rows = rows(name);
    let found: Vec<String> = rows
        .iter()
        .filter_map(|row| Some(format!("{}\n    {}", Value::from(row.clone()), difference(row)?)))
        .collect();
    let shown = found.iter().take(20).cloned().collect::<Vec<_>>().join("\n");
    assert!(found.is_empty(), "{} of {} lines of {name} differ:\n{shown}", found.len(), rows.len());
}

/// What we have, if it is not what was expected.
fn differs(ours: Value, expected: &Value) -> Option<String> {
    (ours != *expected).then(|| ours.to_string())
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn zone(value: &Value) -> Option<TimeZone> {
    value.as_str().map(|id| TimeZone::parse(id).unwrap())
}

fn millis(nanos: Result<i128, DateError>) -> Value {
    nanos.map_or(Value::Null, |nanos| Value::from(nanos.div_euclid(1_000_000) as i64))
}

#[test]
fn named_formats_take_the_same_texts() {
    let rows = rows("named.jsonl");
    let accepted = rows.iter().flat_map(|row| row[1].as_array().unwrap());
    let names: BTreeSet<&str> = accepted.flat_map(|group| group[1].as_array().unwrap()).map(text).collect();
    let formats: Vec<(&str, DateFormat)> =
        names.iter().map(|name| (*name, DateFormat::parse_pattern(name).unwrap())).collect();
    check("named.jsonl", |row| {
        let expected = |name: &str| {
            let mut groups = row[1].as_array().unwrap().iter();
            let group = groups.find(|group| group[1].as_array().unwrap().iter().any(|n| n == name));
            group.map_or(Value::Null, |group| group[0].clone())
        };
        formats.iter().find_map(|(name, format)| {
            let ours = millis(format.parse(text(&row[0]), None));
            differs(ours, &expected(name)).map(|ours| format!("{name}: {ours}"))
        })
    });
}

#[test]
fn custom_patterns_take_the_same_texts() {
    check("patterns.jsonl", |row| {
        let [pattern, input, english, first, last] = row else { unreachable!() };
        let format = DateFormat::parse_pattern(text(pattern)).unwrap();
        let root = format.clone().with_locale(Locale::Root);
        differs(millis(format.parse(text(input), None)), english)
            .or_else(|| differs(millis(root.parse(text(input), None)), first))
            .or_else(|| differs(millis(root.parse_last(text(input), None)), last))
    });
}

#[test]
fn the_same_patterns_are_refused() {
    check("refused.jsonl", |row| {
        let error = DateFormat::parse_pattern(text(&row[0])).err();
        differs(error.map(|error| error.to_string()).into(), &row[1])
    });
}

#[test]
fn moments_are_written_the_same() {
    check("print.jsonl", |row| {
        let format = DateFormat::parse_pattern(text(&row[0])).unwrap();
        // Nanoseconds, which for some years are too many for JSON.
        let ours = format.format(text(&row[1]).parse().unwrap(), None);
        differs(ours.unwrap_or_else(|error| error.to_string()).into(), &row[2])
    });
}

#[test]
fn local_times_are_the_same_moments() {
    check("zones.jsonl", |row| {
        let [pattern, input, id, first, last] = row else { unreachable!() };
        let format = DateFormat::parse_pattern(text(pattern)).unwrap().with_locale(Locale::Root);
        let zone = zone(id);
        differs(millis(format.parse(text(input), zone.as_ref())), first)
            .or_else(|| differs(millis(format.parse_last(text(input), zone.as_ref())), last))
    });
}

/// The lines were read in 2026.
#[test]
fn dates_without_a_year_are_of_the_given_one() {
    check("without_year.jsonl", |row| {
        let format = DateFormat::parse_pattern(text(&row[0])).unwrap();
        differs(millis(format.parse_in(text(&row[1]), zone(&row[2]).as_ref(), 2026)), &row[3])
    });
}

/// Each line has a pattern, a zone, a moment and what an ingest pipeline
/// makes of them.
#[test]
fn moments_are_written_the_same_outside_of_english() {
    check("print_root.jsonl", |row| {
        let format = DateFormat::parse_pattern(text(&row[0])).unwrap().with_locale(Locale::Root);
        let ours = format.format(text(&row[2]).parse().unwrap(), zone(&row[1]).as_ref());
        differs(ours.unwrap_or_else(|error| error.to_string()).into(), &row[3])
    });
}

#[test]
fn date_math_gives_the_same() {
    let format = DateFormat::parse_pattern("strict_date_optional_time||epoch_millis").unwrap();
    check("math.jsonl", |row| {
        let zone = zone(&row[1]);
        let ours = |round_up| match format.date_math(text(&row[0]), 0, zone.as_ref(), round_up) {
            Err(error) => error.to_string().into(),
            nanos => millis(nanos),
        };
        differs(ours(false), &row[2]).or_else(|| differs(ours(true), &row[3]))
    });
}

/// The zone, interval and offset that a line starts with.
fn rounding(row: &[Value]) -> Rounding {
    let interval = match text(&row[1]) {
        "calendar_interval" => Interval::calendar(text(&row[2])),
        _ => Interval::fixed(text(&row[2])),
    };
    let offset = match text(&row[3]) {
        "" => 0,
        offset => parse_offset(offset).unwrap(),
    };
    Rounding::new(interval.unwrap(), zone(&row[0]).unwrap(), offset).unwrap()
}

#[test]
fn intervals_and_offsets_mean_the_same() {
    // Of an interval that fits, the bucket of this moment was asked for. An
    // offset moved buckets of a day.
    let moment = 1_700_000_000_123;
    check("intervals.jsonl", |row| {
        let input = text(&row[1]);
        let rounding = |interval, offset| Rounding::new(interval, TimeZone::UTC, offset);
        let rounding = match text(&row[0]) {
            "calendar_interval" => Interval::calendar(input).and_then(|interval| rounding(interval, 0)),
            "fixed_interval" => Interval::fixed(input).and_then(|interval| rounding(interval, 0)),
            _ => parse_offset(input).and_then(|offset| rounding(Interval::Day, offset)),
        };
        let ours = match rounding {
            Ok(rounding) => rounding.round(moment).into(),
            Err(error) => error.to_string().into(),
        };
        differs(ours, &row[2])
    });
}

#[test]
fn moments_are_in_the_same_buckets() {
    check("buckets.jsonl", |row| {
        let rounding = rounding(row);
        row[4].as_array().unwrap().iter().find_map(|pair| {
            let moment = pair[0].as_i64().unwrap();
            differs(rounding.round(moment).into(), &pair[1]).map(|ours| format!("{moment}: {ours}"))
        })
    });
}

#[test]
fn buckets_follow_each_other_the_same_way() {
    check("next.jsonl", |row| {
        let rounding = rounding(row);
        row[4].as_array().unwrap().windows(2).find_map(|keys| {
            let start = keys[0].as_i64().unwrap();
            differs(rounding.next(start).into(), &keys[1]).map(|ours| format!("{start}: {ours}"))
        })
    });
}

#[test]
fn zone_ids_are_the_same() {
    // The start of the day that this moment is in.
    let moment = 1_720_000_000_123;
    check("zone_ids.jsonl", |row| {
        let ours = match TimeZone::parse(text(&row[0])) {
            Ok(zone) => Rounding::new(Interval::Day, zone, 0).unwrap().round(moment).into(),
            Err(error) => error.to_string().into(),
        };
        differs(ours, &row[1])
    });
}

#[test]
fn zones_have_the_same_names() {
    let format = DateFormat::parse_pattern("z'|'zzzz'|'v'|'vvvv").unwrap();
    // In February and in July 2024.
    let moments = [1_706_936_700, 1_719_983_100];
    check("zone_names.jsonl", |row| {
        let zone = zone(&row[0]);
        moments.iter().zip(&row[1..]).find_map(|(seconds, expected)| {
            let ours = format.format(i128::from(*seconds) * 1_000_000_000, zone.as_ref());
            differs(ours.unwrap().into(), expected)
        })
    });
}
