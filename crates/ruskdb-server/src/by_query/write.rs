//! Writing a page of documents.

use std::collections::BTreeMap;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_ingest::{Action, Condition, DocInput, ItemResult, Outcome, PRIMARY_TERM};
use ruskdb_search::Hit;
use tokio::time::Instant;

use super::request::{Copies, Kind, Routing};
use super::response::{Failure, Tally};
use super::run::Run;
use crate::api::{describe, replicas};
use crate::streams::check_write;

/// What has become of a page.
pub(super) struct Written {
    pub docs: usize,
    pub begun: Instant,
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
    pub(super) async fn write(&self, hits: Vec<Hit>, begun: Instant) -> Result<Written> {
        let request = &self.operation.request;
        let proceed = request.options.proceed;
        let mut written = Written { docs: hits.len(), begun, tally: Tally::default(), failures: Vec::new() };
        let target = match &request.kind {
            Kind::Copy(target) => {
                let creates = target.create && request.may_create;
                let to = self.node.index_to_write(&target.index, target.goal(), creates).await;
                Some(to.map_err(|error| (target.index.clone(), error)))
            }
            _ => None,
        };
        let mut by_index: BTreeMap<String, Vec<DocInput>> = BTreeMap::new();
        for hit in hits {
            let (index, within) = match &target {
                Some(Ok(to)) => (to.index.to_string(), to.within.as_ref()),
                Some(Err((index, _))) => (index.clone(), None),
                None => (hit.index.clone(), None),
            };
            let Some(doc) = change(&request.kind, hit)? else {
                written.tally.noops += 1;
                continue;
            };
            match within.map(|within| (within, check_write(within, &doc))) {
                Some((within, Err(error))) => {
                    written.fail(&within.stream, doc.id.unwrap_or_default(), describe(&error), proceed);
                }
                _ => by_index.entry(index).or_default().push(doc),
            }
        }
        let refused = target.and_then(Result::err).map(|(_, error)| error);
        let writes = by_index.into_iter().map(|(index, docs)| {
            let refused = refused.clone();
            async move {
                let ids: Vec<String> = docs.iter().filter_map(|doc| doc.id.clone()).collect();
                let results = match refused {
                    Some(error) => Err(error),
                    None => self.write_to(&index, docs).await,
                };
                (index, ids, results)
            }
        });
        for (index, ids, results) in futures::future::join_all(writes).await {
            match results {
                Ok(results) => {
                    for (id, result) in ids.into_iter().zip(&results) {
                        written.count(&index, id, result, proceed);
                    }
                }
                Err(error) => {
                    let cause = describe(&error);
                    ids.into_iter().for_each(|id| written.fail(&index, id, cause.clone(), proceed));
                }
            }
        }
        Ok(written)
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

/// What is to be written for a document that was found, if anything is. This
/// is where a script or a pipeline would have its say.
fn change(kind: &Kind, hit: Hit) -> Result<Option<DocInput>> {
    let about = hit.about.ok_or_else(|| Error::internal("a hit without its version"))?;
    let raw = match (kind.reads_source(), hit.source) {
        (false, _) => String::new(),
        (true, Some(source)) => String::from(Box::<str>::from(source)),
        (true, None) => {
            return Err(Error::invalid(format!("[{}][{}] didn't store _source", hit.index, hit.id)));
        }
    };
    let as_found = Some(Condition::SeqNo { seq_no: about.seq_no, primary_term: PRIMARY_TERM });
    let (action, condition, routing) = match kind {
        Kind::Delete => (Action::Delete, as_found, about.routing),
        Kind::Update => (Action::Index, as_found, about.routing),
        Kind::Copy(target) => {
            let action = if target.create { Action::Create } else { Action::Index };
            let version = about.version;
            let condition = target.external.map(|or_equal| Condition::External { version, or_equal });
            let routing = match &target.routing {
                Routing::Keep => about.routing,
                Routing::Discard => None,
                Routing::Set(routing) => Some(routing.clone()),
            };
            (action, condition, routing)
        }
    };
    Ok(Some(DocInput { id: Some(hit.id), raw, action, condition, routing }))
}
