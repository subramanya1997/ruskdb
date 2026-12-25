//! Writing a page of documents.

use std::borrow::Cow;
use std::collections::BTreeMap;

use ruskdb_common::{Error, Problem, Result, Routing};
use ruskdb_ingest::{DocInput, ItemResult, Outcome, Terms, Together, conflict};
use ruskdb_metastore::names::Destination;
use ruskdb_search::Hit;

use super::change::Changes;
use super::request::{Copies, Kind};
use super::response::{Failure, Tally};
use super::run::{LARGE, Run};
use crate::api::{describe, replicas};
use crate::pipelines::{Arrived, End, Sent};
use crate::streams::{admit, may_be_logs};

/// Documents that go through pipelines together. They have a limited time for
/// that, however many more there are.
const IN_PIPELINES: usize = 100;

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
            let changes = self.through_pipelines(changes, &mut written).await?;
            self.write_changes(changes, promptly, &mut written).await;
        }
        Ok(written)
    }

    /// Runs the pipelines that the request names, or that the indexes have.
    async fn through_pipelines(&self, changes: Changes, written: &mut Written) -> Result<Changes> {
        let request = &self.operation.request;
        if request.kind == Kind::Delete {
            return Ok(changes);
        }
        let mut sent = Vec::new();
        for (name, docs) in changes.docs {
            let is_new = matches!(request.kind, Kind::Copy(_)) && may_be_logs(&name);
            if let (true, Some(first)) = (is_new, docs.first())
                && let Err(error) =
                    self.node.log_streams().await?.check(&name, first, std::iter::empty(), None)
            {
                let ids = docs.into_iter().map(|doc| doc.id);
                written.fail_all(&name, ids, &error, request.options.proceed);
                continue;
            }
            match self.node.own_pipelines(&name).await {
                Ok(own) => sent.extend(docs.into_iter().map(|input| {
                    let plan = own.plan(request.pipeline.as_deref(), &input);
                    Sent { name: name.clone(), input, plan }
                })),
                Err(error) => {
                    let ids = docs.into_iter().map(|doc| doc.id);
                    written.fail_all(&name, ids, &error, request.options.proceed);
                }
            }
        }
        let mut docs: BTreeMap<String, Vec<DocInput>> = BTreeMap::new();
        let mut sent = sent.into_iter();
        while sent.len() > 0 {
            if let Some(why) = self.task.cancelled() {
                *self.operation.cancelled.lock() = Some(why);
                return Err(Problem::bad("task_cancelled_exception", why).into());
            }
            let some: Vec<Sent> = sent.by_ref().take(IN_PIPELINES).collect();
            let found_by: Vec<Option<String>> = match request.kind {
                Kind::Update => some.iter().map(|sent| sent.input.routing.clone()).collect(),
                _ => vec![None; some.len()],
            };
            for (found_by, arrived) in found_by.into_iter().zip(self.node.through_pipelines(some).await?) {
                let Arrived { name, input, end, .. } = arrived;
                match end {
                    End::Write if self.leads_elsewhere(&name, &input, found_by.as_deref()).await? => {
                        let id = input.id.unwrap_or_default();
                        let why = "its pipelines route it to where there is no such document";
                        let conflict = conflict(&name, "_na_", &id, why);
                        written.fail_all(&name, [Some(id)], &conflict, request.options.proceed);
                    }
                    End::Write => docs.entry(name).or_default().push(input),
                    // Done with, and one of those that were asked for.
                    End::Drop => written.tally.updated += 1,
                    End::Fail(failure) => {
                        written.fail_all(&name, [input.id], &failure.error, request.options.proceed);
                    }
                }
            }
        }
        Ok(Changes { docs, noops: 0 })
    }

    /// Whether a document that is to be updated could not be found any more by
    /// what led to it, as pipelines have given it another routing value.
    async fn leads_elsewhere(&self, index: &str, input: &DocInput, found_by: Option<&str>) -> Result<bool> {
        let routing = input.routing.as_deref();
        if !matches!(self.operation.request.kind, Kind::Update) || routing == found_by {
            return Ok(false);
        }
        match self.node.manifest(index).await {
            Ok(manifest) => {
                let id = input.id.as_deref().unwrap_or_default();
                Ok(!Routing::of(&manifest.config).leads_to(id, found_by, routing))
            }
            // Which is dealt with when it is written.
            Err(Error::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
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
            let mut times = match self.node.times(&to).await {
                Ok(times) => times,
                Err(error) => {
                    written.fail_all(&name, docs.into_iter().map(|doc| doc.id), &error, proceed);
                    continue;
                }
            };
            for mut doc in docs {
                let mut index = admit(&name, &to, &mut doc).map(|()| to.index.to_string());
                if let (Ok(index), Some(times)) = (&mut index, &mut times) {
                    match times.index_for(&doc).await {
                        Ok(found) => *index = found,
                        Err(error) => {
                            written.fail_all(&name, [doc.id], &error, proceed);
                            continue;
                        }
                    }
                }
                match index {
                    Ok(index) => by_index.entry(index).or_default().push(doc),
                    Err(error) => {
                        let name = to.within.as_ref().map_or(&name, |within| &within.stream);
                        written.fail_all(name, [doc.id], &error, proceed);
                    }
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
            Kind::Copy(target) => self.node.index_to_write(name, target.goal(), request.may_create).await,
            // Documents that stay where they are.
            _ => Ok(Destination { index: Cow::Owned(name.to_string()), within: None, routing: None }),
        }
    }

    async fn write_to(
        &self,
        index: &str,
        docs: Vec<DocInput>,
        together: Option<&Together>,
    ) -> Result<Vec<ItemResult>> {
        self.check_copies(index, docs.len()).await?;
        if let Kind::Copy(_) = self.operation.request.kind {
            let terms = Terms { uuid: None, together, copies: true };
            return self.node.write_on(index, docs.into(), self.operation.request.may_create, terms).await;
        }
        // Not to an index that has got the name since, nor to create one. A
        // pipeline may have sent them to one that was not searched, where they
        // are not.
        let Some(uuid) = self.snapshot.uuid_of(index) else {
            let conflicts = docs.into_iter().map(|doc| {
                let id = doc.id.unwrap_or_default();
                let why = "its pipelines send it elsewhere, where there is no such document";
                let error = Some(conflict(index, "_na_", &id, why));
                ItemResult { id, outcome: Outcome::Conflict, error, source: None, version: 0, seq_no: 0 }
            });
            return Ok(conflicts.collect());
        };
        let terms = Terms { uuid: Some(uuid), together, copies: false };
        self.node.write_on(index, docs.into(), false, terms).await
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
