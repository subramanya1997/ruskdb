//! A new index with the documents of another.
//!
//! The files are copied, by the bucket itself, and get ids of their own. So
//! the two indexes have nothing in common from then on, and either can be
//! deleted.

use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, IndexConfig, Result};
use ruskdb_storage::Storage;

use crate::{Manifest, Metastore, SplitMeta, VersionsMeta, deletes_key, new_uuid, now_ms, split_key};

const COPIES_AT_ONCE: usize = 16;

/// Files to be copied, by their keys, with their sizes as far as known.
type Copies = Vec<(String, String, u64)>;

fn new_id() -> String {
    ulid::Ulid::new().to_string().to_lowercase()
}

/// The splits as another index has them, and what has to be copied for that.
fn rename(splits: &[SplitMeta], from: &str, to: &str) -> (Vec<SplitMeta>, Copies) {
    let mut copies = Copies::new();
    let mut list = |id: &mut String| {
        let old = std::mem::replace(id, new_id());
        copies.push((deletes_key(from, &old), deletes_key(to, id), 0));
    };
    let mut splits = splits.to_vec();
    for split in &mut splits {
        if let Some(deletes) = &mut split.deletes {
            list(&mut deletes.id);
        }
        if let Some(VersionsMeta::Listed(id)) = &mut split.versions {
            list(id);
        }
    }
    for split in &mut splits {
        let old = std::mem::replace(&mut split.id, new_id());
        copies.push((split_key(from, &old), split_key(to, &split.id), split.size_bytes));
    }
    (splits, copies)
}

async fn copy_all(storage: &Storage, copies: Copies) -> Result<()> {
    let copying =
        copies.into_iter().map(|(from, to, size)| async move { storage.copy(&from, &to, size).await });
    futures::stream::iter(copying).buffer_unordered(COPIES_AT_ONCE).try_collect().await
}

impl Metastore {
    /// Creates an index with the documents `source` has at this version. It
    /// appears with all of them or not at all.
    ///
    /// Copying may take no longer than `within`, which has to be well below
    /// the grace that [`purge`](Self::purge) is called with: until the index
    /// is there, its files look like those of one that has been deleted.
    pub async fn clone_index(
        &self,
        source: &Manifest,
        mut config: IndexConfig,
        within: Duration,
    ) -> Result<Arc<Manifest>> {
        config.validate()?;
        config.created_at_ms = now_ms();
        let name = config.name.clone();
        let reserved = self.reserve(&name).await?;
        let leftovers = self.data_objects(&name).await?;
        let (splits, copies) = rename(&source.splits, &source.config.name, &name);
        let manifest = Manifest {
            version: reserved.version + 1,
            config,
            splits,
            uuid: new_uuid(),
            deleted: false,
            deleted_at_ms: 0,
            next_seq_no: source.next_seq_no,
            ..reserved
        };
        let created = async {
            let copied = tokio::time::timeout(within, copy_all(&self.storage, copies.clone())).await;
            copied.map_err(|_| {
                let limit = within.as_secs();
                Error::Unavailable(format!("index [{name}]: copying took longer than {limit} s"))
            })??;
            self.write(&manifest).await
        };
        let created = created.await;
        let is_there = match &created {
            Ok(written) => Some(*written),
            // It may be the answer that got lost.
            Err(_) => self
                .newest(&name, None)
                .await
                .ok()
                .map(|newest| newest.is_some_and(|newest| newest.uuid == manifest.uuid)),
        };
        match is_there {
            Some(true) => {
                self.clear_away(&name, manifest.version - 1, leftovers);
                let manifest = self.remember(manifest);
                self.names_changed();
                return Ok(manifest);
            }
            Some(false) => {
                self.clear_away(&name, 0, copies.into_iter().map(|(_, to, _)| to).collect());
            }
            // Left to the sweep.
            None => {}
        }
        created.and_then(|_| Err(Error::AlreadyExists(format!("index [{name}]"))))
    }

