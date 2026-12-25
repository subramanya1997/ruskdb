//! What the lifecycle of a data stream comes to: how long its indexes are
//! kept, and when each of them is followed by the next.

use ruskdb_common::{Error, IndexConfig, IndexMode, Result, java_text};
use ruskdb_dates::Interval;
use ruskdb_metastore::{Lifecycle, Row, Stream};
use ruskdb_split::Period;
use serde_json::{Value, json};

use crate::cluster::{self, Settings};
use crate::rollover::{Condition, Measure};
use crate::units::parse_time;

const DAY: u128 = 86_400_000_000_000;

/// When an index is to be followed by the next, by how long it is kept: then
/// not much is kept for much longer.
const AGES: [(u128, &str); 3] = [(DAY, "1h"), (14 * DAY, "1d"), (90 * DAY, "7d")];
const OLDEST: &str = "30d";

/// Large enough for one index.
const MOST_DOCS: u64 = 200_000_000;
const LARGEST: (&str, u64) = ("50gb", 50 << 30);

/// Rounds of thinning out that one lifecycle may have, and the shortest time
/// one document may stand for.
const MAX_ROUNDS: usize = 10;
const SHORTEST_INTERVAL: u128 = 300_000_000_000;

/// How long data streams keep documents if they do not say it themselves, and
/// at most. That is decided for the whole cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Limits {
    usual: Option<String>,
    usual_for_failures: Option<String>,
    most: Option<String>,
}

impl Limits {
    pub fn of(settings: &Settings) -> Self {
        let find = |name| cluster::retention(name, settings);
        Self {
            usual: find(cluster::RETENTION),
            usual_for_failures: find(cluster::FAILURES_RETENTION),
            most: find(cluster::MAX_RETENTION),
        }
    }

    pub fn describe(&self) -> Value {
        let mut out = json!({});
        for (name, limit) in [("default_retention", &self.usual), ("max_retention", &self.most)] {
            if let Some(limit) = limit {
                out[name] = limit.clone().into();
            }
        }
        out
    }
}

/// How long the indexes in one row of a stream are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Aging {
    /// None if they are kept for ever, and otherwise also who says so.
    pub retention: Option<(String, &'static str)>,
    /// How old an index gets before the next one follows it.
    pub max_age: &'static str,
    nanos: Option<u128>,
}

impl Aging {
    /// None if there is no lifecycle, or if it was turned off. A failure
    /// store has one unless somebody says otherwise. What the cluster decides
    /// is not for streams that belong to a system, whose names begin with a
    /// dot.
    pub fn of(name: &str, row: Row, lifecycle: Option<&Lifecycle>, limits: &Limits) -> Result<Option<Self>> {
        if !lifecycle.map_or(row == Row::Failures, |lifecycle| lifecycle.enabled) {
            return Ok(None);
        }
        let own = lifecycle.and_then(|lifecycle| lifecycle.data_retention.clone());
        let unlimited = Limits::default();
        let limits = if name.starts_with('.') { &unlimited } else { limits };
        let (usual, by) = match row {
            Row::Data => (&limits.usual, "default_global_retention"),
            Row::Failures => (&limits.usual_for_failures, "default_failures_retention"),
        };
        let usual = usual.clone().map(|time| (time, by));
        let mut retention = own.map(|time| (time, "data_stream_configuration")).or(usual);
        let read = |time: &str| parse_time("data_retention", time);
        let mut nanos = retention.as_ref().map(|(time, _)| read(time)).transpose()?;
        if let Some(most) = &limits.most {
            let limit = read(most)?;
            if nanos.is_none_or(|nanos| nanos > limit) {
                (retention, nanos) = (Some((most.clone(), "max_global_retention")), Some(limit));
            }
        }
        let kept_for = |most: u128| nanos.is_some_and(|nanos| nanos <= most);
        let max_age = AGES.iter().find(|(most, _)| kept_for(*most)).map_or(OLDEST, |(_, age)| age);
        Ok(Some(Self { retention, max_age, nanos }))
    }

    /// Whether what ended then has been kept for long enough by `now`. What
    /// ends in the future has not.
    pub fn is_over(&self, ended_at_ms: u64, now: u64) -> bool {
        let age = now.checked_sub(ended_at_ms).map(|age| u128::from(age) * 1_000_000);
        age.zip(self.nanos).is_some_and(|(age, nanos)| age >= nanos)
    }

