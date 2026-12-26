//! Keeping an index readable as it was at an earlier version.
//!
//! Manifests of earlier versions stay in the bucket for as long as their
//! index does. What they refer to is removed some time after it was
//! replaced, unless the version is pinned. Pins are empty objects whose
//! names say everything, so looking them up is one listing:
//! `indexes/{index}/pins/{until}-{version}-{holder}`. Each belongs to one
//! holder, who removes it once it is not needed any more. One that nobody
//! removes ends by itself.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_storage::ObjectInfo;

use crate::{Manifest, Metastore, decode, index_folder, known_name, manifest_key, now_ms};

/// Pins end at multiples of this, and longer ones at multiples of a larger
/// step, so that whoever holds on to something for longer all the time does
/// not need a new one each time.
const STEP_MS: u64 = 5 * 60 * 1000;

/// Clocks of nodes may differ by this much, and from that of the bucket.
pub const SKEW_MS: u64 = 60 * 1000;

/// Earlier versions an index may be held at for searches that go on. Each
/// can keep splits from being removed.
const MAX_HELD: usize = 500;

const SECRET: &str = "system/secret";

/// When a pin should end that is needed from `now` to `until`. The time is
/// extended by an eighth at most, or a step.
pub fn end_of_pin(now: u64, until: u64) -> u64 {
    let eighths = until.saturating_sub(now) / 8 / STEP_MS;
    let step = STEP_MS << eighths.max(1).ilog2();
    until.div_ceil(step).saturating_mul(step)
}

/// How the holders of pins begin that copy an index for a snapshot.
const SNAPSHOT: &str = "snapshot";

/// Who holds the pins of a snapshot. An index with such a pin cannot be
/// deleted.
pub fn holder_for_snapshot(id: &str) -> String {
    format!("{SNAPSHOT}{id}")
}

fn prefix(index: &str) -> String {
    format!("indexes/{}/pins", index_folder(index))
}

/// What keeps a version of an index from being removed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pin<'a> {
    pub version: u64,
    /// In milliseconds since the epoch.
    pub until: u64,
    /// Tells it from the pins of others: letters and digits.
    pub holder: &'a str,
}

impl Pin<'_> {
    fn path(&self, index: &str) -> String {
        format!("{}/{:020}-{:020}-{}", prefix(index), self.until, self.version, self.holder)
    }
}

/// A pin that was found.
struct Found {
    path: String,
    until: u64,
    version: u64,
}

impl Found {
    fn read(object: ObjectInfo) -> Option<Self> {
        Self::parse(object.path)
    }

    fn parse(path: String) -> Option<Self> {
        let mut parts = path.rsplit('/').next()?.splitn(3, '-');
        let (until, version) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        Some(Self { path, until, version })
    }

    /// The id of the snapshot that it is held for.
    fn snapshot(&self) -> Option<&str> {
        self.path.rsplit('-').next()?.strip_prefix(SNAPSHOT)
    }

    fn has_ended(&self, now: u64) -> bool {
        self.until.saturating_add(SKEW_MS) < now
    }
}

fn pins_among<'a>(index: &str, files: impl Iterator<Item = &'a str>) -> Vec<Found> {
    let folder = format!("{}/", prefix(index));
    files.filter(|path| path.starts_with(&folder)).map(String::from).filter_map(Found::parse).collect()
}

impl Metastore {
    /// An index at an earlier version, if there is such a version of the
    /// index with this uuid.
    pub async fn manifest_at(&self, index: &str, uuid: &str, version: u64) -> Result<Option<Arc<Manifest>>> {
        known_name(index)?;
        let key = manifest_key(index, version);
        if let Some((_, manifest)) = self.earlier.get(&key) {
            return Ok(Some(manifest).filter(|manifest| manifest.uuid == uuid));
        }
        let Some(bytes) = self.storage.get(&key).await? else { return Ok(None) };
        let manifest = Arc::new(decode(index, &key, &bytes)?);
        if manifest.uuid != uuid || manifest.deleted {
            return Ok(None);
        }
        let weight = u32::try_from(2 * bytes.len()).unwrap_or(u32::MAX);
        self.earlier.insert(key, (weight, manifest.clone()));
        Ok(Some(manifest))
    }

