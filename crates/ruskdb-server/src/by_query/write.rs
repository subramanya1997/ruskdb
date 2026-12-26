//! Writing a page of documents.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result, Routing};
use ruskdb_ingest::{Action, DocInput, ItemResult, Outcome, Terms, Together, conflict};
use ruskdb_metastore::names::Destination;
use ruskdb_search::Hit;

use super::change::Changes;
use super::request::{Copies, Kind};
use super::response::{Failure, Tally};
use super::run::{LARGE, Run};
use crate::api::{describe, replicas};
use crate::pipelines::{Arrived, End, Failure as PipelineFailure, Sent};
use crate::streams::{Fate, Kept, Purpose, Refused, admit, fate_of, may_be_logs, with_suppressed};

/// Documents that go through pipelines together. They have a limited time for
/// that, however many more there are.
const IN_PIPELINES: usize = 100;

/// What has become of a page.
pub(super) struct Written {
    pub docs: usize,
    pub tally: Tally,
    /// Of version conflicts only those that are to end the operation.
    pub failures: Vec<Failure>,
    /// Copies that were not taken, but may still be kept elsewhere if they
    /// were for a data stream. Each with the index that did not want it.
    refused: Vec<(String, Refused)>,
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
        let mut written =
            Written { docs: hits.len(), tally: Tally::default(), failures: Vec::new(), refused: Vec::new() };
        let mut hits = hits.into_iter();
        while hits.len() > 0 && written.failures.is_empty() {
            let changes = self.change(&mut hits).await?;
            written.tally.noops += changes.noops;
            let changes = self.through_pipelines(changes, &mut written).await?;
            self.write_changes(changes, promptly, &mut written).await;
            self.keep_refused(&mut written).await;
        }
        Ok(written)
    }

    /// Has data streams keep the copies that they could not take. Those count
    /// as created.
    async fn keep_refused(&self, written: &mut Written) {
        let request = &self.operation.request;
        if written.refused.is_empty() {
            return;
        }
        let (indexes, refused): (Vec<String>, Vec<Refused>) =
            std::mem::take(&mut written.refused).into_iter().unzip();
        let kept = self.node.keep_failures(&refused, request.may_create).await;
        for ((index, refused), kept) in indexes.into_iter().zip(refused).zip(kept) {
            let cause = match kept {
                Kept::In(..) => {
                    written.tally.created += 1;
                    continue;
                }
                Kept::Failed(why) => with_suppressed(&refused.error, &why),
                Kept::No | Kept::NotEnabled => describe(&refused.error),
            };
            let id = refused.input.id.unwrap_or_default();
            written.fail(&index, id, cause, request.options.proceed);
        }
    }

    fn copies(&self) -> bool {
        matches!(self.operation.request.kind, Kind::Copy(_))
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
            // How each was found, and the name that it was sent to.
            let before: Vec<(Option<String>, String)> = match request.kind {
                Kind::Update => some.iter().map(|sent| (sent.input.routing.clone(), String::new())).collect(),
                _ => some.iter().map(|sent| (None, sent.name.clone())).collect(),
            };
            for ((found_by, asked), arrived) in
                before.into_iter().zip(self.node.through_pipelines(some).await?)
            {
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
                    End::Fail(PipelineFailure { error, at }) if self.copies() => {
                        let refused = Refused { asked, name: name.clone(), input, error, at, own: true };
                        written.refused.push((name, refused));
                    }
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
        // Each with the name that has led there.
        let mut by_index: BTreeMap<String, Vec<(Arc<str>, DocInput)>> = BTreeMap::new();
        for (name, docs) in changes.docs {
            let brings = docs.iter().any(|doc| doc.action != Action::Delete);
            let to = match self.place_of(&name, brings).await {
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
            let named: Arc<str> = name.as_str().into();
            for mut doc in docs {
                let mut index = admit(&name, &to, &mut doc).map(|()| to.index.to_string());
                if let (Ok(index), Some(times)) = (&mut index, &mut times) {
                    match times.index_for(&doc).await {
                        Ok(found) => *index = found,
                        Err(error) => {
                            written.refused.push((name.clone(), not_taken(&name, doc, error, true)));
                            continue;
                        }
                    }
                }
                match index {
                    Ok(index) => by_index.entry(index).or_default().push((named.clone(), doc)),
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
                    let (names, docs): (Vec<Arc<str>>, Vec<DocInput>) = docs.into_iter().unzip();
                    let docs = Arc::new(docs);
                    let results = self.write_to(&index, docs.clone(), together.as_ref()).await;
                    (index, names, docs, results)
                }
            })
        });
        for (index, names, docs, results) in futures::future::join_all(writes).await {
            let is_whole = results.as_ref().is_ok_and(|items| items.iter().all(|item| item.error.is_none()));
            let may_be_kept = !is_whole && self.copies() && self.node.is_of_stream(&index).await;
            match results {
                Ok(results) => {
                    for ((name, doc), result) in names.iter().zip(docs.iter()).zip(&results) {
                        let own = result.outcome != Outcome::Failed;
                        match &result.error {
                            Some(error) if may_be_kept && fate_of(error, own) == Fate::Keep => {
                                let refused = not_taken(name, doc.clone(), error.clone(), own);
                                written.refused.push((index.clone(), refused));
                            }
                            // Those without an id have been given one, which
                            // nobody has asked for.
                            _ => written.count(&index, doc.id.clone().unwrap_or_default(), result, proceed),
                        }
                    }
                }
                Err(error) if may_be_kept && fate_of(&error, false) == Fate::Keep => {
                    for (name, doc) in names.iter().zip(docs.iter()) {
                        let refused = not_taken(name, doc.clone(), error.clone(), false);
                        written.refused.push((index.clone(), refused));
                    }
                }
                Err(error) => {
                    written.fail_all(&index, docs.iter().map(|doc| doc.id.clone()), &error, proceed);
                }
            }
        }
    }

    /// The index that is behind a name to write to. `brings` says whether
    /// there are documents for it.
    async fn place_of(&self, name: &str, brings: bool) -> Result<Destination<'static>> {
        let request = &self.operation.request;
        let purpose = if brings { Purpose::Add { may_create: request.may_create } } else { Purpose::Use };
        match &request.kind {
            Kind::Copy(target) => self.node.index_to_write(name, target.goal(), purpose).await,
            // Documents that stay where they are.
            _ => Ok(Destination { index: Cow::Owned(name.to_string()), within: None, routing: None }),
        }
    }

    async fn write_to(
        &self,
        index: &str,
        docs: Arc<Vec<DocInput>>,
        together: Option<&Together>,
    ) -> Result<Vec<ItemResult>> {
        self.check_copies(index, docs.len()).await?;
        if let Kind::Copy(_) = self.operation.request.kind {
            let terms = Terms { uuid: None, together, copies: true };
            return self.node.write_on(index, docs, self.operation.request.may_create, terms).await;
        }
        // Not to an index that has got the name since, nor to create one. A
        // pipeline may have sent them to one that was not searched, where they
        // are not.
        let Some(uuid) = self.snapshot.uuid_of(index) else {
            let conflicts = docs.iter().map(|doc| {
                let id = doc.id.clone().unwrap_or_default();
                let why = "its pipelines send it elsewhere, where there is no such document";
                let error = Some(conflict(index, "_na_", &id, why));
                ItemResult { id, outcome: Outcome::Conflict, error, source: None, version: 0, seq_no: 0 }
            });
            return Ok(conflicts.collect());
        };
        let terms = Terms { uuid: Some(uuid), together, copies: false };
        self.node.write_on(index, docs, false, terms).await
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

fn not_taken(name: &str, input: DocInput, error: Error, own: bool) -> Refused {
    Refused { asked: name.to_string(), name: name.to_string(), input, error, at: None, own }
}

/// The documents in their order, at most so many in a batch.
fn batches<T>(docs: Vec<T>, most: usize) -> Vec<Vec<T>> {
    if docs.len() <= most {
        return vec![docs];
    }
    let (mut docs, mut batches) = (docs.into_iter(), Vec::new());
    while docs.len() > 0 {
        batches.push(docs.by_ref().take(most).collect());
    }
    batches
}
