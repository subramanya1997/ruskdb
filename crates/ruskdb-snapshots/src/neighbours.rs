//! What else is where a repository is to be.
//!
//! A repository deletes only what has a key that it could have written itself,
//! see [`Key`]. All the same it must not share its place with another one, nor
//! with the storage of a cluster: they have folders of the same names, and a
//! catalogue in the place of a registry. The operator says where repositories
//! may be, but whoever makes one says where exactly, and may not know what is
//! there.

use std::time::Duration;

use ruskdb_common::{Error, Result};
use ruskdb_metastore::{Registry, Section};
use ruskdb_storage::Storage;

use crate::Catalogue;
use crate::places::OF_CLUSTER;
use crate::repository::Key;

/// Objects that are looked at in a place where no repository is yet.
const LOOKED_AT: usize = 1000;

/// Indexes that are looked at to tell a cluster.
const INDEXES: usize = 8;

/// Where a repository is, with all places around it that somebody could have
/// their data in.
#[derive(Debug)]
pub struct Place {
    pub(crate) storage: Storage,
    pub(crate) around: Vec<Around>,
}

#[derive(Debug)]
pub(crate) struct Around {
    pub storage: Storage,
    /// The first name on the way from there to the repository.
    pub first: String,
}

impl From<Storage> for Place {
    fn from(storage: Storage) -> Self {
        Self { storage, around: Vec::new() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    Nothing,
    Repository,
    Cluster,
}

/// By its key, what an object belongs to, and where that begins.
fn owner(key: &str) -> Option<(&str, Holds)> {
    let begins = std::iter::once(0).chain(key.match_indices('/').map(|(at, _)| at + 1));
    begins.into_iter().find_map(|from| {
        let own = &key[from..];
        let holds = match own.split('/').collect::<Vec<_>>()[..] {
            ["indexes", _, "manifest", _] | ["system", "secret"] => Holds::Cluster,
            // Of either. That of this place has been looked at.
            ["system", "registry", version] if from > 0 && version.ends_with(".json") => Holds::Cluster,
            _ => match Key::read(own)? {
                Key::Tried(_) => return None,
                _ => Holds::Repository,
            },
        };
        Some((key[..from].trim_end_matches('/'), holds))
    })
}

/// What has its data right here.
async fn holds(storage: &Storage) -> Result<Holds> {
    let sections = Registry::new(storage.clone()).sections(Duration::ZERO).await?;
    if sections.iter().any(|name| name != Catalogue::NAME) || storage.get("system/secret").await?.is_some() {
        return Ok(Holds::Cluster);
    }
    if !sections.is_empty() {
        return Ok(Holds::Repository);
    }
    for index in storage.list_dirs("indexes").await?.iter().take(INDEXES) {
        if storage.list_dirs(&format!("indexes/{index}")).await?.iter().any(|kind| kind == "manifest") {
            return Ok(Holds::Cluster);
        }
    }
    Ok(Holds::Nothing)
}

fn refuse(why: String) -> Result<()> {
    Err(Error::InvalidRequest(why))
}

impl Place {
    /// Refuses a place that somebody else has their data in, or around. A
    /// repository that is there already may be within the data of others: it
    /// was allowed once, and neither touches what the other has.
    pub(crate) async fn check(&self, may_be_within: bool) -> Result<()> {
        match holds(&self.storage).await? {
            Holds::Cluster => return refuse("a cluster keeps its data there".into()),
            Holds::Repository if may_be_within => return Ok(()),
            Holds::Repository => {}
            Holds::Nothing => self.check_new().await?,
        }
        let around = self.around.iter().map(|around| async move { (around, holds(&around.storage).await) });
        for (Around { storage, first }, found) in futures::future::join_all(around).await {
            match found {
                Ok(Holds::Nothing) => {}
                Ok(Holds::Repository) => {
                    return refuse(format!("it is within another repository, which has [{first}] in it"));
                }
                // Beside what a cluster has in a bucket there is room.
                Ok(Holds::Cluster) if storage.bucket().is_none() || OF_CLUSTER.contains(&&**first) => {
                    return refuse(format!("it is within the data of a cluster, which has [{first}] in it"));
                }
                Ok(Holds::Cluster) => {}
                // The credentials may be for the repository alone.
                Err(error) => {
                    tracing::warn!(%error, "cannot tell whether a repository is within the data of somebody else");
                }
            }
        }
        Ok(())
    }

    /// The same for one where nobody has written a catalogue yet. How much is
    /// below nobody knows, so this looks at some of it.
    async fn check_new(&self) -> Result<()> {
        let found = self.storage.sample(LOOKED_AT).await?;
        let found = found.iter().filter_map(|key| owner(key));
        match found.min_by_key(|(at, _)| at.len()) {
            None => Ok(()),
            Some(("", Holds::Repository)) => refuse(
                "there are snapshots, but the catalogue that says which of them are complete is missing \
                 (system/registry)"
                    .into(),
            ),
            Some(("", _)) => refuse("a cluster keeps its data there".into()),
            Some((at, _)) => {
                refuse(format!("another repository, or the data of a cluster, is within it, at [{at}]"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Id;

    #[test]
    fn owners_of_objects() {
        let s = Id::new();
        let record = format!("snapshots/{s}.json");
        for (key, expected) in [
            ("indexes/logs/manifest/1.json", Some(("", Holds::Cluster))),
            ("a/b/system/secret", Some(("a/b", Holds::Cluster))),
            ("indexes/x/indexes/logs/manifest/1.json", Some(("indexes/x", Holds::Cluster))),
            (&*record, Some(("", Holds::Repository))),
            (&*format!("snapshots/{record}"), Some(("snapshots", Holds::Repository))),
            (&*format!("verify/{s}/one"), None),
            ("snapshots/2026/db-dump", None),
            ("system/registry/1.json", None),
            ("a/system/registry/1.json", Some(("a", Holds::Cluster))),
            ("mysystem/secret", None),
            ("", None),
        ] {
            assert_eq!(owner(key), expected, "{key}");
        }
    }
}
