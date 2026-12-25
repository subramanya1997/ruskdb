//! Writing a page of documents.

use std::borrow::Cow;
use std::collections::BTreeMap;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_ingest::{DocInput, ItemResult, Outcome, Together};
use ruskdb_metastore::names::Destination;
use ruskdb_search::Hit;

use super::change::Changes;
use super::request::{Copies, Kind};
use super::response::{Failure, Tally};
use super::run::{LARGE, Run};
use crate::api::{describe, replicas};
use crate::streams::check_write;

/// What has become of a page.
pub(super) struct Written {
    pub docs: usize,
    pub tally: Tally,
    /// Of version conflicts only those that are to end the operation.
    pub failures: Vec<Failure>,
}

impl Written {
    fn count(&mut self, index: &str, id: String, result: &ItemResult, proceed: bool) {
        match (&result.error, result.outcome) {
            (Some(error), _) => self.fail(index, id, describe(error), proceed),
            (None, Outcome::Created) => self.tally.created += 1,
            (None, Outcome::Updated) => self.tally.updated += 1,
            (None, Outcome::Deleted) => self.tally.deleted += 1,
            (None, _) => self.tally.noops += 1,
        }
    }

    fn fail_all(
        &mut self,
        index: &str,
        ids: impl IntoIterator<Item = Option<String>>,
        why: &Error,
        proceed: bool,
    ) {
        let cause = describe(why);
        ids.into_iter().for_each(|id| self.fail(index, id.unwrap_or_default(), cause.clone(), proceed));
    }

    fn fail(&mut self, index: &str, id: String, cause: Problem, proceed: bool) {
        if cause.kind == "version_conflict_engine_exception" {
            self.tally.conflicts += 1;
            if proceed {
                return;
            }
        }
        self.failures.push(Failure { index: index.to_string(), id, cause });
    }
}

impl Run {
    /// `promptly` means without waiting for what others write.
    pub(super) async fn write(&self, hits: Vec<Hit>, promptly: bool) -> Result<Written> {
        let mut written = Written { docs: hits.len(), tally: Tally::default(), failures: Vec::new() };
        let mut hits = hits.into_iter();
        while hits.len() > 0 && written.failures.is_empty() {
            let changes = self.change(&mut hits).await?;
            written.tally.noops += changes.noops;
            self.write_changes(changes, promptly, &mut written).await;
        }
        Ok(written)
    }

    async fn write_changes(&self, changes: Changes, promptly: bool, written: &mut Written) {
        let request = &self.operation.request;
        let proceed = request.options.proceed;
        let mut by_index: BTreeMap<String, Vec<DocInput>> = BTreeMap::new();
        for (name, docs) in changes.docs {
            let to = match self.place_of(&name).await {
                Ok(to) => to,
                Err(error) => {
                    let ids = docs.into_iter().map(|doc| doc.id);
                    written.fail_all(&name, ids, &error, proceed);
                    continue;
                }
            };
            for doc in docs {
                match to.within.as_ref().map(|within| (within, check_write(within, &doc))) {
                    Some((within, Err(error))) => {
                        written.fail_all(&within.stream, [doc.id], &error, proceed);
                    }
                    _ => by_index.entry(to.index.to_string()).or_default().push(doc),
                }
            }
        }
        // Several batches are prepared at once, but documents with the same id
        // could then change places.
        let most = if request.is_in_order() { usize::MAX } else { LARGE };
        let writes = by_index.into_iter().flat_map(|(index, docs)| {
            let together = promptly.then(|| Together::of(docs.len().div_ceil(most)));
            batches(docs, most).into_iter().map(move |docs| {
                let (index, together) = (index.clone(), together.clone());
                async move {
                    // Those without an id are about to be given one.
                    let ids: Vec<Option<String>> = docs.iter().map(|doc| doc.id.clone()).collect();
                    let results = self.write_to(&index, docs, together.as_ref()).await;
                    (index, ids, results)
                }
            })
        });
        for (index, ids, results) in futures::future::join_all(writes).await {
            match results {
                Ok(results) => {
                    for (id, result) in ids.into_iter().zip(&results) {
                        written.count(&index, id.unwrap_or_default(), result, proceed);
                    }
                }
                Err(error) => written.fail_all(&index, ids, &error, proceed),
            }
        }
    }

    /// The index that is behind a name to write to.
    async fn place_of(&self, name: &str) -> Result<Destination<'static>> {
        let request = &self.operation.request;
        match &request.kind {
            Kind::Copy(target) => {
                let creates = target.create && request.may_create;
                self.node.index_to_write(name, target.goal(), creates).await
            }
            // Documents that stay where they are.
            _ => Ok(Destination { index: Cow::Owned(name.to_string()), within: None }),
        }
    }

    async fn write_to(
        &self,
        index: &str,
        docs: Vec<DocInput>,
        together: Option<&Together>,
    ) -> Result<Vec<ItemResult>> {
        let request = &self.operation.request;
        if !matches!(request.kind, Kind::Copy(_)) {
            // Another index of the same name may well have a document with
            // the same id and the same numbers.
            let now = self.node.manifest(index).await?;
            if self.snapshot.uuid_of(index) != Some(now.uuid.as_str()) {
                return Err(Error::NotFound(format!("index [{index}]")));
            }
        }
        self.check_copies(index, docs.len()).await?;
        self.node.write_together(index, docs, request.may_create, together).await
    }

    /// There is one copy of the data that anybody here knows of.
    async fn check_copies(&self, index: &str, docs: usize) -> Result<()> {
        let options = &self.operation.request.options;
        let needed = match options.copies {
            Copies::AtLeast(0 | 1) => return Ok(()),
            Copies::AtLeast(needed) => needed,
            // An index that is about to be created has the usual number.
            Copies::All => 1 + self.node.manifest(index).await.map_or(1, |found| replicas(&found.config)),
        };
        if needed <= 1 {
            return Ok(());
        }
        let reason = format!(
            "[{index}][0] Not enough active copies to meet shard count of [{needed}] (have 1, needed {needed}). \
             Timeout: [{}], request: [{docs} documents]",
            options.timeout
        );
        Err(Problem::new(503, "unavailable_shards_exception", reason).into())
    }
}

/// The documents in their order, at most so many in a batch.
fn batches(docs: Vec<DocInput>, most: usize) -> Vec<Vec<DocInput>> {
    if docs.len() <= most {
        return vec![docs];
    }
    let (mut docs, mut batches) = (docs.into_iter(), Vec::new());
    while docs.len() > 0 {
        batches.push(docs.by_ref().take(most).collect());
    }
    batches
}
