//! Makes a new split part of an index.
//!
//! A document replaces the one that had its `_id`, so publishing a split and
//! deleting what it replaces have to be one step, and what it replaces can
//! only be known against the manifest being replaced. The manifest is
//! written only if nobody else has written that version, so this looks the
//! ids up, tries, and on losing the race looks again at whatever is new.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::{
    DeletesMeta, MAX_COMMIT_ATTEMPTS, Manifest, Metastore, RetiredSplit, SplitMeta, deletes_key, now_ms,
    outrun, split_key,
};
use ruskdb_split::DeletedDocs;
use ruskdb_storage::Storage;

use crate::ids::{Found, SplitLookup};

/// Splits looked into, and lists of deleted documents written, at once.
const REQUESTS_AT_ONCE: usize = 8;

/// How old the manifest first tried may be. Trying an old one is safe, as it
/// loses the race; asking for a new one every time costs a request.
const KNOWN_FOR: Duration = Duration::from_secs(60);

/// The error for documents prepared for an index that has been deleted, or
/// replaced by another of the same name, in the meantime.
pub(crate) fn recreated(index: &str) -> Error {
    Error::Unavailable(format!(
        "index [{index}] was deleted or recreated while the documents were on their way"
    ))
}

/// Why a split did not become part of the index.
#[derive(Debug)]
pub(crate) struct Failed {
    pub error: Error,
    /// The bucket did not say whether it took the manifest, so the split may
    /// be part of the index after all and its objects have to stay.
    pub uncertain: bool,
}

/// The ids a split was written with, other than generated ones.
#[derive(Default)]
pub(crate) struct WrittenIds {
    /// Sorted.
    pub ids: Arc<Vec<String>>,
    /// Those that may only be created: if one exists, the new document is
    /// dropped instead of the old one.
    pub create_only: HashSet<String>,
}

pub(crate) struct Publisher<'a> {
    pub index: &'a str,
    /// The index the split was built for. A later one of the same name has
    /// another mapping and must not get it.
    pub uuid: &'a str,
    pub storage: &'a Storage,
    pub metastore: &'a Metastore,
    pub lookup: &'a SplitLookup,
}

