//! How long the paths take that run for every document. To see the times:
//! `cargo test --release -p ruskdb-dates --test timing -- --ignored --nocapture`

use std::hint::black_box;
use std::time::{Duration, Instant};

use ruskdb_dates::{DateFormat, Interval, Rounding, TimeZone};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const COUNT: usize = 1 << 20;

/// The best of several rounds, as other programs share the machine.
fn measure<T>(name: &str, inputs: &[T], mut run: impl FnMut(&T) -> i128) -> Duration {
    let round = |_| {
        let start = Instant::now();
        let sum = inputs.iter().fold(0i128, |sum, input| sum.wrapping_add(run(black_box(input))));
        black_box(sum);
        start.elapsed()
    };
    let best = (0..9).map(round).min().unwrap_or_default();
    println!("{name}: {:.1} ns", best.as_nanos() as f64 / inputs.len() as f64);
    best
}

/// Moments spread over some thirty years, in milliseconds.
fn moments() -> Vec<i64> {
    let mut state = 1u64;
    let next = |_| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 24) as i64
    };
    (0..COUNT).map(next).map(|n| 800_000_000_000 + n % 1_000_000_000_000).collect()
}

#[test]
#[ignore = "a measurement"]
fn reading_dates_is_no_slower_than_the_time_crate() {
    let format = DateFormat::parse_pattern("strict_date_optional_time||epoch_millis").unwrap();
    for zone in ["Z", "+01:00"] {
        let zoned = TimeZone::parse(zone).unwrap();
        let format_nanos = |ms: &i64| format.format(i128::from(*ms) * 1_000_000, Some(&zoned)).unwrap();
        let texts: Vec<String> = moments().iter().map(format_nanos).collect();
        println!("{}", texts[0]);
        let theirs = measure("  time", &texts, |text| {
            OffsetDateTime::parse(text, &Rfc3339).unwrap().unix_timestamp_nanos()
        });
        let ours = measure("  ruskdb-dates", &texts, |text| format.parse(text, None).unwrap());
        assert!(ours <= theirs);
    }
}

#[test]
#[ignore = "a measurement"]
fn rounding() {
    let moments = moments();
    let mut sorted = moments.clone();
    sorted.sort_unstable();
    for zone in ["UTC", "Europe/Berlin"] {
        for (name, interval) in
            [("1h", Interval::fixed("1h").unwrap()), ("day", Interval::Day), ("month", Interval::Months(1))]
        {
            let rounding = Rounding::new(interval, TimeZone::parse(zone).unwrap(), 0).unwrap();
            measure(&format!("{zone} {name}"), &moments, |&ms| rounding.round(ms).into());
            measure(&format!("{zone} {name}, in order"), &sorted, |&ms| rounding.round(ms).into());
        }
    }
}
