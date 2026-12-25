//! Data streams whose indexes are in `time_series` mode. Each of these takes
//! the documents of a period of time, and a document goes to the one whose period
//! it is in, whichever that is.
//!
//! The period of the last index ends a little after now. A document that is
//! later than that, but not by much, has the end moved, so that nothing needs
//! to be done for streams nobody writes to. Should a stream go on with a new
//! index at that very moment, the periods of the last two can overlap; the later
//! index is then the one that is written to.

use futures::StreamExt;
use ruskdb_common::{Error, IndexConfig, IndexMode, Problem, Result, java_text};
use ruskdb_dates::DateFormat;
use ruskdb_ingest::DocInput;
use ruskdb_metastore::names::Destination;
use ruskdb_metastore::{Backing, now_ms};
use ruskdb_split::{Period, instant};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use super::own::AT_ONCE;
use crate::Node;
use crate::api::setting_rules;
use crate::units::parse_time;

const START: &str = "time_series.start_time";
const END: &str = "time_series.end_time";

const SECOND: i128 = 1_000_000_000;

/// How much further than asked for an end is moved, so that this does not
/// happen with every document.
const SPARE: i128 = 300 * SECOND;

/// Times to look again if a stream goes on with new indexes all the while.
const MAX_TRIES: usize = 5;

/// How the time of a document can be written, whatever its field says.
const FORMAT: &str = "strict_date_optional_time_nanos||strict_date_optional_time||epoch_millis";

fn now() -> i128 {
    i128::from(now_ms()) * (SECOND / 1000)
}

/// A setting that is a length of time.
fn length(config: &IndexConfig, name: &str) -> Result<i128> {
    let given = config.settings.get(name).map(java_text);
    let text = given.as_deref().or_else(|| setting_rules::usual(name)).unwrap_or("0");
    i128::try_from(parse_time(&format!("index.{name}"), text)?).map_err(Error::internal)
}

/// Decides for an index that is to be part of a stream what is left open: by
/// which fields it routes, and its times. `after` is when the documents of
/// the other indexes end.
pub(crate) fn prepare(config: &mut IndexConfig, after: Option<i128>) -> Result<()> {
    if config.mode() != IndexMode::TimeSeries {
        return Ok(());
    }
    ruskdb_split::route_by_dimensions(config);
    let now = now().div_euclid(SECOND) * SECOND;
    if !config.settings.contains_key(START) {
        let start = after.map_or_else(|| length(config, "look_back_time").map(|back| now - back), Ok)?;
        config.settings.insert(START.into(), instant(start, 3).into());
    }
    if !config.settings.contains_key(END) {
        let start = Period::of(config)?.map_or(now, |period| period.from);
        let end = now.max(start) + length(config, "look_ahead_time")?;
        config.settings.insert(END.into(), instant(end, 3).into());
    }
    Ok(())
}

/// Refuses an index whose documents could be in one of the others as well.
pub(super) fn check_apart(config: &IndexConfig, others: &[(String, Period)]) -> Result<()> {
    let Some(period) = Period::of(config)? else { return Ok(()) };
    match others.iter().find(|(_, other)| other.from < period.until && period.from < other.until) {
        None => Ok(()),
        Some((name, other)) => Err(Error::invalid(format!(
            "backing index [{name}] with range [{}] is overlapping with backing index [{}] with range [{}]",
            told(other, " TO "),
            config.name,
            told(&period, " TO "),
        ))),
    }
}

fn told(period: &Period, between: &str) -> String {
    format!("{}{between}{}", instant(period.from, 3), instant(period.until, 3))
}

/// Periods in their order, those that follow one another as one.
pub(crate) fn joined(mut periods: Vec<Period>) -> Vec<Period> {
    periods.sort_by_key(|period| period.from);
    let mut out: Vec<Period> = Vec::with_capacity(periods.len());
    for period in periods {
        match out.last_mut() {
            Some(last) if period.from <= last.until => last.until = last.until.max(period.until),
            _ => out.push(period),
        }
    }
    out
}

fn timestamp_error(reason: impl Into<String>) -> Problem {
    Problem::bad("timestamp_error", reason.into())
}

