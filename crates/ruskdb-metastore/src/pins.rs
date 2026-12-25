//! Keeping an index readable as it was at an earlier version.
//!
//! Manifests of earlier versions stay in the bucket for as long as their
//! index does. What they refer to is removed some time after it was
//! replaced, unless the version is pinned. Pins are empty objects whose
//! names say everything, so looking them up is one listing:
//! `indexes/{index}/pins/{until}-{version}`.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_storage::ObjectInfo;

use crate::{Manifest, Metastore, decode, index_folder, known_name, manifest_key, now_ms};

/// Pins end at multiples of this, and longer ones at multiples of a larger
/// step. Whoever needs the same version for about as long shares a pin.
const STEP_MS: u64 = 5 * 60 * 1000;

/// Clocks of nodes may differ by this much.
const SKEW_MS: u64 = 60 * 1000;

/// Pins of an index at which no more searches may begin to need one. Each
/// can keep a version's splits from being removed.
const MAX_PINS: usize = 500;

const SECRET: &str = "system/secret";

/// When a pin ends that is needed from `now` to `until`. The time is
/// extended by an eighth at most, or a step.
fn end(now: u64, until: u64) -> u64 {
    let eighths = until.saturating_sub(now) / 8 / STEP_MS;
    let step = STEP_MS << eighths.max(1).ilog2();
    until.div_ceil(step).saturating_mul(step)
}

fn prefix(index: &str) -> String {
    format!("indexes/{}/pins", index_folder(index))
}

/// The end and the version a pin's name says.
fn read_name(path: &str) -> Option<(u64, u64)> {
    let (until, version) = path.rsplit('/').next()?.split_once('-')?;
    Some((until.parse().ok()?, version.parse().ok()?))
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

    /// Keeps everything that a version of an index refers to until then at
    /// least, in milliseconds since the epoch. Returns how long exactly.
    ///
    /// Whoever collects garbage at that moment may not have seen the pin.
    /// So whoever reads a version has to pin it before what it refers to can
    /// be old enough to go.
    pub async fn pin(&self, index: &str, version: u64, until_ms: u64) -> Result<u64> {
        known_name(index)?;
        let until = end(now_ms(), until_ms);
        self.storage.put(&format!("{}/{until:020}-{version:020}", prefix(index)), Bytes::new()).await?;
        Ok(until)
    }

    /// The same for something that begins, which is refused if the index has
    /// too many pins already. Those are counted without holding others off,
    /// so there can be a few more.
    pub async fn pin_first(&self, index: &str, version: u64, until_ms: u64) -> Result<u64> {
        known_name(index)?;
        let mut live = 0;
        for (path, until, pinned) in self.pins(index).await? {
            if pinned == version && until >= until_ms {
                return Ok(until);
            }
            match until.saturating_add(SKEW_MS) >= now_ms() {
                true => live += 1,
                false => self.storage.delete(&path).await?,
            }
        }
        if live >= MAX_PINS {
            let reason = format!(
                "index [{index}] is held at {live} earlier versions by scrolls and points in time, and may be at \
                 {MAX_PINS}: close some, or wait until they end"
            );
            return Err(Problem::new(429, "too_many_scroll_contexts_exception", reason).into());
        }
        self.pin(index, version, until_ms).await
    }

    /// The pins of an index: where they are, when they end and for which
    /// version they are.
    async fn pins(&self, index: &str) -> Result<Vec<(String, u64, u64)>> {
        let objects = self.storage.list(&prefix(index), None).await?;
        let named = |object: ObjectInfo| {
            let (until, version) = read_name(&object.path)?;
            Some((object.path, until, version))
        };
        Ok(objects.into_iter().filter_map(named).collect())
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
        let now = now_ms();
        let mut versions = BTreeSet::new();
        let mut ended = Vec::new();
        for (path, until, version) in self.pins(index).await? {
            match until.saturating_add(SKEW_MS) >= now {
                true => _ = versions.insert(version),
                false => ended.push(path),
            }
        }
        let mut kept = HashSet::new();
        for version in versions {
            // Of an index that had the name before, if there is none.
            let Some(manifest) = self.manifest_at(index, uuid, version).await? else { continue };
            for split in &manifest.splits {
                kept.insert(split.id.clone());
                kept.extend(split.lists().cloned());
            }
        }
        if !ended.is_empty() {
            self.storage.delete_all(ended).await?;
        }
        Ok(kept)
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_common::IndexConfig;
    use ruskdb_storage::{Storage, StorageOptions};

    use super::*;

    #[test]
    fn names_of_pins() {
        let path = format!("indexes/a/pins/{:020}-{:020}", 600_000, 7);
        assert_eq!(read_name(&path), Some((600_000, 7)));
        assert_eq!(read_name("indexes/a/pins/other"), None);
    }

    #[test]
    fn long_pins_are_shared_more_widely() {
        let (minute, now) = (60_000, 1_700_000_000_000);
        for (minutes, step) in [(0, 5), (1, 5), (79, 5), (80, 10), (24 * 60, 160)] {
            let ends: BTreeSet<u64> =
                (0..minutes + 1).map(|n| end(now + n * minute, now + (n + minutes) * minute)).collect();
            assert!(ends.iter().all(|end| end % (step * minute) == 0), "{minutes}");
            assert!(ends.first().unwrap() - (now + minutes * minute) < step * minute, "{minutes}");
            // One search that is kept alive for as long again.
            assert!(ends.len() <= 18, "{minutes}: {}", ends.len());
        }
    }

    #[tokio::test]
    async fn an_index_has_a_limited_number_of_pins() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        let config = IndexConfig { name: "a".into(), ..IndexConfig::default() };
        metastore.create_index(config).await.unwrap();
        let now = now_ms();
        for version in 0..MAX_PINS as u64 {
            metastore.pin("a", version, now + 1000).await.unwrap();
        }
        let refused = metastore.pin_first("a", 1000, now + 1000).await.unwrap_err();
        assert!(matches!(refused, Error::Problem(problem) if problem.status == 429));
        // A version that is pinned needs no other, and what goes on may.
        assert_eq!(metastore.pin_first("a", 7, now + 1000).await, metastore.pin("a", 7, now + 1000).await);
        metastore.pin("a", 1000, now + 1000).await.unwrap();
        // Pins that have ended count no more, and go.
        let folder = prefix("a");
        for (path, ..) in metastore.pins("a").await.unwrap() {
            metastore.storage.delete(&path).await.unwrap();
        }
        for version in 0..MAX_PINS {
            let ended = format!("{folder}/{:020}-{version:020}", now - 10 * STEP_MS);
            metastore.storage.put(&ended, Bytes::new()).await.unwrap();
        }
        metastore.pin_first("a", 1000, now + 1000).await.unwrap();
        assert_eq!(metastore.pins("a").await.unwrap().len(), 1);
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