    /// When the last index of a row is to be followed by the next.
    pub fn conditions(&self) -> Result<[Condition; 4]> {
        let most = |measure, limit| Condition { measure, required: false, limit };
        Ok([
            Condition { measure: Measure::Docs, required: true, limit: 1 },
            most(Measure::Age, parse_time("max_age", self.max_age)?),
            most(Measure::ShardDocs, MOST_DOCS.into()),
            most(Measure::ShardSize, LARGEST.1.into()),
        ])
    }
}

/// What is asked of one row of a stream.
pub(crate) fn lifecycle_of(stream: &Stream, row: Row) -> Option<&Lifecycle> {
    match row {
        Row::Data => stream.lifecycle.as_ref(),
        Row::Failures => stream.failures.options.as_ref().and_then(|options| options.lifecycle.as_ref()),
    }
}

/// From when on the age of an index counts, if the index itself says so. That
/// is instead of when it was followed by the next, be it earlier or later.
pub(crate) fn origin(config: &IndexConfig) -> Result<Option<u64>> {
    let Some(said) = config.settings.get("lifecycle.origination_date") else { return Ok(None) };
    let said = java_text(said);
    let read = said.parse::<i64>();
    let at =
        read.map_err(|_| Error::invalid(format!("[{said}] is no [index.lifecycle.origination_date]")))?;
    // Less than nothing is what it is if nobody has set it.
    Ok(at.try_into().ok())
}

/// Whether an index of time series still takes documents, although it was
/// followed by the next: those of its time.
pub(crate) fn takes_late_ones(config: &IndexConfig, now: u64) -> Result<bool> {
    Ok(Period::of(config)?.is_some_and(|period| period.until > i128::from(now) * 1_000_000))
}

/// The policy that an index is to be managed by rather than by its stream.
/// There are none here, but whoever has named one has not asked for the
/// index to be deleted by anything else.
pub(crate) fn policy_of(config: &IndexConfig) -> Option<&str> {
    named_policy(config).filter(|_| prefers_policy(config))
}

pub(crate) fn prefers_policy(config: &IndexConfig) -> bool {
    config.settings.get("lifecycle.prefer_ilm").is_none_or(|it| java_text(it) != "false")
}

pub(crate) fn named_policy(config: &IndexConfig) -> Option<&str> {
    let name = config.settings.get("lifecycle.name").and_then(Value::as_str);
    name.filter(|name| !name.is_empty())
}

/// A lifecycle as it is shown, with what it comes to and, if wanted, what
/// goes without saying.
pub(crate) fn describe(lifecycle: Option<&Lifecycle>, aging: Option<&Aging>, defaults: bool) -> Value {
    let mut out = lifecycle.map_or_else(|| json!({}), |lifecycle| json!(lifecycle));
    out["enabled"] = aging.is_some().into();
    if let Some((time, by)) = aging.and_then(|aging| aging.retention.as_ref()) {
        out["effective_retention"] = time.clone().into();
        out["retention_determined_by"] = (*by).into();
    }
    if defaults {
        out["rollover"] = json!({
            "min_docs": 1,
            "max_primary_shard_docs": MOST_DOCS,
            "max_primary_shard_size": LARGEST.0,
            "max_age": format!("{} [automatic]", aging.map_or(OLDEST, |aging| aging.max_age)),
        });
    }
    out
}

/// How long one document stands for once time series are thinned out: a part
/// of the calendar, such as `1w` or `month`, by its usual length, or a time.
pub(crate) fn parse_interval(name: &str, text: &str) -> Result<u128> {
    // A year has 365.2425 days, and a month is a twelfth of it.
    const MONTH: u128 = 2_629_746_000_000_000;
    Ok(match Interval::calendar(text) {
        Ok(Interval::Fixed(millis) | Interval::Clock(millis)) => {
            u128::from(millis.unsigned_abs()) * 1_000_000
        }
        Ok(Interval::Day) => DAY,
        Ok(Interval::Week) => 7 * DAY,
        Ok(Interval::Months(count)) => u128::from(count.unsigned_abs()) * MONTH,
        Err(_) => parse_time(name, text)?,
    })
}

