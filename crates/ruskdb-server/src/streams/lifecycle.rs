//! The lifecycle of failure stores: they go on with a new index from time to
//! time, and an index is deleted once all in it is older than it has to be
//! kept.
//!
//! Every node sees to that. If two do the same at once, one of them finds
//! that it has been done. As this deletes data without being asked, it
//! does so only by what the registry says: which indexes belong to a stream,
//! when each took its last document, and for how long the stream wants to
//! keep it. The time is that of the bucket, not of a node.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Access, Backing, Expired, Expiry, FailureOptions, Row, Stream, Streams};

use crate::Node;
use crate::rollover::{Condition, Measure, judge_at};
use crate::units::{parse_time, time_text};

/// How often the ages are looked at.
const CHECKED_EVERY: Duration = Duration::from_secs(300);

/// By how much two clocks may differ over that time.
const TOLERANCE: Duration = Duration::from_secs(60);

/// Indexes to look at in one pass for when they took their last documents.
const NOTED_AT_ONCE: usize = 100;

/// The rows of a stream that have a lifecycle.
const ROWS: [Row; 1] = [Row::Failures];

/// How long failures are kept if nothing is said about it.
const USUAL_RETENTION: &str = "30d";

const DAY: u128 = 86_400_000_000_000;

/// When an index is to be followed by the next, by how long it is kept: then
/// not much is kept for much longer.
const AGES: [(u128, &str); 3] = [(DAY, "1h"), (14 * DAY, "1d"), (90 * DAY, "7d")];
const OLDEST: &str = "30d";

/// Large enough for one index.
pub(crate) const MOST_DOCS: u64 = 200_000_000;
pub(crate) const LARGEST: (&str, u64) = ("50gb", 50 << 30);

/// What the lifecycle of a failure store comes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Aging {
    /// As it was given, or else what is usual.
    pub retention: String,
    /// Whether it was given.
    pub is_own: bool,
    /// How old an index gets before the next one follows it.
    pub max_age: &'static str,
    nanos: u128,
}

impl Aging {
    /// None if it was turned off.
    pub fn of(options: Option<&FailureOptions>) -> Result<Option<Self>> {
        let lifecycle = options.and_then(|options| options.lifecycle.as_ref());
        if lifecycle.is_some_and(|lifecycle| !lifecycle.enabled) {
            return Ok(None);
        }
        let own = lifecycle.and_then(|lifecycle| lifecycle.data_retention.clone());
        let is_own = own.is_some();
        let retention = own.unwrap_or_else(|| USUAL_RETENTION.into());
        let nanos = parse_time("data_retention", &retention)?;
        let max_age = AGES.iter().find(|(most, _)| nanos <= *most).map_or(OLDEST, |(_, age)| age);
        Ok(Some(Self { retention, is_own, max_age, nanos }))
    }

    /// Whether what ended then has been kept for long enough by `now`. What
    /// ends in the future has not.
    fn is_over(&self, ended_at_ms: u64, now: u64) -> bool {
        now.checked_sub(ended_at_ms).is_some_and(|age| u128::from(age) * 1_000_000 >= self.nanos)
    }

    fn conditions(&self) -> Result<[Condition; 4]> {
        let most = |measure, limit| Condition { measure, required: false, limit };
        Ok([
            Condition { measure: Measure::Docs, required: true, limit: 1 },
            most(Measure::Age, parse_time("max_age", self.max_age)?),
            most(Measure::ShardDocs, MOST_DOCS.into()),
            most(Measure::ShardSize, LARGEST.1.into()),
        ])
    }
}

/// What a stream asks for one of its rows. None if nothing in it is to be
/// touched.
fn aging(stream: &Stream, row: Row) -> Result<Option<Aging>> {
    match row {
        Row::Failures if !stream.failures.indexes.is_empty() => Aging::of(stream.failures.options.as_ref()),
        _ => Ok(None),
    }
}

/// The indexes of a row that have been kept for long enough at the time `now`.
/// The one that takes new documents never is among them, nor one of which it
/// is not known when it took its last, or which took it in the future: then
/// some clock is or was wrong.
fn due<'a>(
    stream: &'a Stream,
    row: Row,
    aging: &'a Aging,
    now: u64,
) -> impl Iterator<Item = (&'a Backing, u64)> {
    let before = stream.row(row).split_last().map_or(&[][..], |(_, before)| before);
    let ended = before.iter().filter_map(|backing| Some((backing, backing.ended_at_ms?)));
    ended.filter(move |(_, ended_at)| aging.is_over(*ended_at, now))
}

/// Whether the clock of the bucket went on like that of this process since it
/// was last read. For a bucket in a local folder it is that of the machine,
/// which somebody may set.
fn runs_steadily(was: u64, now: u64, elapsed: Duration) -> bool {
    let expected = u128::from(was) + elapsed.as_millis();
    u128::from(now).abs_diff(expected) <= TOLERANCE.as_millis()
}