/// The time of a document in nanoseconds. `None` if it is no JSON object,
/// which the index has better words for.
fn time_of(raw: &str) -> Result<Option<i128>> {
    #[derive(Deserialize)]
    struct Timed {
        #[serde(rename = "@timestamp", default, deserialize_with = "some")]
        time: Option<Value>,
    }
    fn some<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Value>, D::Error> {
        Value::deserialize(from).map(Some)
    }
    // A list would do for the fields of a struct.
    let is_object = raw.trim_start().starts_with('{');
    let Some(Timed { time }) = serde_json::from_str(raw).ok().filter(|_| is_object) else {
        return Ok(None);
    };
    let refuse = |why: String| {
        let cause = Problem::bad("parsing_exception", why.clone());
        timestamp_error(format!("Error extracting data stream timestamp field: {why}")).because(cause)
    };
    let Some(time) = time else {
        let why = "Failed to parse object: expecting token of type [START_OBJECT] but found [null]";
        return Err(refuse(why.into()).into());
    };
    let found = match &time {
        Value::String(_) | Value::Number(_) => {
            let format = if time.is_string() { FORMAT } else { "epoch_millis" };
            let parsed = DateFormat::parse_pattern(format).map_err(Error::internal)?;
            let text = java_text(&time);
            let why = |_| refuse(format!("failed to parse date field [{text}] with format [{format}]"));
            return Ok(Some(parsed.parse(&text, None).map_err(why)?));
        }
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    };
    let expected = "expecting token of type [VALUE_STRING] or [VALUE_NUMBER]";
    Err(refuse(format!("Failed to parse object: {expected} but found [{found}]")).into())
}

/// The indexes of a stream to choose from, for the documents of one request.
pub(crate) struct Times<'a> {
    node: &'a Node,
    stream: String,
    /// The last one first.
    known: Vec<(String, Period)>,
    /// Those that nobody has looked at so far.
    earlier: Vec<Backing>,
}

/// What came of moving the end of the last index.
enum Move {
    Done,
    TooLate,
    /// The stream has gone on with another index.
    Outdated,
}

impl Node {
    /// Where the documents for a stream go, if that depends on their times.
    pub(crate) async fn times(&self, to: &Destination<'_>) -> Result<Option<Times<'_>>> {
        let Some(within) = to.within.as_ref().filter(|within| !within.direct) else { return Ok(None) };
        let staleness = self.config.search.manifest_staleness;
        let last = self.metastore.manifest(&to.index, staleness).await?;
        let Some(period) = Period::of(&last.config)? else { return Ok(None) };
        let streams = self.metastore.streams(staleness).await?;
        let indexes = streams.get(&within.stream).map_or(&[][..], |stream| &stream.indexes);
        let earlier = indexes.iter().filter(|backing| backing.index != to.index).cloned().collect();
        let known = vec![(to.index.to_string(), period)];
        Ok(Some(Times { node: self, stream: within.stream.clone(), known, earlier }))
    }

    /// The periods of those indexes that have one.
    pub(super) async fn periods(&self, indexes: &[Backing]) -> Result<Vec<(String, Period)>> {
        let staleness = self.config.search.manifest_staleness;
        let look = |backing: Backing| async move {
            match self.metastore.manifest(&backing.index, staleness).await {
                Ok(manifest) if manifest.uuid == backing.uuid => {
                    Ok(Period::of(&manifest.config)?.map(|period| (backing.index, period)))
                }
                Ok(_) | Err(Error::NotFound(_)) => Ok(None),
                Err(error) => Err(error),
            }
        };
        let periods = futures::stream::iter(indexes.to_vec()).map(look).buffered(AT_ONCE);
        let periods: Vec<Result<Option<_>>> = periods.collect().await;
        periods.into_iter().filter_map(Result::transpose).collect()
    }
}

impl Times<'_> {
    /// The index for a document that is to be written to the stream.
    pub async fn index_for(&mut self, doc: &DocInput) -> Result<String> {
        let Some(time) = time_of(&doc.raw)? else { return Ok(self.known[0].0.clone()) };
        for _ in 0..MAX_TRIES {
            if let Some(index) = self.find(time) {
                return Ok(index);
            }
            if !self.earlier.is_empty() {
                let earlier = std::mem::take(&mut self.earlier);
                self.known.extend(self.node.periods(&earlier).await?.into_iter().rev());
                if let Some(index) = self.find(time) {
                    return Ok(index);
                }
            }
            match self.move_end(time).await? {
                Move::Done => return Ok(self.known[0].0.clone()),
                Move::TooLate => return Err(self.outside(time).into()),
                Move::Outdated => {
                    let to = self.node.metastore.index_to_write(&self.stream, false, Default::default());
                    let to = to.await?.into_owned();
                    match self.node.times(&to).await? {
                        Some(times) => *self = times,
                        None => return Ok(to.index.into_owned()),
                    }
                }
            }
        }
        Err(Error::Unavailable(format!(
            "data stream [{}] goes on with new indexes all the time",
            self.stream
        )))
    }