/// Says what about a lifecycle makes no sense.
pub(crate) fn check(lifecycle: &Lifecycle) -> Result<(), String> {
    if let Some(after) = &lifecycle.frozen_after
        && !parse_time("frozen_after", after).is_ok_and(|nanos| nanos > 0)
    {
        return Err("frozen_after must be a positive time value".into());
    }
    let Some(rounds) = &lifecycle.downsampling else {
        return match lifecycle.downsampling_method {
            Some(_) => {
                Err("Downsampling method can only be set when there is at least one downsampling round."
                    .into())
            }
            None => Ok(()),
        };
    };
    if rounds.is_empty() {
        return Err("Downsampling configuration should have at least one round configured.".into());
    }
    if rounds.len() > MAX_ROUNDS {
        let found = rounds.len();
        return Err(format!(
            "Downsampling configuration supports maximum {MAX_ROUNDS} configured rounds. Found: {found}"
        ));
    }
    let mut before = None;
    for round in rounds {
        let (after, interval) = (&round.after, &round.fixed_interval);
        let starts = parse_time("after", after).map_err(|error| error.to_string())?;
        let nanos = parse_interval("fixed_interval", interval).map_err(|error| error.to_string())?;
        if nanos < SHORTEST_INTERVAL {
            return Err(format!(
                "A downsampling round must have a fixed interval of at least five minutes but found: {interval}"
            ));
        }
        if let Some((last, last_starts, last_nanos)) = before.replace((round, starts, nanos)) {
            let source = &last.fixed_interval;
            if starts < last_starts {
                return Err(format!(
                    "A downsampling round must have a later 'after' value than the proceeding, {after} is not \
                     after {}.",
                    last.after
                ));
            }
            if nanos <= last_nanos {
                return Err(format!(
                    "Downsampling interval [{interval}] must be greater than the source index interval [{source}]."
                ));
            }
            if nanos % last_nanos != 0 {
                return Err(format!(
                    "Downsampling interval [{interval}] must be a multiple of the source index interval [{source}]."
                ));
            }
        }
    }
    Ok(())
}

