//! What a node is doing that takes a while: how far it has come, and how to
//! end it. What goes on without anybody waiting for it is also known to the
//! other nodes, see [`records`].

mod records;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ruskdb_common::{Error, Result};
use ruskdb_metastore::now_ms;
use serde_json::{Value, json};
use tokio::sync::watch;

pub(crate) use records::{Id, Record};

/// Tasks that may run at once. Each costs memory, however slow it is.
const MAX_RUNNING: usize = 1000;

/// How long a node that stops waits for its tasks to notice.
const LAST_WAIT: Duration = Duration::from_secs(20);

/// What clients see as the reason if they ended a task themselves.
pub(crate) const BY_REQUEST: &str = "by user request";
const BY_SHUTDOWN: &str = "the node is shutting down";

/// Something that can tell how far it has come.
pub(crate) trait Progress: Send + Sync {
    fn status(&self) -> Option<Value> {
        None
    }

    /// Changes how fast it goes, in documents per second. `false` if that is
    /// not for it to choose.
    fn rethrottle(&self, _per_second: f32) -> bool {
        false
    }
}

/// Without anything to tell.
pub(crate) struct Silent;

impl Progress for Silent {}

/// What is said about a task when it begins.
pub(crate) struct About {
    pub action: &'static str,
    pub description: String,
    pub cancellable: bool,
    /// What the client calls it, in `X-Opaque-Id`.
    pub opaque_id: Option<String>,
}

pub(crate) struct Task {
    pub number: u64,
    /// `node:number`, by which clients know it.
    pub id: String,
    pub about: About,
    pub started: Instant,
    pub started_ms: u64,
    pub progress: Arc<dyn Progress>,
    /// Why it is to end early, once it is.
    cancelled: watch::Sender<Option<&'static str>>,
    /// Its work is done, and what has come of it is being kept.
    settling: AtomicBool,
    ended: watch::Sender<bool>,
}

impl Task {
    pub fn cancelled(&self) -> Option<&'static str> {
        *self.cancelled.borrow()
    }

    /// Returns once it is to end early, which may be never.
    pub async fn until_cancelled(&self) {
        let mut cancelled = self.cancelled.subscribe();
        // The sender is right here.
        let _ = cancelled.wait_for(Option::is_some).await;
    }

    pub fn cancel(&self, why: &'static str) {
        self.cancelled.send_if_modified(|now| now.is_none().then(|| *now = Some(why)).is_some());
    }

    pub async fn until_ended(&self) {
        let _ = self.ended.subscribe().wait_for(|ended| *ended).await;
    }

    /// As Elasticsearch describes tasks.
    pub fn describe(&self, detailed: bool) -> Value {
        let (node, _) = self.id.rsplit_once(':').unwrap_or_default();
        let mut out = json!({
            "node": node,
            "id": self.number,
            "type": "transport",
            "action": self.about.action,
            "start_time_in_millis": self.started_ms,
            "running_time_in_nanos": self.started.elapsed().as_nanos() as u64,
            "cancellable": self.about.cancellable,
            "headers": {},
        });
        if self.about.cancellable {
            out["cancelled"] = self.cancelled().is_some().into();
        }
        if detailed {
            if let Some(status) = self.progress.status() {
                out["status"] = status;
            }
            out["description"] = self.about.description.as_str().into();
        }
        if let Some(id) = &self.about.opaque_id {
            out["headers"]["X-Opaque-Id"] = id.as_str().into();
        }
        out
    }
}

#[derive(Default)]
struct Inner {
    last: AtomicU64,
    running: Mutex<BTreeMap<u64, Arc<Task>>>,
    /// Changed only while `running` is held.
    stopping: watch::Sender<bool>,
}

/// The tasks of a node.
#[derive(Clone, Default)]
pub(crate) struct Tasks(Arc<Inner>);

/// A task for as long as it runs: it has ended when this is dropped.
pub(crate) struct Registered {
    task: Arc<Task>,
    tasks: Tasks,
}

impl std::ops::Deref for Registered {
    type Target = Arc<Task>;

    fn deref(&self) -> &Arc<Task> {
        &self.task
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.tasks.0.running.lock().remove(&self.task.number);
        self.task.ended.send_replace(true);
    }
}

impl Tasks {
    /// A task that is not listed.
    pub fn unlisted(&self, node: &str, about: About, progress: Arc<dyn Progress>) -> Task {
        let number = self.0.last.fetch_add(1, Ordering::Relaxed) + 1;
        Task {
            number,
            id: format!("{node}:{number}"),
            about,
            started: Instant::now(),
            started_ms: now_ms(),
            progress,
            cancelled: watch::Sender::new(None),
            settling: AtomicBool::new(false),
            ended: watch::Sender::new(false),
        }
    }

    /// Lists a task until what this returns is dropped.
    pub fn begin(&self, node: &str, about: About, progress: Arc<dyn Progress>) -> Result<Registered> {
        let task = Arc::new(self.unlisted(node, about, progress));
        let mut running = self.0.running.lock();
        if *self.0.stopping.borrow() {
            return Err(Error::Unavailable(BY_SHUTDOWN.into()));
        }
        if running.len() >= MAX_RUNNING {
            let reason = format!("too many tasks are running, at most [{MAX_RUNNING}] may at once");
            return Err(ruskdb_common::Problem::new(429, "es_rejected_execution_exception", reason).into());
        }
        running.insert(task.number, task.clone());
        Ok(Registered { task, tasks: self.clone() })
    }

    pub fn running(&self) -> Vec<Arc<Task>> {
        self.0.running.lock().values().cloned().collect()
    }

    pub fn get(&self, number: u64) -> Option<Arc<Task>> {
        self.0.running.lock().get(&number).cloned()
    }

    /// Ends every task that can be, and lets no other begin.
    pub fn stop(&self) {
        let running = self.0.running.lock();
        self.0.stopping.send_replace(true);
        running.values().for_each(|task| task.cancel(BY_SHUTDOWN));
    }

    /// Returns once the node is about to stop, which may be never.
    pub async fn until_stopping(&self) {
        let _ = self.0.stopping.subscribe().wait_for(|stopping| *stopping).await;
    }

    /// Waits for what [`stop`](Self::stop) has ended.
    pub async fn stopped(&self) {
        let running = self.running();
        let ended = futures::future::join_all(running.iter().map(|task| task.until_ended()));
        if tokio::time::timeout(LAST_WAIT, ended).await.is_err() {
            tracing::warn!(tasks = self.running().len(), "some tasks are still running");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about() -> About {
        About { action: "a", description: "b".into(), cancellable: true, opaque_id: None }
    }

    #[tokio::test]
    async fn tasks_are_listed_until_they_end() {
        let tasks = Tasks::default();
        let one = tasks.begin("n", about(), Arc::new(Silent)).unwrap();
        let two = tasks.begin("n", about(), Arc::new(Silent)).unwrap();
        assert_eq!((one.id.as_str(), two.id.as_str(), tasks.running().len()), ("n:1", "n:2", 2));
        let found = tasks.get(1).unwrap();
        drop(one);
        found.until_ended().await;
        assert!(tasks.get(1).is_none());

        two.cancel(BY_REQUEST);
        two.until_cancelled().await;
        tasks.stop();
        assert_eq!(two.cancelled(), Some(BY_REQUEST));
        assert!(tasks.begin("n", about(), Arc::new(Silent)).is_err());
        drop(two);
        tasks.stopped().await;
    }
}
