//! The lifecycle of data streams and their failure stores: they go on with a
//! new index from time to time, and an index is deleted once all in it is
//! older than it has to be kept.
//!
//! Every node sees to that. If two do the same at once, one of them finds
//! that it has been done. As this deletes data without being asked, it
//! does so only by what the registry says: which indexes belong to a stream,
//! when each took its last document, and for how long the stream wants to
//! keep it. The time is that of the bucket, not of a node. What is to be
//! deleted is said one pass before, so that a mistake can be taken back. It is
//! deleted some time after its stream has given it up, when whoever has begun
//! to read it before is done or has pinned it. A data stream that has not been
//! given a lifecycle is left alone.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::{
    Backing, Expired, Expiry, Manifest, Row, SKEW_MS, Stream, Streams, WhileCopied, now_ms,
};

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

/// How old what is known of an index may be when it is looked up whether it
/// says itself that it is older than it looks.
const ORIGIN_KNOWN_FOR: Duration = Duration::from_secs(3600);

const ROWS: [Row; 2] = [Row::Data, Row::Failures];

/// What a stream asks for one of its rows. None if nothing in it is to be
/// touched.
fn aging(name: &str, stream: &Stream, row: Row, limits: &Limits) -> Result<Option<Aging>> {
    match stream.row(row).is_empty() {
        true => Ok(None),
        false => Aging::of(name, row, lifecycle_of(stream, row), limits),
    }
}

/// The indexes of a row but for the last one, which takes new documents.
fn before_last(stream: &Stream, row: Row) -> &[Backing] {
    stream.row(row).split_last().map_or(&[], |(_, before)| before)
}

/// The indexes of a row that have been kept for long enough at the time `now`,
/// and from when on that counts: when they took their last document, or what
/// they say themselves, which is in `origins` by their uuids. The one that
/// takes new documents never is among them, nor one of which it is not known
/// when it took its last, or which took it in the future: then some clock is
/// or was wrong.
fn due<'a, 'b>(
    stream: &'a Stream,
    row: Row,
    aging: &'b Aging,
    origins: &'b HashMap<String, u64>,
    now: u64,
) -> impl Iterator<Item = (&'a Backing, u64)> {
    before_last(stream, row).iter().filter_map(move |backing| {
        let ended_at = backing.ended_at_ms.filter(|at| *at <= now)?;
        let since = origins.get(&backing.uuid).copied().unwrap_or(ended_at);
        aging.is_over(since, now).then_some((backing, since))
    })
}

fn age(since: u64, now: u64) -> String {
    time_text(u128::from(now.saturating_sub(since)) * 1_000_000)
}

/// Whether the clock of the bucket went on like that of this process since it
/// was last read. For a bucket in a local folder it is that of the machine,
/// which somebody may set.
fn runs_steadily(was: u64, now: u64, elapsed: Duration) -> bool {
    let expected = u128::from(was) + elapsed.as_millis();
    u128::from(now).abs_diff(expected) <= TOLERANCE.as_millis()
}

/// Whether the clock of this node shows about the `time` of the bucket.
fn is_right(clock: u64, time: u64) -> bool {
    clock.abs_diff(time) <= SKEW_MS
}

