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
use ruskdb_common::Result;

use crate::{Manifest, Metastore, decode, index_folder, known_name, manifest_key, now_ms};

/// Pins end at multiples of this. Whoever needs the same version for about
/// as long shares a pin, which bounds how many there can be.
const STEP_MS: u64 = 5 * 60 * 1000;

/// Clocks of nodes may differ by this much.
const SKEW_MS: u64 = 60 * 1000;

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
        if let Some(manifest) = self.earlier.get(&key) {
            return Ok(Some(manifest).filter(|manifest| manifest.uuid == uuid));
        }
        let Some(bytes) = self.storage.get(&key).await? else { return Ok(None) };
        let manifest = Arc::new(decode(index, &key, &bytes)?);
        if manifest.uuid != uuid || manifest.deleted {
            return Ok(None);
        }
        self.earlier.insert(key, manifest.clone());
        Ok(Some(manifest))
    }

    /// Keeps everything that a version of an index refers to until then at
    /// least, in milliseconds since the epoch. Returns how long exactly.
    pub async fn pin(&self, index: &str, version: u64, until_ms: u64) -> Result<u64> {
        known_name(index)?;
        let until = until_ms.div_ceil(STEP_MS).saturating_mul(STEP_MS);
        let key = format!("{}/{until:020}-{version:020}", prefix(index));
        self.storage.put(&key, Bytes::new()).await?;
        Ok(until)
    }

    /// The ids of the splits and lists that pins keep. Removes pins that
    /// have ended.
    pub async fn pinned(&self, index: &str, uuid: &str) -> Result<HashSet<String>> {
        let now = now_ms();
        let mut versions = BTreeSet::new();
        let mut ended = Vec::new();
        for object in self.storage.list(&prefix(index), None).await? {
            match read_name(&object.path) {
                Some((until, version)) if until.saturating_add(SKEW_MS) >= now => {
                    versions.insert(version);
                }
                Some(_) => ended.push(object.path),
                None => {}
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
    use super::*;

    #[test]
    fn names_of_pins() {
        let path = format!("indexes/a/pins/{:020}-{:020}", 600_000, 7);
        assert_eq!(read_name(&path), Some((600_000, 7)));
        assert_eq!(read_name("indexes/a/pins/other"), None);
    }
}