    /// Keeps everything that a version of an index refers to until the pin
    /// ends at least.
    ///
    /// Whoever collects garbage at that moment may not have seen the pin.
    /// So whoever reads a version has to pin it before what it refers to can
    /// be old enough to go.
    pub async fn pin(&self, index: &str, pin: &Pin<'_>) -> Result<()> {
        known_name(index)?;
        self.storage.put(&pin.path(index), Bytes::new()).await
    }

    /// The same for something that begins, which is refused if the index is
    /// held at too many versions already. Those are counted without holding
    /// others off, so there can be a few more.
    pub async fn pin_first(&self, index: &str, pin: &Pin<'_>) -> Result<()> {
        // At once, as each takes a round trip.
        let ((), found) = tokio::try_join!(self.pin(index, pin), self.pins(index))?;
        let (ended, live) = self.sort_out(found, now_ms()).await?;
        self.remove(ended).await?;
        let mut held: BTreeSet<u64> = live.iter().map(|pin| pin.version).collect();
        held.remove(&pin.version);
        if held.len() < MAX_HELD {
            return Ok(());
        }
        self.unpin(index, pin).await?;
        let reason = format!(
            "index [{index}] is held at {} earlier versions by scrolls and points in time, and may be at \
             {MAX_HELD}: close some, or wait until they end",
            held.len()
        );
        Err(Problem::new(429, "too_many_scroll_contexts_exception", reason).into())
    }

    /// Removes a pin, if it is there.
    pub async fn unpin(&self, index: &str, pin: &Pin<'_>) -> Result<()> {
        known_name(index)?;
        self.storage.delete(&pin.path(index)).await
    }

    /// Whether somebody holds on to an index, at whatever version.
    pub async fn is_held(&self, index: &str) -> Result<bool> {
        known_name(index)?;
        let (_, live) = self.sort_out(self.pins(index).await?, now_ms()).await?;
        Ok(!live.is_empty())
    }

    /// Refuses to delete an index that a snapshot is made of, to go by its files.
    pub(crate) async fn check_files_not_copied(&self, index: &str, files: &BTreeSet<String>) -> Result<()> {
        self.check_no_snapshot(index, pins_among(index, files.iter().map(String::as_str))).await
    }

    /// The same as [`is_copied`](Self::is_copied), to go by its files.
    pub(crate) async fn are_copied(
        &self,
        index: &str,
        until: u64,
        files: impl Iterator<Item = &str>,
    ) -> Result<bool> {
        self.has_snapshot(pins_among(index, files), until).await
    }

    /// The pins that snapshots hold.
    async fn of_snapshots(&self, mut pins: Vec<Found>) -> Result<Vec<Found>> {
        pins.retain(|pin| pin.snapshot().is_some());
        Ok(self.sort_out(pins, now_ms()).await?.1)
    }

    /// The ids of the snapshots that an index is held for. Somebody who was
    /// making one may have stopped without letting go of it.
    pub async fn copied_for(&self, index: &str) -> Result<BTreeSet<String>> {
        known_name(index)?;
        let live = self.of_snapshots(self.pins(index).await?).await?;
        Ok(live.iter().filter_map(Found::snapshot).map(String::from).collect())
    }

    /// Lets go of an index for a snapshot that nobody is making any more.
    pub async fn unpin_snapshot(&self, index: &str, id: &str) -> Result<()> {
        known_name(index)?;
        let mut pins = self.pins(index).await?;
        pins.retain(|pin| pin.snapshot() == Some(id));
        self.remove(pins).await
    }

    /// Whether a snapshot is being made of an index that had this name up to
    /// a version.
    pub(crate) async fn is_copied(&self, index: &str, until: u64) -> Result<bool> {
        self.has_snapshot(self.pins(index).await?, until).await
    }

