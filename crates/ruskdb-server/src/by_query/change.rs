//! What becomes of the documents that were found: what the request says about
//! all of them, and what its script makes of each.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use ruskdb_common::{Error, Problem, Result, StoredScripts};
use ruskdb_ingest::{Action, Condition, DocInput, Found, PRIMARY_TERM, Rewriter, Rewrites, Rewritten};
use ruskdb_search::Hit;
use ruskdb_search::request;

use super::request::{Kind, Request, Routing, Target};
use super::run::{PAGE_BYTES, Run};
use crate::api::{Operation, Versioning, check_id};

/// Mistakes of the scripts of a page that are told one by one.
const MISTAKES: usize = 1000;
/// `ctx._version` where nobody has asked for versions.
const NO_VERSION: i64 = -1;
/// What scripts may also say for no version at all.
const ANY_VERSION: i64 = -3;

/// What is to be written.
#[derive(Default)]
pub(super) struct Changes {
    /// By the index or alias it is for.
    pub docs: BTreeMap<String, Vec<DocInput>>,
    pub noops: u64,
}

impl Run {
    /// Takes documents from `hits` and says what to write for them. That is
    /// not all of them if a script makes them large, so there may be more.
    pub(super) async fn change(&self, hits: &mut std::vec::IntoIter<Hit>) -> Result<Changes> {
        let request = &self.operation.request;
        if request.script.is_none() {
            return changes(request, None, hits);
        }
        let rewriter = self.rewriter.get_or_try_init(|| self.compile()).await?.clone();
        // Scripts may be slow, and are not to take all cores from the rest.
        let _turn = self.scripts.acquire().await.map_err(Error::internal)?;
        let (operation, mut own) = (self.operation.clone(), std::mem::take(hits));
        let mut running = tokio::task::spawn_blocking(move || {
            let changes = changes(&operation.request, Some(&rewriter), &mut own);
            (changes, own)
        });
        let ended = tokio::select! {
            ended = &mut running => ended,
            () = self.task.until_cancelled() => {
                self.stop_scripts.store(true, Relaxed);
                running.await
            }
        };
        let (changes, left) = ended.map_err(Error::internal)?;
        *hits = left;
        match (changes, self.task.cancelled()) {
            (Err(_), Some(why)) => {
                *self.operation.cancelled.lock() = Some(why);
                Err(Problem::bad("task_cancelled_exception", why).into())
            }
            (changes, _) => changes,
        }
    }

    /// Only once there is a document for it: a script that nothing is found
    /// for may be as wrong as it likes.
    async fn compile(&self) -> Result<Arc<Rewriter>> {
        let request = &self.operation.request;
        let asked = request.script.clone().ok_or_else(|| Error::internal("no script to compile"))?;
        let stored = match asked.is_stored() {
            true => self.node.metastore.registry().read(Duration::ZERO).await?,
            false => Arc::new(StoredScripts::default()),
        };
        let rewrites = match request.kind {
            Kind::Copy(_) => Rewrites::Copies,
            _ => Rewrites::InPlace,
        };
        let stop = self.stop_scripts.clone();
        let compiled = tokio::task::spawn_blocking(move || Rewriter::new(&asked, &stored, rewrites)).await;
        Ok(Arc::new(compiled.map_err(Error::internal)??.cancelled_by(stop)))
    }
}

fn changes(
    request: &Request,
    rewriter: Option<&Rewriter>,
    hits: &mut std::vec::IntoIter<Hit>,
) -> Result<Changes> {
    let (mut changes, mut wrong, mut bytes) = (Changes::default(), Vec::new(), 0);
    for hit in hits {
        match change(request, rewriter, hit, &mut wrong)? {
            Some((index, doc)) => {
                bytes += doc.raw.len();
                changes.docs.entry(index).or_default().push(doc);
            }
            None => changes.noops += 1,
        }
        if wrong.len() >= MISTAKES || rewriter.is_some() && bytes >= PAGE_BYTES {
            break;
        }
    }
    request::invalid(&wrong)?;
    Ok(changes)
}

/// What is to be written for a document that was found, if anything is, and
/// where. What cannot be is added to `wrong`.
fn change(
    request: &Request,
    rewriter: Option<&Rewriter>,
    hit: Hit,
    wrong: &mut Vec<String>,
) -> Result<Option<(String, DocInput)>> {
    let about = hit.about.ok_or_else(|| Error::internal("a hit without its version"))?;
    let raw = match (request.kind.reads_source(), hit.source) {
        (false, _) => String::new(),
        (true, Some(source)) => String::from(Box::<str>::from(source)),
        (true, None) => {
            return Err(Error::invalid(format!("[{}][{}] didn't store _source", hit.index, hit.id)));
        }
    };
    let version = match request.tells_versions {
        true => i64::try_from(about.version).map_err(Error::internal)?,
        false => NO_VERSION,
    };
    let mut place = Place { index: None, id: Some(hit.id), routing: about.routing, version: Some(version) };
    let mut moved = false;
    let (raw, deletes) = match rewriter {
        None => (raw, request.kind == Kind::Delete),
        Some(rewriter) => {
            let (id, routing) = (place.id.as_deref().unwrap_or_default(), place.routing.as_deref());
            let found = Found { index: &hit.index, id, source: &raw, version, routing };
            let (now, raw, deletes) = match rewriter.run(&found)? {
                Rewritten::Nothing => return Ok(None),
                Rewritten::Delete(now) => (now, String::new(), true),
                Rewritten::Write(now, source) => (now, source, false),
            };
            moved = now.routing != place.routing;
            let index = (now.index != hit.index).then_some(now.index);
            place = Place { index, id: now.id, routing: now.routing, version: now.version };
            (raw, deletes)
        }
    };
    let Kind::Copy(target) = &request.kind else {
        // Only if it is still the one that was found.
        let condition = Some(Condition::SeqNo { seq_no: about.seq_no, primary_term: PRIMARY_TERM });
        let action = if deletes { Action::Delete } else { Action::Index };
        let doc =
            DocInput { id: place.id, raw, action, condition, routing: place.routing, ..Default::default() };
        return Ok(Some((hit.index, doc)));
    };
    let index = place.index.take().unwrap_or_else(|| target.index.clone());
    Ok(Some((index, copy(target, place, moved, (raw, deletes), wrong)?)))
}

/// Where a document is to go, unless the request decides.
struct Place {
    index: Option<String>,
    id: Option<String>,
    routing: Option<String>,
    version: Option<i64>,
}

/// `moved` says that a script has chosen the routing.
fn copy(
    target: &Target,
    place: Place,
    moved: bool,
    (raw, deletes): (String, bool),
    wrong: &mut Vec<String>,
) -> Result<DocInput> {
    let (action, operation) = match (deletes, target.create) {
        (true, _) => (Action::Delete, Operation::Delete),
        (false, true) => (Action::Create, Operation::Create),
        (false, false) => (Action::Index, Operation::Index),
    };
    let external = target.external.filter(|_| !deletes);
    let versioning = match place.version {
        None => Versioning::default(),
        Some(NO_VERSION | ANY_VERSION) if target.external.is_none() => Versioning::default(),
        Some(version) => Versioning::of(version, external),
    };
    let condition = versioning.condition(operation, place.id.is_some(), wrong);
    check_id(place.id.as_deref(), operation, wrong)?;
    let routing = match &target.routing {
        _ if moved => place.routing,
        Routing::Keep => place.routing,
        Routing::Discard => None,
        Routing::Set(routing) => Some(routing.clone()),
    };
    Ok(DocInput { id: place.id, raw, action, condition, routing, ..Default::default() })
}
