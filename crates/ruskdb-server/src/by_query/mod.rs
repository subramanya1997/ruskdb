//! Deleting, updating and copying all documents that a query finds.
//!
//! An operation goes through a snapshot of its indexes page by page, so it
//! comes to each document once and to none that is written meanwhile. What it
//! writes goes the way of all writes, on the condition that the document is
//! still the one that was found: another that has changed it meanwhile is
//! never overwritten, which is a version conflict.
//!
//! The first page is written alone. If all goes well with it, several are
//! written together from then on, because a write is only answered with a
//! commit of its index. So an operation that stops at a conflict or a failure
//! still finishes the pages that are under way.
//!
//! It runs as a task of the node, whether or not the client waits for it.

mod change;
mod copy;
mod request;
mod response;
mod run;
mod throttle;
mod write;

use std::sync::Arc;

use ruskdb_common::{Error, Result};
use ruskdb_search::Scope;
use tokio::task::JoinHandle;

pub(crate) use request::{Kind, Request, per_second};
pub(crate) use response::{Response, speed};
use run::Operation;

use crate::Node;
use crate::tasks::About;

/// Pages that all operations of a node may hold in memory at once.
pub(crate) const PAGES: usize = 32;

/// What an operation is called as a task.
pub(crate) const DELETE: &str = "indices:data/write/delete/byquery";
pub(crate) const UPDATE: &str = "indices:data/write/update/byquery";
pub(crate) const COPY: &str = "indices:data/write/reindex";

fn about(request: &Request, opaque_id: Option<String>) -> About {
    let indexes = request.indexes.split(',').collect::<Vec<_>>().join(", ");
    // Its text and parameters are for those who sent it.
    let script = if request.script.is_some() { " updated with a script" } else { "" };
    let (action, description) = match &request.kind {
        Kind::Delete => (DELETE, format!("delete-by-query [{indexes}]")),
        Kind::Update => (UPDATE, format!("update-by-query [{indexes}]{script}")),
        Kind::Copy(target) => (COPY, format!("reindex from [{indexes}]{script} to [{}]", target.index)),
    };
    About { action, description, cancellable: true, opaque_id }
}

/// An operation that has begun.
pub(crate) enum Begun {
    /// It is seen through even if nobody waits for it to the end.
    Awaited(JoinHandle<Result<Response>>),
    /// The id of its task, by which its result can be asked for.
    InBackground(String),
}

/// Slices that an operation is cut into at most if that is left to its indexes.
const MOST_SLICES: u64 = 20;

/// How many slices suit an operation: as many as the smallest of its indexes
/// has shards, by what it says of itself.
async fn slices(node: &Node, request: &Request) -> u32 {
    if request.search.slice.is_some() {
        return 1;
    }
    let indexes =
        node.metastore.find(&request.indexes, &request.expand, node.config.search.manifest_staleness);
    // If there is something wrong with the names, the search tells.
    let indexes = indexes.await.unwrap_or_default();
    let shards = indexes.iter().map(|index| index.config.number("number_of_shards").unwrap_or(1));
    let most = request.options.max_docs.unwrap_or(MOST_SLICES).min(MOST_SLICES);
    shards.min().unwrap_or(1).clamp(1, most.max(1)) as u32
}

pub(crate) async fn start(node: &Node, mut request: Request, opaque_id: Option<String>) -> Result<Begun> {
    if request.options.slices.is_none() {
        request.options.slices = Some(slices(node, &request).await);
    }
    let (about, waits) = (about(&request, opaque_id), request.options.wait);
    // Whoever waits is told by the first search.
    if let (false, Some(query)) = (waits, &request.search.query) {
        let scope = Scope { expression: &request.indexes, expand: request.expand };
        node.search.check_form(scope, query).await?;
    }
    let operation = Arc::new(Operation::new(request));
    let registered = node.tasks.begin(&node.identity.id, about, operation.clone())?;
    let (task, own) = (registered.clone(), node.clone());
    let work = async move {
        let result = operation.run(own, task.clone()).await;
        let status = task.progress.status().unwrap_or_default();
        match &result {
            Ok(_) => tracing::info!(task = task.id, what = task.about.description, %status, "done"),
            Err(error) => {
                tracing::warn!(task = task.id, what = task.about.description, %error, %status, "failed");
            }
        }
        result
    };
    if waits {
        return Ok(Begun::Awaited(tokio::spawn(crate::warnings::along(async move {
            let _registered = registered;
            work.await
        }))));
    }
    let work = async move { serde_json::to_value(work.await?.describe(None)).map_err(Error::internal) };
    Ok(Begun::InBackground(node.in_background(registered, work).await?))
}
