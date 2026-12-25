//! The lifecycle of data streams and their failure stores: they go on with a
//! new index from time to time, and an index is deleted once all in it is
//! older than it has to be kept.
//!
//! Every node sees to that. If two do the same at once, one of them finds
//! that it has been done. As this deletes data without being asked, it
//! does so only by what the registry says: which indexes belong to a stream,
//! when each took its last document, and for how long the stream wants to
//! keep it. The time is that of the bucket, not of a node. A data stream that
//! has not been given a lifecycle is left alone.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Access, Backing, Expired, Expiry, Manifest, Row, Stream, Streams};

use super::aging::{Aging, Limits, lifecycle_of, origin, policy_of, takes_late_ones, thins_out};
use crate::Node;
use crate::cluster::Persistent;
use crate::rollover::judge_at;
use crate::units::time_text;

/// How often the ages are looked at.
const CHECKED_EVERY: Duration = Duration::from_secs(300);

/// By how much two clocks may differ over that time.
const TOLERANCE: Duration = Duration::from_secs(60);

/// Indexes to look at in one pass for when they took their last documents.
const NOTED_AT_ONCE: usize = 100;

const ROWS: [Row; 2] = [Row::Data, Row::Failures];

/// What a stream asks for one of its rows. None if nothing in it is to be
/// touched.
fn aging(name: &str, stream: &Stream, row: Row, limits: &Limits) -> Result<Option<Aging>> {
    match stream.row(row).is_empty() {
        true => Ok(None),
        false => Aging::of(name, row, lifecycle_of(stream, row), limits),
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

/// What was found out about the indexes in a row of a stream before the
/// registry is changed.
struct Seen<'a> {
    name: &'a str,
    id: &'a str,
    row: Row,
    /// When those took their last documents of which that was not known, by
    /// their uuids.
    ended: HashMap<String, u64>,
    /// Those that may be deleted if they are old enough, and from when their
    /// documents are at least.
    can_go: HashMap<String, u64>,
}

impl Seen<'_> {
    /// Moves what a stream need not keep any longer to what is to be deleted.
    /// Only what the registry says in this very change counts for that.
    fn give_up(
        &self,
        streams: &mut Streams,
        expired: &mut Expired,
        limits: &Limits,
        now: u64,
    ) -> Result<bool> {
        let (name, row) = (self.name, self.row);
        let Some(stream) = streams.get(name).filter(|stream| stream.id == self.id).cloned() else {
            return Ok(false);
        };
        streams.note_ends(name, row, &self.ended)?;
        let Some(aging) = aging(name, &stream, row, limits)? else { return Ok(false) };
        let Some((retention, _)) = &aging.retention else { return Ok(false) };
        let mut some = false;
        for (Backing { index, uuid, .. }, ended_at_ms) in due(&stream, row, &aging, now) {
            if !self.can_go.get(uuid).is_some_and(|origin| aging.is_over(ended_at_ms.max(*origin), now)) {
                continue;
            }
            streams.remove_index(name, row, index)?;
            let (uuid, stream, retention) = (uuid.clone(), name.to_string(), retention.clone());
            expired.0.insert(index.clone(), Expiry { uuid, stream, ended_at_ms, retention });
            some = true;
        }
        Ok(some)
    }
}

/// What has been done for a row.
#[derive(Debug, Default)]
struct Aged {
    /// Whether some of its indexes are to be deleted.
    expired: bool,
    /// Those that should be, but cannot.
    stuck: Vec<String>,
}

impl Node {
    /// The time by the clock of the bucket, unless there is nothing that
    /// could be too old.
    async fn time_if_needed(&self) -> Result<Option<u64>> {
        let staleness = self.config.search.manifest_staleness;
        let (streams, expired) = self.metastore.registry().read_both::<Streams, Expired>(staleness).await?;
        let limits = self.limits(staleness).await?;
        let ages = |(name, stream): (&str, &Stream)| {
            ROWS.iter().any(|row| !matches!(aging(name, stream, *row, &limits), Ok(None)))
        };
        if expired.0.is_empty() && !streams.iter().any(ages) {
            return Ok(None);
        }
        self.metastore.bucket_time().await.map(Some)
    }