/// Has data streams keep to their lifecycles for as long as the node runs.
pub async fn keep_to_lifecycles(node: Node) {
    let mut read = None;
    loop {
        tokio::time::sleep(CHECKED_EVERY).await;
        let done = match node.time_to_act(&mut read, now_ms).await {
            Ok(Some(now)) => node.age_streams(now).await,
            // Announced means announced in the pass before, not at some time.
            passed_over => {
                node.announced.lock().clear();
                passed_over.map(|_| ())
            }
        };
        if let Err(error) = done {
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
    /// From when on the age of some counts, as they say it themselves.
    origins: HashMap<String, u64>,
    /// Those that may be deleted if they are old enough.
    can_go: HashSet<String>,
    /// When the pass began, whose time is that of the bucket then.
    begun: Instant,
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
        let due = due(&stream, row, &aging, &self.origins, now);
        for (Backing { index, uuid, .. }, ended_at_ms) in due.filter(|(it, _)| self.can_go.contains(&it.uuid))
        {
            streams.remove_index(name, row, index)?;
            let expiry = Expiry {
                uuid: uuid.clone(),
                stream: name.to_string(),
                ended_at_ms,
                retention: retention.clone(),
                given_up_at_ms: Some(now.saturating_add(millis(self.begun.elapsed()))),
                sealed: false,
            };
            expired.0.insert(index.clone(), expiry);
            some = true;
        }
        Ok(some)
    }
}

/// What an index says about itself.
struct Said {
    /// From when on its age counts.
    origin: Option<u64>,
}

/// What has been done for a row.
#[derive(Debug, Default)]
struct Aged {
    /// Those that should be, but cannot.
    stuck: Vec<String>,
    /// Those that are given up now or in the next pass, by their uuids.
    announced: Vec<String>,
}

impl Node {
    /// The time by the clock of the bucket if there is something to do and
    /// the clock can be trusted, by what was `read` of it the last time and by
    /// the `clock` of this node.
    async fn time_to_act(
        &self,
        read: &mut Option<(Instant, u64)>,
        clock: impl Fn() -> u64,
    ) -> Result<Option<u64>> {
        let last = read.take();
        let Some(now) = self.time_if_needed().await? else { return Ok(None) };
        let at = Instant::now();
        *read = Some((at, now));
        let Some((before, was)) = last else { return Ok(None) };
        if !runs_steadily(was, now, at - before) {
            tracing::warn!("the clock has been set or the machine slept; old data is not deleted yet");
            return Ok(None);
        }
        let clock = clock();
        if !is_right(clock, now) {
            tracing::warn!(clock, bucket = now, "the clock of this node is wrong, so it deletes no old data");
            return Ok(None);
        }
        Ok(Some(now))
    }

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
    /// indexes, and give up those they need not keep any longer if they were
    /// found to be too old the last time already. Deletes those that were given
    /// up some time ago.
    pub async fn age_streams(&self, now: u64) -> Result<()> {
        let begun = Instant::now();
        let mut stuck: BTreeSet<String> = self.delete_expired(now).await?.into_iter().collect();
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let limits = self.limits(Duration::ZERO).await?;
        // Should this end early, they are announced once more.
        let before = std::mem::take(&mut *self.announced.lock());
        let mut announced = HashSet::new();
        for (name, stream) in streams.iter() {
            for row in ROWS {
                // The next pass tries again; the others need not wait.
                match self.age_row(name, stream, row, &limits, &before, (begun, now)).await {
                    Ok(aged) => {
                        stuck.extend(aged.stuck);
                        announced.extend(aged.announced);
                    }
                    Err(error) => {
                        tracing::warn!(stream = name, %error, "could not see to the age of a data stream");
                        stuck.extend(stream.row(row).last().map(|last| last.index.clone()));
                    }
                }
            }
        }
        *self.stuck.lock() = stuck;
        *self.announced.lock() = announced;
        Ok(())
    }

    async fn age_row(
        &self,
        name: &str,
        stream: &Stream,
        row: Row,
        limits: &Limits,
        announced: &HashSet<String>,
        at: (Instant, u64),
    ) -> Result<Aged> {
        let Some(aging) = aging(name, stream, row, limits)? else { return Ok(Aged::default()) };
        let mut aged = self.expire(name, stream, row, &aging, announced, at).await?;
        if let Some(last) = stream.row(row).last()
            && let Err(error) = self.follow(name, stream, row, last, &aging, at.1).await
        {
            // The old ones go all the same.
            let index = &last.index;
            tracing::warn!(stream = name, index, %error, "a data stream cannot go on with a new index");
            aged.stuck.push(index.clone());
        }
        Ok(aged)
    }

    /// Has a row go on with a new index if the last one is old or large enough.
    async fn follow(
        &self,
        name: &str,
        stream: &Stream,
        row: Row,
        last: &Backing,
        aging: &Aging,
        now: u64,
    ) -> Result<()> {
        let manifest = self.metastore.refresh(&last.index).await?;
        if thins_out(lifecycle_of(stream, row), manifest.config.mode()) {
            tracing::warn!(stream = name, "time series are not thinned out: that is not supported yet");
        }
        let is_managed = manifest.uuid == last.uuid && policy_of(&manifest.config).is_none();
        if !is_managed || !judge_at(&aging.conditions()?, &manifest, now).0 {
            return Ok(());
        }
        match self.move_on(name, row, stream).await {
            // Another node has just done it.
            Ok(_) | Err(Error::Conflict(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Takes the indexes out of a stream that it need not keep any longer and
    /// that were `announced` in the pass before, and announces the others.
    /// Which they are is decided in the change of the registry itself, by what
    /// the stream says at that moment.
    async fn expire(
        &self,
        name: &str,
        stream: &Stream,
        row: Row,
        aging: &Aging,
        announced: &HashSet<String>,
        (begun, now): (Instant, u64),
    ) -> Result<Aged> {
        let (mut ended, mut aged) = (HashMap::new(), Aged::default());
        let before = before_last(stream, row);
        for backing in before.iter().filter(|backing| backing.ended_at_ms.is_none()).take(NOTED_AT_ONCE) {
            match self.metastore.last_change(&backing.index).await {
                Ok(at) => drop(ended.insert(backing.uuid.clone(), at)),
                Err(Error::NotFound(_)) => {}
                Err(error) => {
                    let index = &backing.index;
                    tracing::warn!(stream = name, index, %error, "cannot tell how old an index is");
                    aged.stuck.push(index.clone());
                }
            }
        }
        let mut origins = HashMap::new();
        if aging.retention.is_some() {
            for Backing { index, uuid, .. } in before {
                // What is due by that or without it is looked at again below.
                let known = self.metastore.manifest(index, ORIGIN_KNOWN_FOR).await;
                let said = known.and_then(|manifest| origin(&manifest.config)).unwrap_or_default();
                origins.extend(said.map(|at| (uuid.clone(), at)));
            }
        }
        let mut can_go = HashSet::new();
        let silent = HashMap::new();
        let candidates = [&origins, &silent].into_iter().flat_map(|by| due(stream, row, aging, by, now));
        let candidates: HashSet<&str> = candidates.map(|(backing, _)| &*backing.uuid).collect();
        for Backing { index, uuid, .. } in before.iter().filter(|it| candidates.contains(&*it.uuid)) {
            match self.if_it_can_go(index, uuid, now).await {
                Ok(None) | Err(Error::NotFound(_)) => {}
                Ok(Some(said)) => {
                    origins.remove(uuid);
                    origins.extend(said.origin.map(|at| (uuid.clone(), at)));
                    can_go.insert(uuid.clone());
                }
                Err(error) => {
                    tracing::warn!(stream = name, index, %error, "cannot delete an old index");
                    aged.stuck.push(index.clone());
                }
            }
        }
        for (Backing { index, uuid, .. }, since) in due(stream, row, aging, &origins, now) {
            if !can_go.contains(uuid) {
                continue;
            }
            aged.announced.push(uuid.clone());
            if !announced.contains(uuid) {
                let (age, (retention, by)) = (age(since, now), aging.retention.clone().unwrap_or_default());
                tracing::info!(
                    index,
                    stream = name,
                    age,
                    retention,
                    by,
                    "old index of a data stream will be deleted in the next pass"
                );
            }
        }
        can_go.retain(|uuid| announced.contains(uuid));
        if ended.is_empty() && can_go.is_empty() {
            return Ok(aged);
        }
        let seen = Seen { name, id: &stream.id, row, ended, origins, can_go, begun };
        let edit = |streams: &mut Streams, expired: &mut Expired, cluster: &Persistent| {
            seen.give_up(streams, expired, &Limits::of(&cluster.settings), now)
        };
        self.metastore.registry().update_both_by(edit).await?;
        Ok(aged)
    }

    /// What an old index says now, unless it is to stay: because it is to be
    /// managed by something else, still takes documents, or is being read by
    /// something that takes a while. It is an error if somebody has blocked it.
    async fn if_it_can_go(&self, index: &str, uuid: &str, now: u64) -> Result<Option<Said>> {
        let manifest = self.metastore.refresh(index).await?;
        let config = &manifest.config;
        if manifest.uuid != uuid || policy_of(config).is_some() || takes_late_ones(config, now)? {
            return Ok(None);
        }
        manifest.check_unblocked()?;
        if self.is_read(index).await? {
            return Ok(None);
        }
        Ok(Some(Said { origin: origin(config)? }))
    }

    /// Refuses documents for an index that is about to be deleted.
    pub(crate) async fn check_not_given_up(&self, index: &str) -> Result<()> {
        let staleness = self.config.search.manifest_staleness;
        let expired = self.metastore.expired(staleness).await?;
        let Some(expiry) = expired.0.get(index) else { return Ok(()) };
        match self.metastore.manifest(index, staleness).await {
            Ok(manifest) if manifest.uuid == expiry.uuid => {}
            // Another has taken the name already, or is about to.
            Ok(_) | Err(Error::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
        let stream = &expiry.stream;
        let reason = format!(
            "index [{index}] takes no documents any more: data stream [{stream}] has given it up for its age, and \
             it is about to be deleted"
        );
        Err(Problem::new(403, "cluster_block_exception", reason).into())
    }

    /// Has indexes stay that somebody wants to put into a stream again.
    pub(super) async fn reclaim(&self, indexes: &[&Manifest]) -> Result<()> {
        let edit = |expired: &mut Expired| {
            indexes.iter().try_for_each(|index| expired.take_back(&index.config.name, &index.uuid))
        };
        self.metastore.registry().update(edit).await
    }

    /// Forgets that an index was to be deleted, once somebody else has done it.
    pub(crate) async fn forget_given_up(&self, index: &str) {
        let forget = async {
            // Another node may have noted it a moment ago. Then its next pass
            // finds that the index is gone.
            if self.metastore.expired(self.config.search.manifest_staleness).await?.0.contains_key(index) {
                let edit = |expired: &mut Expired| Ok(expired.0.remove(index).is_some());
                self.metastore.registry().update(edit).await?;
            }
            Ok::<_, Error>(())
        };
        if let Err(error) = forget.await {
            tracing::warn!(index, %error, "could not forget that an index is to be deleted");
        }
    }

    /// Deletes the indexes that streams have given up long enough ago, and
    /// returns those that cannot be.
    async fn delete_expired(&self, now: u64) -> Result<Vec<String>> {
        let expired = self.metastore.expired(Duration::ZERO).await?;
        let (mut done, mut stuck) = (HashSet::new(), Vec::new());
        for (index, expiry) in &expired.0 {
            let Expiry { uuid, stream, ended_at_ms, retention, .. } = expiry;
            match self.delete_given_up(index, expiry, now).await {
                Ok(true) => {
                    done.insert(uuid.as_str());
                    let age = age(*ended_at_ms, now);
                    tracing::info!(index, stream, age, retention, "old index of a data stream deleted");
                }
                Ok(false) => {}
                Err(Error::NotFound(_)) => drop(done.insert(uuid.as_str())),
                Err(error) => {
                    tracing::warn!(index, stream, %error, "could not delete an old index of a data stream");
                    stuck.push(index.clone());
                }
            }
        }
        // Nodes that delete at once do not say since when. Then it is now.
        let is_new = |expiry: &Expiry| expiry.given_up_at_ms.is_none();
        if !done.is_empty() || expired.0.values().any(is_new) {
            let edit = |expired: &mut Expired| {
                expired.0.retain(|_, expiry| !done.contains(expiry.uuid.as_str()));
                for expiry in expired.0.values_mut() {
                    expiry.given_up_at_ms.get_or_insert(now);
                }
                Ok(())
            };
            self.metastore.registry().update(edit).await?;
        }
        Ok(stuck)
    }

    /// Deletes an index that its stream has given up, if it is time to and
    /// nobody reads it. Returns whether it has.
    async fn delete_given_up(&self, index: &str, expiry: &Expiry, now: u64) -> Result<bool> {
        // Until then it may be read without a trace by whoever has found it
        // through its stream, like splits that were replaced.
        let grace = self.config.ingest.retired_grace + self.config.search.manifest_staleness;
        let waited = expiry.given_up_at_ms.and_then(|at| now.checked_sub(at));
        if waited.is_none_or(|waited| waited < millis(grace)) {
            return Ok(false);
        }
        let manifest = self.metastore.refresh(index).await?;
        if manifest.uuid != expiry.uuid {
            return Err(Error::NotFound(format!("index [{index}]")));
        }
        manifest.check_unblocked()?;
        // Looked at before as well, so that nothing is sealed for long.
        if self.is_read(index).await? || !self.seal(index, &expiry.uuid).await? || self.is_read(index).await?
        {
            return Ok(false);
        }
        self.delete_exactly(index, Some(&expiry.uuid), WhileCopied::Refuse).await?;
        Ok(true)
    }

    async fn is_read(&self, index: &str) -> Result<bool> {
        let is_held = self.metastore.is_held(index).await?;
        if is_held {
            tracing::info!(index, "old index of a data stream is not deleted yet, as it is being read");
        }
        Ok(is_held)
    }

    /// Lets nobody begin to read an index any more, nor put it back into a
    /// stream, unless somebody has done that already.
    async fn seal(&self, index: &str, uuid: &str) -> Result<bool> {
        let edit = |expired: &mut Expired, streams: &mut Streams| {
            if streams.of(index).is_some_and(|(_, stream)| stream.all().any(|backing| backing.uuid == uuid)) {
                expired.0.remove(index);
                return Ok(false);
            }
            let expiry = expired.0.get_mut(index).filter(|expiry| expiry.uuid == uuid);
            Ok(expiry.map(|expiry| expiry.sealed = true).is_some())
        };
        self.metastore.registry().update_both(edit).await
    }
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use ruskdb_metastore::Lifecycle;
    use serde_json::json;

    use super::*;
    use crate::NodeConfig;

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
        let due_at = |now: u64, origins: &[(&str, u64)]| {
            let origins = origins.iter().map(|(uuid, at)| (uuid.to_string(), *at)).collect();
            let due = due(stream, Row::Data, &aging, &origins, now);
            due.map(|(backing, _)| backing.index.clone()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(due_at(NOW, &[]), "0 2");
        assert_eq!(due_at(NOW + HOUR, &[]), "0 2 3");
        assert_eq!((due_at(0, &[]), due_at(u64::MAX, &[])), (String::new(), "0 2 3 4".into()));
        // What an index says counts instead, but not for one of which nothing
        // else is known, nor for the last one.
        let said = [("0", NOW), ("1", 0), ("2", NOW + HOUR), ("3", 0), ("4", 0), ("5", 0)];
        assert_eq!(due_at(NOW, &said), "3");
    }

    /// Whatever the cluster says. What it says about streams with a lifecycle
    /// is tested where that is read.
    #[test]
    fn a_stream_without_a_lifecycle_is_left_alone() {
        // As they were kept before there were lifecycles.
        let earlier = json!({ "logs": {
            "id": "s",
            "generation": 2,
            "indexes": [{ "index": "a", "uuid": "a" }, { "index": "b", "uuid": "b" }],
        } });
        let mut streams: Streams = serde_json::from_value(earlier).unwrap();
        let given = ["default", "max", "failures_default"];
        let given = given.map(|name| (format!("data_streams.lifecycle.retention.{name}"), "10s".to_string()));
        let limits = Limits::of(&given.into_iter().collect());
        let stream = streams.get("logs").unwrap().clone();
        for row in ROWS {
            assert_eq!(aging("logs", &stream, row, &limits).unwrap(), None);
        }
        // Not even if somebody has found otherwise a moment before.
        let ended = HashMap::from([("a".to_string(), 1)]);
        let can_go = HashSet::from(["a".to_string(), "b".to_string()]);
        for _ in 0..2 {
            let (ended, can_go) = (ended.clone(), can_go.clone());
            let (origins, begun) = (HashMap::new(), Instant::now());
            let seen = Seen { name: "logs", id: "s", row: Row::Data, ended, origins, can_go, begun };
            let mut expired = Expired::default();
            assert!(!seen.give_up(&mut streams, &mut expired, &limits, u64::MAX).unwrap());
            assert_eq!((expired.0.len(), streams.get("logs").unwrap().indexes.len()), (0, 2));
        }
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
            let can_go = (0..6).map(|n| n.to_string()).collect();
            let origins = HashMap::from([("3".to_string(), NOW)]);
            let ended = HashMap::from([("1".to_string(), 7)]);
            let begun = Instant::now();
            let seen = Seen { name: "a", id: "s", row: Row::Data, ended, origins, can_go, begun };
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

    #[tokio::test]
    async fn a_node_whose_clock_is_wrong_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(NodeConfig::in_memory(dir.path())).unwrap();
        let mut read = None;
        assert_eq!(node.time_to_act(&mut read, now_ms).await.unwrap(), None);
        assert!(read.is_none(), "there is nothing to do");
        let create = |all: &mut Streams| all.create("a", streams().get("a").unwrap().clone());
        node.metastore.registry().update(create).await.unwrap();
        assert_eq!(node.time_to_act(&mut read, now_ms).await.unwrap(), None, "the first time");
        for (off, right) in [(0, true), (-50_000, true), (70_000, false), (-HOUR.cast_signed(), false)] {
            let clock = || now_ms().saturating_add_signed(off);
            assert_eq!(node.time_to_act(&mut read, clock).await.unwrap().is_some(), right, "{off}");
        }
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