    async fn has_snapshot(&self, mut pins: Vec<Found>, until: u64) -> Result<bool> {
        pins.retain(|pin| pin.version <= until);
        Ok(!self.of_snapshots(pins).await?.is_empty())
    }

    async fn check_no_snapshot(&self, index: &str, pins: Vec<Found>) -> Result<()> {
        if self.of_snapshots(pins).await?.is_empty() {
            return Ok(());
        }
        let reason = format!(
            "cannot delete index [{index}] while a snapshot of it is being made: try again once that is done, or \
             delete the snapshot"
        );
        Err(Problem::new(400, "snapshot_in_progress_exception", reason).into())
    }

    /// Those that have ended and those that have not, at the time `now` by
    /// the clock of this node. If that finds some that have ended the bucket
    /// is asked for the time as well: a clock that is ahead must not take away
    /// what others hold on to.
    async fn sort_out(&self, pins: Vec<Found>, now: u64) -> Result<(Vec<Found>, Vec<Found>)> {
        let now = match pins.iter().any(|pin| pin.has_ended(now)) {
            true => now.min(self.bucket_time().await?),
            false => now,
        };
        Ok(pins.into_iter().partition(|pin| pin.has_ended(now)))
    }

    /// Refuses if a snapshot is being made of one of these indexes. One can
    /// begin right after that; deleting an index looks again.
    pub async fn check_not_copied(&self, indexes: &[String]) -> Result<()> {
        for index in indexes {
            known_name(index)?;
            self.check_no_snapshot(index, self.pins(index).await?).await?;
        }
        Ok(())
    }

    async fn pins(&self, index: &str) -> Result<Vec<Found>> {
        let objects = self.storage.list(&prefix(index), None).await?;
        Ok(objects.into_iter().filter_map(Found::read).collect())
    }

    async fn remove(&self, pins: Vec<Found>) -> Result<()> {
        match pins.is_empty() {
            true => Ok(()),
            false => self.storage.delete_all(pins.into_iter().map(|pin| pin.path).collect()).await,
        }
    }

    /// Removes the pins of an index that have ended.
    pub async fn remove_ended_pins(&self, index: &str) -> Result<()> {
        let (ended, _) = self.sort_out(self.pins(index).await?, now_ms()).await?;
        self.remove(ended).await
    }

    /// Something that all nodes of the cluster know and nobody else, for
    /// signing what clients are to bring back as it was.
    pub async fn secret(&self) -> Result<[u8; 32]> {
        let read = || async {
            let known = self.storage.get(SECRET).await?;
            Ok::<_, Error>(known.and_then(|secret| <[u8; 32]>::try_from(&secret[..]).ok()))
        };
        let find = || async {
            if let Some(secret) = read().await? {
                return Ok(secret);
            }
            // Whichever node is first decides.
            let secret: [u8; 32] = rand::random();
            match self.storage.put_if_absent(SECRET, Bytes::copy_from_slice(&secret)).await? {
                true => Ok(secret),
                false => read().await?.ok_or_else(|| Error::internal(format!("[{SECRET}] is damaged"))),
            }
        };
        self.secret.get_or_try_init(find).await.copied()
    }

    /// The ids of the splits and lists that pins keep. Removes pins that
    /// have ended.
    pub async fn pinned(&self, index: &str, uuid: &str) -> Result<HashSet<String>> {
        let mut kept = HashSet::new();
        for manifest in self.held(index, uuid).await? {
            for split in &manifest.splits {
                kept.insert(split.id.clone());
                kept.extend(split.lists().cloned());
            }
        }
        Ok(kept)
    }