impl Publisher<'_> {
    /// Publishes `split`, already uploaded, and returns which of its ids
    /// existed before. `found` is what is already known about where they
    /// are.
    pub async fn publish(
        &self,
        split: &SplitMeta,
        written: &WrittenIds,
        found: HashMap<String, Found>,
    ) -> Result<HashSet<String>, Failed> {
        let (mut uploaded, mut uncertain) = (Vec::new(), false);
        let result = self.try_publish(split, written, found, &mut uploaded, &mut uncertain).await;
        let manifest = result.as_ref().ok().map(|(manifest, _)| &**manifest);
        self.discard_unused(&uploaded, manifest, uncertain).await;
        result.map(|(_, existed)| existed).map_err(|error| Failed { error, uncertain })
    }

    async fn try_publish(
        &self,
        split: &SplitMeta,
        written: &WrittenIds,
        mut found: HashMap<String, Found>,
        uploaded: &mut Vec<DeletesMeta>,
        uncertain: &mut bool,
    ) -> Result<(Arc<Manifest>, HashSet<String>)> {
        // Lists by the state of the split they were made from, so that an
        // unrelated commit in between does not mean writing them again.
        let mut lists: HashMap<String, DeletesMeta> = HashMap::new();
        let mut existed = HashSet::new();
        let mut base = self.metastore.manifest(self.index, KNOWN_FOR).await?;
        'attempts: for attempt in 0..MAX_COMMIT_ATTEMPTS {
            if attempt > 0 {
                base = self.look_again(uncertain).await?;
            }
            if base.uuid != self.uuid {
                // Whatever went through went with the index it was for.
                *uncertain = false;
                return Err(recreated(self.index));
            }
            // A write can go through and still be reported as lost, when the
            // reply is and the request is repeated.
            if attempt > 0 && base.refers_to(&split.id) {
                return Ok((base, existed));
            }
            *uncertain = false;
            self.look_up(&base, &written.ids, &mut found).await?;
            existed.clear();
            let mut next = (*base).clone();
            let mut changed = Vec::new();
            for current in &base.splits {
                let Some(found) = found.get(&current.id).filter(|found| !found.is_empty()) else { continue };
                let before = match self.lookup.deleted(self.index, current).await {
                    Ok(before) => before,
                    // Replaced by a longer list, or gone with its index, and
                    // removed since. Start from what there is now.
                    Err(_) if self.is_outdated(&base).await? => continue 'attempts,
                    Err(e) => return Err(e),
                };
                let mut after = (*before).clone();
                for (id, docs) in found {
                    let mut live =
                        docs.iter().filter(|(segment, doc)| !before.contains(segment, *doc)).peekable();
                    if live.peek().is_none() {
                        continue;
                    }
                    existed.insert(id.clone());
                    if !written.create_only.contains(id) {
                        live.for_each(|(segment, doc)| {
                            after.insert(segment, *doc);
                        });
                    }
                }
                if after.len() == before.len() {
                    continue;
                }
                changed.push((current, after));
            }
            let mut writing = Vec::new();
            for (split, deleted) in changed.iter_mut() {
                if lists.get(&split.view()).is_none_or(|list| list.count != deleted.len()) {
                    let (view, deleted) = (split.view(), std::mem::take(deleted));
                    writing.push(async move { (view, self.upload(deleted).await) });
                }
            }
            let mut writing = futures::stream::iter(writing).buffer_unordered(REQUESTS_AT_ONCE);
            let mut failed = None;
            while let Some((view, list)) = writing.next().await {
                match list {
                    Ok(list) => {
                        uploaded.push(list.clone());
                        lists.insert(view, list);
                    }
                    Err(e) => failed = Some(e),
                }
            }
            if let Some(error) = failed {
                return Err(error);
            }
            for (current, _) in &changed {
                if let Some(list) = lists.get(&current.view()) {
                    set_deletes(&mut next, &current.id, list.clone());
                }
            }
            let mut own = split.clone();
            let refused: Vec<String> = written
                .ids
                .iter()
                .filter(|id| written.create_only.contains(*id) && existed.contains(*id))
                .cloned()
                .collect();
            if !refused.is_empty() {
                let mut dropped = DeletedDocs::default();
                for (segment, doc) in
                    self.lookup.find(self.index, split, Arc::new(refused)).await?.into_values().flatten()
                {
                    dropped.insert(&segment, doc);
                }
                own.num_docs -= dropped.len();
                if own.num_docs > 0 {
                    let list = self.upload(dropped).await?;
                    uploaded.push(list.clone());
                    own.deletes = Some(list);
                }
            }
            if own.num_docs > 0 {
                next.splits.push(own);
            } else {
                // Every document was refused. Listing the split as retired
                // gets its object removed.
                next.retired.push(RetiredSplit { id: split.id.clone(), retired_at_ms: now_ms() });
            }
            *uncertain = true;
            if let Some(committed) = self.metastore.try_commit(&base, next).await? {
                return Ok((committed, existed));
            }
        }
        Err(outrun(self.index))
    }

    /// Puts `output`, made by merging `inputs`, in their place. `before` is
    /// what was deleted of each input when it was read; whatever has been
    /// deleted since is deleted from the output too. An
    /// [`Error::Conflict`] means that an input is no longer live.
    pub async fn replace(
        &self,
        inputs: &[SplitMeta],
        before: &[Arc<DeletedDocs>],
        output: &SplitMeta,
    ) -> Result<(), Failed> {
        let (mut uploaded, mut uncertain) = (Vec::new(), false);
        let result = self.try_replace(inputs, before, output, &mut uploaded, &mut uncertain).await;
        self.discard_unused(&uploaded, result.as_deref().ok(), uncertain).await;
        result.map(|_| ()).map_err(|error| Failed { error, uncertain })
    }

    async fn try_replace(
        &self,
        inputs: &[SplitMeta],
        before: &[Arc<DeletedDocs>],
        output: &SplitMeta,
        uploaded: &mut Vec<DeletesMeta>,
        uncertain: &mut bool,
    ) -> Result<Arc<Manifest>> {
        let mut base = self.metastore.manifest(self.index, KNOWN_FOR).await?;
        'attempts: for attempt in 0..MAX_COMMIT_ATTEMPTS {
            if attempt > 0 {
                base = self.look_again(uncertain).await?;
                // As in `try_publish`: it went through after all.
                if base.refers_to(&output.id) {
                    return Ok(base);
                }
                *uncertain = false;
            }
            // Another compactor may have taken some inputs already, or every
            // document of one has been replaced. Either way what was merged
            // is no longer what the index holds, so give up.
            let current: Option<Vec<&SplitMeta>> =
                inputs.iter().map(|i| base.splits.iter().find(|s| s.id == i.id)).collect();
            let Some(current) = current else {
                return Err(Error::Conflict("merge inputs are no longer live".into()));
            };
            let mut output = output.clone();
            let (mut ids, mut deleted) = (Vec::new(), 0);
            for ((now, then), before) in current.iter().zip(inputs).zip(before) {
                if now.view() != then.view() {
                    let since = match self.lookup.deleted(self.index, now).await {
                        Ok(now) => now.minus(before),
                        Err(_) if self.is_outdated(&base).await? => continue 'attempts,
                        Err(e) => return Err(e),
                    };
                    deleted += since.len();
                    ids.extend(self.lookup.ids_of(self.index, then, since).await?);
                }
            }
            if !ids.is_empty() {
                ids.sort_unstable();
                ids.dedup();
                let mut dropped = DeletedDocs::default();
                let found = self.lookup.find(self.index, &output, Arc::new(ids)).await?;
                for (segment, doc) in found.into_values().flatten() {
                    dropped.insert(&segment, doc);
                }
                // A replacement deletes every document of its id, so there
                // must be as many here as were deleted from the inputs.
                if dropped.len() != deleted {
                    return Err(Error::Internal(format!(
                        "{deleted} documents were replaced during a merge, but it holds {} of them",
                        dropped.len()
                    )));
                }
                output.num_docs -= dropped.len();
                let list = self.upload(dropped).await?;
                uploaded.push(list.clone());
                output.deletes = Some(list);
            }
            let mut next = (*base).clone();
            next.splits.retain(|s| !inputs.iter().any(|i| i.id == s.id));
            let retired_at_ms = now_ms();
            for input in current {
                retire(&mut next, input, retired_at_ms);
            }
            next.splits.push(output);
            *uncertain = true;
            if let Some(committed) = self.metastore.try_commit(&base, next).await? {
                return Ok(committed);
            }
        }
        Err(outrun(self.index))
    }

    /// The manifest that won a race. If the index has been deleted, nothing
    /// that went through is part of it any more.
    async fn look_again(&self, uncertain: &mut bool) -> Result<Arc<Manifest>> {
        let latest = self.metastore.refresh(self.index).await;
        if matches!(latest, Err(Error::NotFound(_))) {
            *uncertain = false;
        }
        latest
    }

    /// Removes lists written for attempts that lost the race, given the
    /// manifest that won, if one did.
    async fn discard_unused(&self, uploaded: &[DeletesMeta], manifest: Option<&Manifest>, uncertain: bool) {
        if manifest.is_none() && uncertain {
            return;
        }
        for list in uploaded.iter().filter(|list| !manifest.is_some_and(|m| m.refers_to(&list.id))) {
            let _ = self.storage.delete(&deletes_key(self.index, &list.id)).await;
        }
    }

    /// Looks `ids` up in every split not looked into yet.
    pub async fn look_up(
        &self,
        manifest: &Manifest,
        ids: &Arc<Vec<String>>,
        found: &mut HashMap<String, Found>,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let new = manifest.splits.iter().filter(|s| !found.contains_key(&s.id));
        let lookups: Vec<_> = new
            .map(|split| async move { (split, self.lookup.find(self.index, split, ids.clone()).await) })
            .collect();
        let mut lookups = futures::stream::iter(lookups).buffer_unordered(REQUESTS_AT_ONCE);
        while let Some((split, result)) = lookups.next().await {
            match result {
                Ok(docs) => found.insert(split.id.clone(), docs),
                // Merged away since, and its object removed. The commit is
                // bound to lose the race, and the next round looks elsewhere.
                Err(_) if self.is_gone(split).await? => None,
                Err(e) => return Err(e),
            };
        }
        Ok(())
    }

    /// Whether there is a newer manifest than `base`, or another index.
    async fn is_outdated(&self, base: &Manifest) -> Result<bool> {
        let latest = self.metastore.refresh(self.index).await?;
        Ok((&latest.uuid, latest.version) != (&base.uuid, base.version))
    }

    async fn is_gone(&self, split: &SplitMeta) -> Result<bool> {
        let latest = self.metastore.refresh(self.index).await?;
        Ok(!latest.splits.iter().any(|s| s.id == split.id))
    }

    /// Writes a list of deleted documents.
    async fn upload(&self, deleted: DeletedDocs) -> Result<DeletesMeta> {
        let bytes = Bytes::from(deleted.to_bytes());
        let list = self.metastore.write_deletes(self.index, deleted.len(), bytes).await?;
        self.lookup.remember(&list.id, deleted).await;
        Ok(list)
    }

    /// Removes the object of a split that failed to become part of the
    /// index. Only once that is certain: see [`Failed`].
    pub async fn discard(&self, split_id: &str) {
        if let Err(error) = self.storage.delete(&split_key(self.index, split_id)).await {
            tracing::warn!(index = self.index, split = split_id, %error, "could not remove an unused split");
        }
    }
}

/// Replaces the list of a split's deleted documents. A split with nothing
/// left in it is retired.
fn set_deletes(manifest: &mut Manifest, split_id: &str, list: DeletesMeta) {
    let retired_at_ms = now_ms();
    let Some(at) = manifest.splits.iter().position(|s| s.id == split_id) else { return };
    let split = &mut manifest.splits[at];
    let before = split.deletes.as_ref().map_or(0, |d| d.count);
    split.num_docs = split.num_docs.saturating_sub(list.count - before);
    if let Some(old) = split.deletes.replace(list) {
        manifest.retired_deletes.push(RetiredSplit { id: old.id, retired_at_ms });
    }
    if split.num_docs == 0 {
        let split = manifest.splits.remove(at);
        retire(manifest, &split, retired_at_ms);
    }
}

/// Lists the objects of a split no longer in use for removal.
pub(crate) fn retire(manifest: &mut Manifest, split: &SplitMeta, retired_at_ms: u64) {
    manifest.retired.push(RetiredSplit { id: split.id.clone(), retired_at_ms });
    if let Some(deletes) = &split.deletes {
        manifest.retired_deletes.push(RetiredSplit { id: deletes.id.clone(), retired_at_ms });
    }
}