    /// Records a name as that of an index just deleted, whether or not there
    /// ever was one. Files put under it are safe for as long as the grace of
    /// [`purge`](Self::purge) lasts, and are removed if nothing comes of it.
    async fn reserve(&self, name: &str) -> Result<Manifest> {
        let exists = || Error::AlreadyExists(format!("index [{name}]"));
        let version = match self.newest(name, None).await? {
            Some(manifest) if !manifest.deleted => return Err(exists()),
            Some(tombstone) => tombstone.version + 1,
            None => 1,
        };
        let reserved = Manifest::of_deleted(name, version);
        if self.write(&reserved).await? { Ok(reserved) } else { Err(exists()) }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use ruskdb_storage::StorageOptions;

    use super::*;
    use crate::DeletesMeta;

    fn config(name: &str) -> IndexConfig {
        IndexConfig { name: name.into(), ..IndexConfig::default() }
    }

    const SOON: Duration = Duration::from_secs(60);

    /// An index with one split and two lists.
    async fn source(metastore: &Metastore) -> Arc<Manifest> {
        metastore.create_index(IndexConfig { format: 1, ..config("a") }).await.unwrap();
        metastore.storage.put(&split_key("a", "s"), Bytes::from_static(b"split")).await.unwrap();
        let deletes = metastore.write_deletes("a", 1, Bytes::from_static(b"deletes")).await.unwrap();
        let versions = metastore.write_list("a", Bytes::from_static(b"versions")).await.unwrap();
        let split = SplitMeta {
            id: "s".into(),
            num_docs: 1,
            size_bytes: 5,
            footer_offset: 0,
            time_range: None,
            multi_valued_fields: None,
            created_at_ms: 7,
            deletes: Some(deletes),
            first_seq_no: 3,
            versions: Some(VersionsMeta::Listed(versions)),
            vectors: Default::default(),
            crc32: Some(5),
            suggested_bytes: Default::default(),
        };
        let add = |manifest: &mut Manifest| {
            manifest.splits.push(split.clone());
            manifest.next_seq_no = 9;
            Ok(())
        };
        metastore.commit("a", add).await.unwrap()
    }

    async fn files(metastore: &Metastore, index: &str) -> usize {
        metastore.data_objects(index).await.unwrap().len()
    }

    #[tokio::test]
    async fn nothing_is_shared() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        let a = source(&metastore).await;
        let b = metastore.clone_index(&a, IndexConfig { format: 1, ..config("b") }, SOON).await.unwrap();
        assert_eq!((b.next_seq_no, b.config.format, b.deleted), (9, 1, false));
        assert_ne!(a.uuid, b.uuid);
        assert_eq!((a.uuid.len(), b.uuid.len()), (22, 22));
        metastore.delete_index("a").await.unwrap();
        let split = &b.splits[0];
        assert_eq!(split.crc32, Some(5));
        assert_eq!(metastore.storage.get(&split_key("b", &split.id)).await.unwrap().unwrap(), "split");
        let DeletesMeta { id, .. } = split.deletes.clone().unwrap();
        assert_eq!(metastore.storage.get(&deletes_key("b", &id)).await.unwrap().unwrap(), "deletes");
        assert_eq!(files(&metastore, "b").await, 3);
        assert!(!b.refers_to("s"));
        assert_eq!(metastore.list_indexes().await.unwrap(), ["b"]);
    }

    #[tokio::test]
    async fn a_copy_that_fails_leaves_no_index() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        let a = source(&metastore).await;
        let taken = metastore.clone_index(&a, config("a"), SOON).await;
        assert!(matches!(taken, Err(Error::AlreadyExists(_))));
        let late = metastore.clone_index(&a, config("b"), Duration::ZERO).await;
        assert!(late.is_ok() || matches!(late, Err(Error::Unavailable(_))));
        metastore.storage.delete(&split_key("a", "s")).await.unwrap();
        assert!(metastore.clone_index(&a, config("c"), SOON).await.is_err());
        assert_eq!(files(&metastore, "a").await, 2);
        assert!(!metastore.list_indexes().await.unwrap().contains(&"c".to_string()));
        for _ in 0..100 {
            if files(&metastore, "c").await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(files(&metastore, "c").await, 0);
        metastore.create_index(config("c")).await.unwrap();
    }

    #[tokio::test]
    async fn files_on_their_way_are_not_swept() {
        let metastore = Metastore::new(Storage::from_uri("memory://", StorageOptions::default()).unwrap());
        let reserved = metastore.reserve("b").await.unwrap();
        metastore.storage.put(&split_key("b", "s"), Bytes::from_static(b"split")).await.unwrap();
        assert_eq!(metastore.purge("b", SOON).await.unwrap(), 0);
        // Whoever reserves the name after that has it.
        let later = metastore.reserve("b").await.unwrap();
        assert_eq!(later.version, reserved.version + 1);
        // Nothing came of it.
        assert_eq!(metastore.purge("b", Duration::ZERO).await.unwrap(), 2);
        assert_eq!(files(&metastore, "b").await, 0);
    }
}