/// Has data streams keep to their lifecycles for as long as the node runs.
pub async fn keep_to_lifecycles(node: Node) {
    let mut read: Option<(Instant, u64)> = None;
    loop {
        tokio::time::sleep(CHECKED_EVERY).await;
        let last = read.take();
        let now = match node.time_if_needed().await {
            Ok(Some(now)) => now,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(%error, "could not look at the lifecycles of data streams");
                continue;
            }
        };
        let at = Instant::now();
        read = Some((at, now));
        let Some((before, was)) = last else { continue };
        if !runs_steadily(was, now, at - before) {
            tracing::warn!("the clock has been set or the machine slept; old data is not deleted yet");
            continue;
        }
        if let Err(error) = node.age_streams(now).await {
            tracing::warn!(%error, "could not see to the age of data streams");
        }
    }
}

impl Node {
    /// The time by the clock of the bucket, unless there is nothing that
    /// could be too old.
    async fn time_if_needed(&self) -> Result<Option<u64>> {
        let staleness = self.config.search.manifest_staleness;
        let (streams, expired) = self.metastore.registry().read_both::<Streams, Expired>(staleness).await?;
        let ages = |stream: &Stream| ROWS.iter().any(|row| !matches!(aging(stream, *row), Ok(None)));
        if expired.0.is_empty() && !streams.iter().any(|(_, stream)| ages(stream)) {
            return Ok(None);
        }
        self.metastore.bucket_time().await.map(Some)
    }

    /// When an index took its last document, if it has just been followed by
    /// another. Not before it was last changed, should the clock have been
    /// set back.
    pub(super) async fn ended_now(&self, index: &str) -> Option<u64> {
        let now = self.metastore.bucket_time();
        match tokio::try_join!(now, self.metastore.last_change(index)) {
            Ok((now, changed)) => Some(now.max(changed)),
            Err(error) => {
                tracing::warn!(index, %error, "could not note when an index took its last document");
                None
            }
        }
    }

    /// Does for all data streams what is due at the time `now`, in
    /// milliseconds by the clock of the bucket: has them go on with new
    /// indexes, and deletes those they need not keep any longer.
    pub async fn age_streams(&self, now: u64) -> Result<()> {
        // What was left behind when somebody was interrupted.
        self.delete_expired(now).await?;
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let mut expired = false;
        for (name, stream) in streams.iter() {
            for row in ROWS {
                // The next pass tries again; the others need not wait.
                match self.age_row(name, stream, row, now).await {
                    Ok(some) => expired |= some,
                    Err(error) => {
                        tracing::warn!(stream = name, %error, "could not see to the age of a data stream");
                    }
                }
            }
        }
        if expired { self.delete_expired(now).await } else { Ok(()) }
    }