    /// How long data streams keep documents, by the settings of the cluster.
    pub(crate) async fn limits(&self, max_staleness: Duration) -> Result<Limits> {
        Ok(Limits::of(&self.persistent_settings(max_staleness).await?.settings))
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
        let limits = self.limits(Duration::ZERO).await?;
        let (mut expired, mut stuck) = (false, BTreeSet::new());
        for (name, stream) in streams.iter() {
            for row in ROWS {
                // The next pass tries again; the others need not wait.
                match self.age_row(name, stream, row, &limits, now).await {
                    Ok(aged) => {
                        expired |= aged.expired;
                        stuck.extend(aged.stuck);
                    }
                    Err(error) => {
                        tracing::warn!(stream = name, %error, "could not see to the age of a data stream");
                        stuck.extend(stream.row(row).last().map(|last| last.index.clone()));
                    }
                }
            }
        }
        *self.stuck.lock() = stuck;
        if expired { self.delete_expired(now).await } else { Ok(()) }
    }

    async fn age_row(
        &self,
        name: &str,
        stream: &Stream,
        row: Row,
        limits: &Limits,
        now: u64,
    ) -> Result<Aged> {
        let Some(aging) = aging(name, stream, row, limits)? else { return Ok(Aged::default()) };
        let aged = self.expire(name, stream, row, &aging, now).await?;
        if let Some(last) = stream.row(row).last() {
            let manifest = self.metastore.refresh(&last.index).await?;
            if thins_out(lifecycle_of(stream, row), manifest.config.mode()) {
                tracing::warn!(stream = name, "time series are not thinned out: that is not supported yet");
            }
            let is_managed = manifest.uuid == last.uuid && policy_of(&manifest.config).is_none();
            if is_managed && judge_at(&aging.conditions()?, &manifest, now).0 {
                match self.move_on(name, row, stream).await {
                    // Another node has just done it.
                    Ok(_) | Err(Error::Conflict(_)) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(aged)
    }

    /// Takes the indexes out of a stream that it need not keep any longer.
    /// Which they are is decided in the change of the registry itself, by what
    /// the stream says at that moment.
    async fn expire(&self, name: &str, stream: &Stream, row: Row, aging: &Aging, now: u64) -> Result<Aged> {
        let mut ended = HashMap::new();
        let before = stream.row(row).split_last().map_or(&[][..], |(_, before)| before);
        for backing in before.iter().filter(|backing| backing.ended_at_ms.is_none()).take(NOTED_AT_ONCE) {
            match self.metastore.last_change(&backing.index).await {
                Ok(at) => drop(ended.insert(backing.uuid.clone(), at)),
                Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        // Those that nothing speaks against, and from when they are at least.
        let origin_of = |manifest: &Manifest| -> Result<Option<u64>> {
            let config = &manifest.config;
            if policy_of(config).is_some() || takes_late_ones(config, now)? {
                return Ok(None);
            }
            manifest.check(Access::Delete)?;
            Ok(origin(config))
        };
        let (mut can_go, mut stuck) = (HashMap::new(), Vec::new());
        for (Backing { index, uuid, .. }, _) in due(stream, row, aging, now) {
            let found = self.metastore.refresh(index).await;
            match found.and_then(|manifest| Ok(origin_of(&manifest)?.filter(|_| manifest.uuid == *uuid))) {
                Ok(origin) => can_go.extend(origin.map(|origin| (uuid.clone(), origin))),
                Err(Error::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(stream = name, index, %error, "cannot delete an old index");
                    stuck.push(index.clone());
                }
            }
        }
        if ended.is_empty() && can_go.is_empty() {
            return Ok(Aged { expired: false, stuck });
        }
        let seen = Seen { name, id: &stream.id, row, ended, can_go };
        let edit = |streams: &mut Streams, expired: &mut Expired, cluster: &Persistent| {
            seen.give_up(streams, expired, &Limits::of(&cluster.settings), now)
        };
        let expired = self.metastore.registry().update_both_by(edit).await?;
        Ok(Aged { expired, stuck })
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
    use ruskdb_metastore::Lifecycle;
    use serde_json::json;

    use super::*;

    const HOUR: u64 = 3_600_000;
    const NOW: u64 = 1_000 * HOUR;

    /// Streams with one that keeps its documents for a day.
    fn streams() -> Streams {
        let ended =
            [Some(NOW - 25 * HOUR), None, Some(NOW - 24 * HOUR), Some(NOW - 23 * HOUR), Some(NOW + 1)];
        // The last one takes new documents, whatever is noted about it.
        let all = ended.into_iter().chain([Some(0)]).enumerate();
        let all = all.map(|(place, ended_at_ms)| {
            let index = place.to_string();
            Backing { uuid: index.clone(), index, ended_at_ms }
        });
        let stream = json!({
            "id": "s",
            "generation": 6,
            "indexes": all.collect::<Vec<_>>(),
            "lifecycle": { "enabled": true, "data_retention": "1d" },
        });
        serde_json::from_value(json!({ "a": stream })).unwrap()
    }

    #[test]
    fn only_what_ended_long_enough_ago_is_due() {
        let streams = streams();
        let stream = streams.get("a").unwrap();
        let aging = aging("a", stream, Row::Data, &Limits::default()).unwrap().unwrap();
        let due_at = |now: u64| {
            let due = due(stream, Row::Data, &aging, now);
            due.map(|(backing, _)| backing.index.clone()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(due_at(NOW), "0 2");
        assert_eq!(due_at(NOW + HOUR), "0 2 3");
        assert_eq!((due_at(0), due_at(u64::MAX)), (String::new(), "0 2 3 4".into()));
    }

    /// Whatever a node has seen before.
    #[test]
    fn what_the_registry_says_in_the_end_decides() {
        type Change = fn(&mut Streams);
        let cases: [(&str, Change, &str); 8] = [
            ("nothing", |_| {}, "0 2"),
            ("kept for longer", |all| keep(all, Some("25h")), "0"),
            ("kept for ever", |all| keep(all, None), ""),
            ("lifecycle off", |all| lifecycle(all, |it| it.enabled = false), ""),
            ("no lifecycle", |all| all.change("a", |stream| stream.lifecycle = None).unwrap(), ""),
            ("another stream", |all| all.change("a", |stream| stream.id = "t".into()).unwrap(), ""),
            ("no stream", |all| drop(all.delete("a")), ""),
            ("one taken out", |all| all.remove_index("a", Row::Data, "0").unwrap(), "2"),
        ];
        for (what, change, gone) in cases {
            let mut streams = streams();
            change(&mut streams);
            // All of them could go, but one says that it is younger.
            let can_go = (0..6).map(|n| (n.to_string(), if n == 3 { NOW } else { 0 })).collect();
            let ended = HashMap::from([("1".to_string(), 7)]);
            let seen = Seen { name: "a", id: "s", row: Row::Data, ended, can_go };
            let mut expired = Expired::default();
            let some = seen.give_up(&mut streams, &mut expired, &Limits::default(), NOW).unwrap();
            let found: Vec<&str> = expired.0.keys().map(String::as_str).collect();
            assert_eq!((found.join(" "), some), (gone.to_string(), !gone.is_empty()), "{what}");
            assert!(found.iter().all(|index| streams.of(index).is_none()), "{what}");
        }
    }

    fn lifecycle(all: &mut Streams, change: fn(&mut Lifecycle)) {
        all.change("a", |stream| change(stream.lifecycle.as_mut().unwrap())).unwrap();
    }

    fn keep(all: &mut Streams, time: Option<&str>) {
        let time = time.map(str::to_string);
        all.change("a", |stream| stream.lifecycle.as_mut().unwrap().data_retention = time).unwrap();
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
