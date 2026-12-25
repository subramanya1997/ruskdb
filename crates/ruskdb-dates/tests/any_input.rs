//! Nothing that a request can contain may panic or take long.

use ruskdb_dates::{DateFormat, Interval, Locale, Rounding, TimeZone, parse_offset, to_millis, to_nanos};

const PATTERNS: [&str; 16] = [
    "strict_date_optional_time||epoch_millis",
    "date_optional_time||epoch_second",
    "iso8601",
    "basic_week_date_time||basic_ordinal_date_time",
    "week_date_time",
    "strict_weekyear_week_day||year_month",
    "yyyy-MM-dd HH:mm:ss",
    "uuuuuu/MMMM/d EEEE",
    "YYYY 'week' w e",
    "GGGG y[y][y] D",
    "h:mm a B zzzz",
    "k K n N A SSSSSSSSS",
    "yyyy-MM-dd'T'HH:mm:ss.SSSSSSXXXXX'['VV']'",
    "MMM dd uuuu O OOOO Z",
    "Q qqq QQQQ W F",
    "ppppppppH",
];

/// Every start of some dates, also with one character replaced.
fn texts() -> Vec<String> {
    let whole = [
        "2024-02-03T04:05:06.789+01:00",
        "-999999999-12-31T23:59:59.999999999-18:00",
        "9223372036854775807",
        "-9223372036854775808.999999",
        "2024W056T040506Z",
        "Wednesday, February é日本 12 AM Central European Time",
        "2024-02-03||+1M/d-99999999y",
        "now-2147483648y/y+2147483647M",
    ];
    let mut texts = vec!["9".repeat(100_000), "-".repeat(1000), "é".repeat(10_000), "0".repeat(400) + "1"];
    for text in whole {
        for (at, _) in text.char_indices() {
            texts.push(text[..at].to_owned());
            for other in ["", "9", "-", "é", "\0", "٣", "\u{10ffff}"] {
                let rest = text[at..].chars().skip(1).collect::<String>();
                texts.push(format!("{}{other}{rest}", &text[..at]));
            }
        }
    }
    texts
}

fn zones() -> [Option<TimeZone>; 4] {
    [None, Some("Europe/Berlin"), Some("Pacific/Apia"), Some("-18:00")]
        .map(|id| id.map(|id| TimeZone::parse(id).unwrap()))
}

#[test]
fn no_text_makes_a_format_panic() {
    let zones = zones();
    let texts = texts();
    for pattern in PATTERNS {
        let english = DateFormat::parse_pattern(pattern).unwrap();
        for format in [english.clone(), english.with_locale(Locale::Root)] {
            for (text, zone) in
                texts.iter().flat_map(|text| zones.iter().map(move |zone| (text, zone.as_ref())))
            {
                let moments = [
                    format.parse(text, zone),
                    format.parse_last(text, zone),
                    format.date_math(text, 0, zone, false),
                    format.date_math(text, 0, zone, true),
                ];
                for nanos in moments.into_iter().flatten() {
                    // What was read can be written, if not in every format.
                    let _ = format.format(nanos, zone);
                    let _ = (to_millis(nanos), to_nanos(nanos));
                }
            }
        }
    }
}

#[test]
fn no_text_makes_anything_else_panic() {
    for text in texts() {
        let _ = DateFormat::parse_pattern(&text);
        let _ = TimeZone::parse(&text);
        let _ = Interval::calendar(&text);
        let _ = Interval::fixed(&text);
        let _ = parse_offset(&text);
    }
    for letter in ('\0'..='~').chain(['é', '日']) {
        for count in [1, 2, 3, 4, 5, 6, 9, 19, 20, 1000] {
            let pattern = letter.to_string().repeat(count);
            let Ok(format) = DateFormat::parse_pattern(&pattern) else { continue };
            for nanos in [i128::MIN, i128::from(i64::MIN), -1, 0, i128::from(i64::MAX), i128::MAX] {
                let _ = format.format(nanos, None);
            }
        }
    }
}

#[test]
fn no_moment_makes_a_format_or_rounding_panic() {
    let formats = PATTERNS.map(|pattern| DateFormat::parse_pattern(pattern).unwrap());
    let intervals = ["1ms", "7d", "106751991167d"].map(|text| Interval::fixed(text).unwrap()).into_iter();
    let calendar =
        ["1s", "1m", "1h", "1d", "1w", "1M", "1q", "1y"].map(|text| Interval::calendar(text).unwrap());
    let intervals: Vec<Interval> = intervals.chain(calendar).collect();
    let mut millis = vec![i64::MIN, i64::MAX, 0];
    for shift in 0..63 {
        millis.extend([1 << shift, -(1 << shift), i64::MAX - (1 << shift), i64::MIN + (1 << shift)]);
    }
    for zone in zones() {
        for (format, ms) in formats.iter().flat_map(|format| millis.iter().map(move |ms| (format, *ms))) {
            let _ = format.format(i128::from(ms) * 1_000_000, zone.as_ref());
            let _ = format.date_math("now/w+1y/M", i128::from(ms) * 1_000_000, zone.as_ref(), true);
        }
        for interval in &intervals {
            for offset in [0, 3_600_000, i64::MIN, i64::MAX] {
                let zone = zone.clone().unwrap_or(TimeZone::UTC);
                let rounding = Rounding::new(*interval, zone, offset).unwrap();
                for ms in &millis {
                    let start = rounding.round(*ms);
                    let _ = rounding.next(start);
                }
            }
        }
    }
}