/// Whether a lifecycle asks for time series to be thinned out, which does not
/// happen here. Other indexes are never thinned out.
pub(crate) fn thins_out(lifecycle: Option<&Lifecycle>, mode: IndexMode) -> bool {
    mode == IndexMode::TimeSeries && lifecycle.is_some_and(|it| it.enabled && it.downsampling.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lifecycle(of: Value) -> Lifecycle {
        serde_json::from_value(of).unwrap()
    }

    fn kept(time: &str) -> Option<Lifecycle> {
        Some(lifecycle(json!({ "enabled": true, "data_retention": time })))
    }

    fn limits(usual: Option<&str>, most: Option<&str>) -> Limits {
        let given = [(cluster::RETENTION, usual), (cluster::MAX_RETENTION, most)];
        let given = given.into_iter().filter_map(|(name, time)| Some((name.to_string(), time?.to_string())));
        Limits::of(&given.collect())
    }

    /// As in Elasticsearch 9.6.
    #[test]
    fn indexes_are_followed_sooner_the_shorter_they_are_kept() {
        for (retention, max_age) in [
            ("0ms", "1h"),
            ("24h", "1h"),
            ("25h", "1d"),
            ("14d", "1d"),
            ("337h", "7d"),
            ("90d", "7d"),
            ("91d", "30d"),
        ] {
            let aging = Aging::of("a", Row::Data, kept(retention).as_ref(), &Limits::default());
            assert_eq!(aging.unwrap().unwrap().max_age, max_age, "{retention}");
        }
    }

    #[test]
    fn who_says_how_long_something_is_kept() {
        let (none, own) = (limits(None, None), Some("data_stream_configuration"));
        let (usual, most) = (limits(Some("5d"), None), limits(Some("20d"), Some("7d")));
        let on = Some(lifecycle(json!({ "enabled": true })));
        let off = Some(lifecycle(json!({ "enabled": false, "data_retention": "1d" })));
        let max = Some("max_global_retention");
        for (name, row, lifecycle, limits, retention, by) in [
            ("a", Row::Data, &on, &none, None, None),
            ("a", Row::Data, &on, &usual, Some("5d"), Some("default_global_retention")),
            ("a", Row::Data, &on, &most, Some("7d"), max),
            ("a", Row::Data, &kept("30d"), &usual, Some("30d"), own),
            ("a", Row::Data, &kept("30d"), &most, Some("7d"), max),
            ("a", Row::Data, &kept("168h"), &most, Some("168h"), own),
            (".a", Row::Data, &on, &most, None, None),
            (".a", Row::Data, &kept("30d"), &most, Some("30d"), own),
            ("a", Row::Failures, &None, &none, Some("30d"), Some("default_failures_retention")),
            ("a", Row::Failures, &on, &usual, Some("30d"), Some("default_failures_retention")),
            ("a", Row::Failures, &None, &most, Some("7d"), max),
            (".a", Row::Failures, &None, &most, None, None),
        ] {
            let aging = Aging::of(name, row, lifecycle.as_ref(), limits).unwrap().unwrap();
            let expected = retention.map(str::to_string).zip(by);
            assert_eq!(aging.retention, expected, "{name} {row:?} {lifecycle:?} {limits:?}");
            assert_eq!(aging.is_over(0, u64::MAX), retention.is_some());
        }
        for (row, lifecycle) in [(Row::Data, None), (Row::Data, off.as_ref()), (Row::Failures, off.as_ref())]
        {
            assert_eq!(Aging::of("a", row, lifecycle, &most).unwrap(), None);
        }
    }

    #[test]
    fn what_indexes_say_themselves() {
        let config = |settings: Value| IndexConfig {
            settings: serde_json::from_value(settings).unwrap(),
            ..IndexConfig::default()
        };
        for (said, at) in
            [(json!(5), Some(5)), (json!("5"), Some(5)), (json!("0"), Some(0)), (json!("-1"), None)]
        {
            assert_eq!(origin(&config(json!({ "lifecycle.origination_date": said }))).unwrap(), at);
        }
        assert_eq!(origin(&config(json!({}))).unwrap(), None);
        assert!(origin(&config(json!({ "lifecycle.origination_date": "soon" }))).is_err());
        let until = |end: &str| config(json!({ "mode": "time_series", "time_series.end_time": end }));
        let takes = |config| takes_late_ones(&config, 86_400_000).unwrap();
        assert!(takes(until("1970-01-02T00:00:01Z")) && !takes(until("1970-01-02T00:00:00Z")));
        assert!(!takes(config(json!({}))));
    }

    /// As in Elasticsearch 9.6.
    /// As in Elasticsearch 9.6.
    #[test]
    fn documents_stand_for_parts_of_the_calendar_too() {
        let refused = |intervals: &[&str]| {
            let rounds = intervals.iter().map(|it| json!({ "after": "30d", "fixed_interval": it }));
            let rounds = rounds.collect::<Vec<_>>();
            check(&lifecycle(json!({ "enabled": true, "downsampling": rounds }))).err()
        };
        for right in [&["1w"][..], &["week"], &["1M"], &["hour", "1w"], &["day", "7d"], &["1M", "1q", "1y"]] {
            assert_eq!(refused(right), None, "{right:?}");
        }
        for (wrong, why) in [
            (&["2w"][..], "unit is missing"),
            (&["1W"], "unit is missing"),
            (&["5M"], "unit is missing"),
            (&["minute"], "at least five minutes"),
            (&["7d", "1w"], "must be greater"),
            (&["6d", "1w"], "must be a multiple"),
            (&["1d", "1M"], "must be a multiple"),
        ] {
            assert!(refused(wrong).is_some_and(|reason| reason.contains(why)), "{wrong:?}");
        }
    }

    #[test]
    fn rounds_have_to_make_sense() {
        let round = |after: &str, interval: &str| json!({ "after": after, "fixed_interval": interval });
        for (rounds, why) in [
            (vec![round("1d", "1h"), round("1d", "2h")], ""),
            (vec![], "at least one round"),
            (vec![round("1d", "1h"); 11], "maximum 10 configured rounds. Found: 11"),
            (vec![round("10d", "1h"), round("5d", "10h")], "5d is not after 10d."),
            (vec![round("1d", "1h"), round("5d", "90m")], "[90m] must be a multiple"),
            (vec![round("1d", "2h"), round("5d", "1h")], "[1h] must be greater than"),
            (vec![round("1d", "1s")], "at least five minutes but found: 1s"),
            (vec![round("1d", "2y")], "with value [2y]"),
        ] {
            let checked = check(&lifecycle(json!({ "enabled": true, "downsampling": rounds })));
            match why {
                "" => assert_eq!(checked, Ok(())),
                why => assert!(checked.as_ref().is_err_and(|it| it.contains(why)), "{why}: {checked:?}"),
            }
        }
        for wrong in [json!({ "downsampling_method": "aggregate" }), json!({ "frozen_after": "0d" })] {
            let mut wrong = wrong;
            wrong["enabled"] = true.into();
            assert!(check(&lifecycle(wrong)).is_err());
        }
    }
}