    /// The versions of an index that pins keep. Removes pins that have ended.
    pub(crate) async fn held(&self, index: &str, uuid: &str) -> Result<Vec<Arc<Manifest>>> {
        let (ended, live) = self.sort_out(self.pins(index).await?, now_ms()).await?;
        let versions: BTreeSet<u64> = live.iter().map(|pin| pin.version).collect();
        let mut held = Vec::new();
        for version in versions {
            // None if it was of an index that had the name before.
            held.extend(self.manifest_at(index, uuid, version).await?);
        }
        self.remove(ended).await?;
        Ok(held)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ruskdb_common::IndexConfig;
    use ruskdb_storage::{Storage, StorageOptions};

    use super::*;
    use crate::{WhileCopied, split_key};

    #[test]
    fn names_of_pins() {
        let read = |path: String| {
            Found::read(ObjectInfo { path, size: 0, modified_at_ms: 0, tag: None })
                .map(|found| (found.until, found.version))
        };
        let pin = Pin { version: 7, until: 600_000, holder: "0a" };
        assert_eq!(pin.path("a"), format!("indexes/a/pins/{:020}-{:020}-0a", 600_000, 7));
        assert_eq!(read(pin.path("a")), Some((600_000, 7)));
        assert_eq!(read("indexes/a/pins/other".into()), None);
    }

    #[test]
    fn what_is_held_for_longer_all_the_time_needs_few_pins() {
        let (minute, now) = (60_000, 1_700_000_000_000);
        for (minutes, step) in [(0, 5), (1, 5), (79, 5), (80, 10), (24 * 60, 160)] {
            let ends: BTreeSet<u64> = (0..minutes + 1)
                .map(|n| end_of_pin(now + n * minute, now + (n + minutes) * minute))
                .collect();
            assert!(ends.iter().all(|end| end % (step * minute) == 0), "{minutes}");
            assert!(ends.first().unwrap() - (now + minutes * minute) < step * minute, "{minutes}");
            // One search that is kept alive for as long again.
            assert!(ends.len() <= 18, "{minutes}: {}", ends.len());
        }
    }

    #[tokio::test]
    async fn an_index_is_held_at_a_limited_number_of_versions() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        let config = IndexConfig { name: "a".into(), ..IndexConfig::default() };
        metastore.create_index(config).await.unwrap();
        let until = now_ms() + 1000;
        let pin = |version, holder| Pin { version, until, holder };
        for version in 0..MAX_HELD as u64 {
            metastore.pin("a", &pin(version, "x")).await.unwrap();
        }
        let refused = metastore.pin_first("a", &pin(1000, "y")).await.unwrap_err();
        assert!(matches!(refused, Error::Problem(problem) if problem.status == 429));
        assert_eq!(metastore.pins("a").await.unwrap().len(), MAX_HELD);
        // Any number may hold on to one of them, and what goes on may too.
        for holder in ["y", "z"] {
            metastore.pin_first("a", &pin(7, holder)).await.unwrap();
        }
        metastore.pin("a", &pin(1000, "y")).await.unwrap();
        assert_eq!(metastore.pins("a").await.unwrap().len(), MAX_HELD + 3);
        // Whoever lets go makes room.
        metastore.unpin("a", &pin(1000, "y")).await.unwrap();
        metastore.unpin("a", &pin(3, "x")).await.unwrap();
        metastore.pin_first("a", &pin(1001, "y")).await.unwrap();
        // The others are still held by somebody.
        metastore.unpin("a", &pin(7, "x")).await.unwrap();
        assert!(metastore.pin_first("a", &pin(1002, "y")).await.is_err());
    }