    /// Whether some of its indexes are to be deleted.
    async fn age_row(&self, name: &str, stream: &Stream, row: Row, now: u64) -> Result<bool> {
        let Some(aging) = aging(stream, row)? else { return Ok(false) };
        let expired = self.expire(name, stream, row, &aging, now).await?;
        if let Some(last) = stream.row(row).last() {
            let manifest = self.metastore.refresh(&last.index).await?;
            if manifest.uuid == last.uuid && judge_at(&aging.conditions()?, &manifest, now).0 {
                match self.move_on(name, row, stream).await {
                    // Another node has just done it.
                    Ok(_) | Err(Error::Conflict(_)) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(expired)
    }

    /// Takes the indexes out of a stream that it need not keep any longer.
    /// Which they are is decided in the change of the registry itself, by what
    /// the stream says at that moment.
    async fn expire(&self, name: &str, stream: &Stream, row: Row, aging: &Aging, now: u64) -> Result<bool> {
        let mut ended = HashMap::new();
        let before = stream.row(row).split_last().map_or(&[][..], |(_, before)| before);
        for backing in before.iter().filter(|backing| backing.ended_at_ms.is_none()).take(NOTED_AT_ONCE) {
            match self.metastore.last_change(&backing.index).await {
                Ok(at) => drop(ended.insert(backing.uuid.clone(), at)),
                Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let mut can_go = HashSet::new();
        for (Backing { index, uuid, .. }, _) in due(stream, row, aging, now) {
            let found = self.metastore.refresh(index).await;
            match found.and_then(|manifest| manifest.check(Access::Delete).map(|()| manifest)) {
                Ok(manifest) if manifest.uuid == *uuid => drop(can_go.insert(uuid.as_str())),
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(error) => tracing::warn!(stream = name, index, %error, "cannot delete an old index"),
            }
        }
        if ended.is_empty() && can_go.is_empty() {
            return Ok(false);
        }
        let edit = |streams: &mut Streams, expired: &mut Expired| {
            let Some(now_is) = streams.get(name).filter(|now_is| now_is.id == stream.id).cloned() else {
                return Ok(false);
            };
            streams.note_ends(name, row, &ended)?;
            let Some(aging) = self::aging(&now_is, row)? else { return Ok(false) };
            let mut some = false;
            for (backing, ended_at_ms) in due(&now_is, row, &aging, now) {
                if can_go.contains(backing.uuid.as_str()) {
                    streams.remove_index(name, row, &backing.index)?;
                    let (uuid, retention) = (backing.uuid.clone(), aging.retention.clone());
                    let expiry = Expiry { uuid, stream: name.to_string(), ended_at_ms, retention };
                    expired.0.insert(backing.index.clone(), expiry);
                    some = true;
                }
            }
            Ok(some)
        };
        self.metastore.registry().update_both(edit).await
    }

    /// Deletes the indexes that streams have given up.
    async fn delete_expired(&self, now: u64) -> Result<()> {
        let expired = self.metastore.registry().read::<Expired>(Duration::ZERO).await?;
        let mut done = HashSet::new();
        for (index, expiry) in &expired.0 {
            let Expiry { uuid, stream, ended_at_ms, retention } = expiry;
            match self.delete_exactly(index, Some(uuid)).await {
                Ok(()) => {
                    let age = time_text(u128::from(now.saturating_sub(*ended_at_ms)) * 1_000_000);
                    tracing::info!(index, stream, age, retention, "old index of a data stream deleted");
                }
                Err(Error::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(index, stream, %error, "could not delete an old index of a data stream");
                    continue;
                }
            }
            done.insert(uuid.as_str());
        }
        if done.is_empty() {
            return Ok(());
        }
        let edit = |expired: &mut Expired| {
            expired.0.retain(|_, expiry| !done.contains(expiry.uuid.as_str()));
            Ok(())
        };
        self.metastore.registry().update(edit).await
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_metastore::{Failures, Lifecycle};
    use serde_json::json;

    use super::*;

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
            let lifecycle = Lifecycle { enabled: true, data_retention: Some(retention.into()) };
            let options = FailureOptions { enabled: None, lifecycle: Some(lifecycle) };
            assert_eq!(Aging::of(Some(&options)).unwrap().unwrap().max_age, max_age, "{retention}");
        }
        assert_eq!(Aging::of(None).unwrap().unwrap().max_age, "7d");
        let off = Lifecycle { enabled: false, data_retention: Some("1d".into()) };
        assert_eq!(Aging::of(Some(&FailureOptions { enabled: None, lifecycle: Some(off) })).unwrap(), None);
    }

    #[test]
    fn only_what_ended_long_enough_ago_is_due() {
        const HOUR: u64 = 3_600_000;
        let now = 1_000 * HOUR;
        let ended =
            [Some(now - 25 * HOUR), None, Some(now - 24 * HOUR), Some(now - 23 * HOUR), Some(now + 1)];
        let backing = |(place, ended_at_ms): (usize, Option<u64>)| Backing {
            index: place.to_string(),
            uuid: place.to_string(),
            ended_at_ms,
        };
        // The last one takes new documents, whatever is noted about it.
        let all = ended.into_iter().chain([Some(0)]).enumerate().map(backing);
        let failures = Failures { indexes: all.collect(), ..Failures::default() };
        let first = Backing { index: "data".into(), uuid: "data".into(), ended_at_ms: Some(0) };
        let stream = json!({ "id": "", "generation": 1, "indexes": [first], "failures": failures });
        let stream: Stream = serde_json::from_value(stream).unwrap();
        let lifecycle = Lifecycle { enabled: true, data_retention: Some("1d".into()) };
        let options = FailureOptions { enabled: None, lifecycle: Some(lifecycle) };
        let aging = Aging::of(Some(&options)).unwrap().unwrap();
        let due_at = |now: u64| {
            let due = due(&stream, Row::Failures, &aging, now);
            due.map(|(backing, _)| backing.index.clone()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(due_at(now), "0 2");
        assert_eq!(due_at(now + HOUR), "0 2 3");
        assert_eq!((due_at(0), due_at(u64::MAX)), (String::new(), "0 2 3 4".into()));
    }

    #[test]
    fn a_clock_that_was_set_is_noticed() {
        let passed = Duration::from_secs(300);
        for (now, steady) in [
            (1_300_000, true),
            (1_359_000, true),
            (1_241_000, true),
            (1_361_000, false),
            (1_000_000, false),
            (86_400_000, false),
            (0, false),
        ] {
            assert_eq!(runs_steadily(1_000_000, now, passed), steady, "{now}");
        }
    }
}