    fn find(&self, time: i128) -> Option<String> {
        self.known.iter().find(|(_, period)| period.contains(time)).map(|(index, _)| index.clone())
    }

    /// Has the last index take a document that is a little too late for it.
    async fn move_end(&mut self, time: i128) -> Result<Move> {
        let (index, period) = &self.known[0];
        if time < period.until || self.known.iter().any(|(_, other)| other.until > period.until) {
            return Ok(Move::TooLate);
        }
        // Others may have done this or gone on with another index.
        let manifest = self.node.metastore.refresh(index).await?;
        if self.node.stream(&self.stream).await?.last().uuid != manifest.uuid {
            return Ok(Move::Outdated);
        }
        let end = now() + length(&manifest.config, "look_ahead_time")?;
        let known = Period::of(&manifest.config)?.unwrap_or(*period);
        if !known.contains(time) {
            if time >= end {
                return Ok(Move::TooLate);
            }
            let end = (end + SPARE).div_euclid(SECOND) * SECOND;
            let edit = |config: &mut IndexConfig| {
                if Period::of(config)?.is_some_and(|period| period.until < end) {
                    config.settings.insert(END.into(), instant(end, 3).into());
                }
                Ok(())
            };
            self.node.reconfigure(&manifest, edit).await?;
        }
        let now = self.node.metastore.manifest(index, self.node.config.search.manifest_staleness).await?;
        self.known[0].1 = Period::of(&now.config)?.unwrap_or(known);
        Ok(Move::Done)
    }

    fn outside(&self, time: i128) -> Problem {
        let ranges: String =
            self.known.iter().rev().map(|(_, period)| format!("[{}]", told(period, ","))).collect();
        timestamp_error(format!(
            "the document timestamp [{}] is outside of ranges of currently writable indices [{ranges}]",
            instant(time, 3)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_that_touch_are_one() {
        let period = |(from, until)| Period { from, until };
        let given = [(5, 7), (0, 2), (2, 3), (6, 6), (9, 10)].map(period).to_vec();
        assert_eq!(joined(given), [(0, 3), (5, 7), (9, 10)].map(period));
        assert_eq!(joined(Vec::new()), []);
    }

    #[test]
    fn times_are_read_from_documents() {
        let millis = |millis: i128| Some(millis * 1_000_000);
        for (raw, expected) in [
            (r#"{"a":{"@timestamp":1},"@timestamp":"1970-01-01T00:00:01.5Z"}"#, millis(1500)),
            // A number is not a year.
            (r#"{"@timestamp":2021}"#, millis(2021)),
            (r#"{"@timestamp":"1619604000000"}"#, millis(1_619_604_000_000)),
            (r#"{"@timestamp":1,"#, None),
            ("[1]", None),
        ] {
            assert_eq!(time_of(raw).unwrap(), expected, "{raw}");
        }
        for (raw, expected) in [
            ("{}", "[START_OBJECT] but found [null]"),
            (r#"{"@timestamp":null}"#, "but found [VALUE_NULL]"),
            (r#"{"@timestamp":["2021"]}"#, "but found [START_ARRAY]"),
            (r#"{"@timestamp":"today"}"#, "failed to parse date field [today]"),
        ] {
            let error = time_of(raw).unwrap_err().to_string();
            assert!(error.contains(expected), "{raw}: {error}");
        }
    }
}