    #[tokio::test]
    async fn pins_that_have_ended_count_no_more() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        let config = IndexConfig { name: "a".into(), ..IndexConfig::default() };
        metastore.create_index(config).await.unwrap();
        let now = now_ms();
        let end_some = || async {
            for version in 0..MAX_HELD as u64 {
                let ended = Pin { version, until: now - 10 * STEP_MS, holder: "x" };
                metastore.pin("a", &ended).await.unwrap();
            }
        };
        end_some().await;
        assert!(!metastore.is_held("a").await.unwrap());
        metastore.pin_first("a", &Pin { version: 1000, until: now + 1000, holder: "y" }).await.unwrap();
        assert_eq!(metastore.pins("a").await.unwrap().len(), 1);
        assert!(metastore.is_held("a").await.unwrap());
        end_some().await;
        metastore.remove_ended_pins("a").await.unwrap();
        assert_eq!(metastore.pins("a").await.unwrap().len(), 1);
    }

    /// Neither that of a node which is ahead nor one that is behind.
    #[tokio::test]
    async fn a_wrong_clock_ends_no_pin() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        let (now, hour) = (now_ms(), 3_600_000);
        for (version, until) in [(1, now - hour), (2, now + hour)] {
            metastore.pin("a", &Pin { version, until, holder: "x" }).await.unwrap();
        }
        for (clock, ended) in [(now, 1), (now + 2 * hour, 1), (now - 2 * hour, 0)] {
            let pins = metastore.pins("a").await.unwrap();
            let (gone, live) = metastore.sort_out(pins, clock).await.unwrap();
            assert_eq!((gone.len(), live.len()), (ended, 2 - ended));
            assert!(live.iter().any(|pin| pin.version == 2));
        }
    }

    #[tokio::test]
    async fn what_a_snapshot_is_made_of_cannot_be_deleted() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        for name in ["a", "b"] {
            let config = IndexConfig { name: name.into(), ..IndexConfig::default() };
            metastore.create_index(config).await.unwrap();
        }
        let holder = holder_for_snapshot("0z");
        let pin = Pin { version: 1, until: now_ms() + 1000, holder: &holder };
        metastore.pin("a", &pin).await.unwrap();
        // A search that goes on does not keep an index.
        metastore.pin("b", &Pin { holder: "0z", ..pin }).await.unwrap();
        let refused = metastore.delete_index("a").await.unwrap_err();
        assert!(
            matches!(refused, Error::Problem(problem) if problem.kind == "snapshot_in_progress_exception")
        );
        assert!(metastore.check_not_copied(&["b".into(), "a".into()]).await.is_err());
        metastore.delete_index("b").await.unwrap();
        metastore.unpin("a", &pin).await.unwrap();
        let ended = Pin { until: now_ms() - 10 * STEP_MS, ..pin };
        metastore.pin("a", &ended).await.unwrap();
        metastore.check_not_copied(&["a".into()]).await.unwrap();
        metastore.delete_index("a").await.unwrap();
    }

    /// Whoever cannot go back any more deletes it all the same. Those who copy
    /// it do not notice.
    #[tokio::test]
    async fn what_a_snapshot_is_made_of_is_gone_before_its_files() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let metastore = Metastore::new(storage.clone());
        let config = IndexConfig { name: "a".into(), ..IndexConfig::default() };
        metastore.create_index(config).await.unwrap();
        let split = split_key("a", "s1");
        storage.put(&split, Bytes::from_static(b"split")).await.unwrap();
        let holder = holder_for_snapshot("0z");
        let pin = Pin { version: 1, until: now_ms() + 1000, holder: &holder };
        metastore.pin("a", &pin).await.unwrap();
        metastore.delete_exactly("a", None, WhileCopied::GoOn).await.unwrap();
        assert!(matches!(metastore.refresh("a").await, Err(Error::NotFound(_))));
        assert_eq!(metastore.purge("a", Duration::ZERO).await.unwrap(), 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(storage.get(&split).await.unwrap().is_some());
        metastore.unpin("a", &pin).await.unwrap();
        metastore.purge("a", Duration::ZERO).await.unwrap();
        assert!(storage.get(&split).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn nodes_share_a_secret() {
        let storage = Storage::from_uri("memory://", StorageOptions::default()).unwrap();
        let nodes: Vec<_> = (0..4).map(|_| Metastore::new(storage.clone())).collect();
        let secrets = futures::future::join_all(nodes.iter().map(Metastore::secret)).await;
        assert!(secrets.iter().all(|secret| secret.is_ok() && *secret == secrets[0]));
        assert_ne!(
            Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap()).secret().await,
            secrets[0]
        );
    }
}
