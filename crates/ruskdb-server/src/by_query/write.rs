//! Writing a page of documents.

use ruskdb_common::{Error, Problem, Result};
use ruskdb_ingest::{DocInput, ItemResult, Outcome};
use ruskdb_search::Hit;

use super::change::Changes;
use super::request::{Copies, Kind};
use super::response::{Failure, Tally};
use super::run::Run;
use crate::api::{describe, replicas};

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
    pub(super) async fn write(&self, hits: Vec<Hit>) -> Result<Written> {
        let mut written = Written { docs: hits.len(), tally: Tally::default(), failures: Vec::new() };
        let mut hits = hits.into_iter();
        while hits.len() > 0 && written.failures.is_empty() {
            let changes = self.change(&mut hits).await?;
            written.tally.noops += changes.noops;
            self.write_changes(changes, &mut written).await;
        }
        Ok(written)
    }

    async fn write_changes(&self, changes: Changes, written: &mut Written) {
        let writes = changes.docs.into_iter().map(|(name, docs)| async move {
            let ids: Vec<Option<String>> = docs.iter().map(|doc| doc.id.clone()).collect();
            let index = match &self.operation.request.kind {
                Kind::Copy(target) => self.node.index_to_write(&name, target.require_alias).await,
                _ => Ok(name.clone()),
            };
            match index {
                Ok(index) => {
                    let results = self.write_to(&index, docs).await;
                    (index, ids, results)
                }
                Err(error) => (name, ids, Err(error)),
            }
        });
        let proceed = self.operation.request.options.proceed;
        for (index, ids, results) in futures::future::join_all(writes).await {
            // Those without an id have just been given one.
            let ids = ids.into_iter().map(Option::unwrap_or_default);
            match results {
                Ok(results) => {
                    for (id, result) in ids.zip(&results) {
                        written.count(&index, id, result, proceed);
                    }
                }
                Err(error) => {
                    let cause = describe(&error);
                    ids.for_each(|id| written.fail(&index, id, cause.clone(), proceed));
                }
            }
        }
    }

    async fn write_to(&self, index: &str, docs: Vec<DocInput>) -> Result<Vec<ItemResult>> {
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
        self.node.write(index, docs, request.may_create).await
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
