//! Deleting, updating and copying all documents that a query finds.
//!
//! An operation goes through a snapshot of its indexes page by page, so it
//! comes to each document once and to none that is written meanwhile. What it
//! writes goes the way of all writes, on the condition that the document is
//! still the one that was found: another that has changed it meanwhile is
//! never overwritten, which is a version conflict.
//!
//! The first page is written alone. If all goes well with it, several are
//! under way at once from then on, because a write is only answered with the
//! next commit of its index. So an operation that stops at a conflict or a
//! failure still finishes the pages that are under way.
//!
//! It runs as a task of the node, whether or not the client waits for it.

mod request;
mod response;
mod run;
mod throttle;
mod write;

use std::sync::Arc;

use ruskdb_common::Result;
use tokio::task::JoinHandle;

pub(crate) use request::{Kind, Request, per_second};
pub(crate) use response::Response;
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
    let (action, description) = match &request.kind {
        Kind::Delete => (DELETE, format!("delete-by-query [{indexes}]")),
        Kind::Update => (UPDATE, format!("update-by-query [{indexes}]")),
        Kind::Copy(target) => (COPY, format!("reindex from [{indexes}] to [{}]", target.index)),
    };
    About { action, description, cancellable: true, opaque_id }
}

/// Begins an operation and returns the id of its task. It is seen through
/// whether or not anybody waits for it.
pub(crate) fn start(
    node: &Node,
    request: Request,
    opaque_id: Option<String>,
) -> Result<(String, JoinHandle<Result<Response>>)> {
    let about = about(&request, opaque_id);
    let operation = Arc::new(Operation::new(request));
    let task = node.tasks.begin(&node.identity.id, about, operation.clone())?;
    let (id, node) = (task.id.clone(), node.clone());
    let running = tokio::spawn(async move {
        let result = operation.run(node, task.clone()).await;
        let tells = task.progress.status().unwrap_or_default();
        match &result {
            Ok(_) => tracing::info!(task = task.id, what = task.about.description, status = %tells, "done"),
            Err(error) => {
                tracing::warn!(task = task.id, what = task.about.description, %error, status = %tells, "failed");
            }
        }
        result
    });
    Ok((id, running))
}
