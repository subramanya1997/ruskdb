//! What nodes tell each other about their tasks, through the bucket.
//!
//! A task that nobody waits for has a record there from the moment its id is
//! given out. The node that runs it writes the record again every few
//! seconds, with how far it has come, so one that has fallen silent has
//! stopped, and its task with it. Other nodes answer from the record, and
//! leave there what a client asks of the task. The result takes the place of
//! the record and is kept for a week.

use std::future::Future;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::StreamExt;
use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{BY_REQUEST, Registered, Task};
use crate::Node;
use crate::api::{describe, who};

/// How often a node says how its tasks are doing, and looks what is asked of
/// them.
const BEAT: Duration = Duration::from_secs(5);
/// A node that has said nothing for so long has stopped.
const SILENCE: Duration = Duration::from_secs(60);
/// How often a node looks whether the task of another is done.
const LOOK: Duration = Duration::from_millis(500);
/// How long results are kept, and how many.
const KEPT_FOR: Duration = Duration::from_secs(7 * 86_400);
const MAX_KEPT: usize = 10_000;
/// How often a node tries to leave a result behind.
const TRIES: u32 = 5;
/// Records that are read at once.
const READS: usize = 16;

/// Under `running` and `done` records are found by id, under `ended` the ids
/// by when they were done.
const RUNNING: &str = "system/tasks/running/";
const DONE: &str = "system/tasks/done/";
const ENDED: &str = "system/tasks/ended/";
const CANCEL: &str = "system/tasks/cancel/";
const SPEED: &str = "system/tasks/speed/";

/// `node:number`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Id {
    pub node: String,
    pub number: u64,
}

impl Id {
    pub fn read(text: &str) -> Result<Self> {
        let malformed = || Problem::bad("illegal_argument_exception", format!("malformed task id {text}"));
        match text.rsplit_once(':') {
            None => Err(malformed().into()),
            Some((node, number)) if !node.is_empty() => match number.parse() {
                Ok(number) => Ok(Self { node: node.to_string(), number }),
                Err(_) => {
                    let reason = format!("For input string: \"{number}\"");
                    Err(malformed().because(Problem::bad("number_format_exception", reason)).into())
                }
            },
            Some(_) => Err(malformed().into()),
        }
    }

    /// What it is called in the bucket, if a node can have that name at all.
    fn name(&self) -> Option<String> {
        let fits = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_');
        (self.node.len() <= 64 && self.node.bytes().all(fits))
            .then(|| format!("{}/{}", self.node, self.number))
    }

    fn from_name(name: &str) -> Option<Self> {
        let (node, number) = name.rsplit_once('/')?;
        Some(Self { node: node.to_string(), number: number.parse().ok()? })
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.node, self.number)
    }
}

/// All there is to know about a task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    /// The node that runs it, as clients are told about nodes.
    pub who: Value,
    /// The task, as clients are told about tasks.
    pub task: Value,
    /// When this was so.
    at_ms: u64,
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

impl Record {
    pub fn id(&self) -> String {
        format!("{}:{}", self.node(), self.task["id"])
    }

    pub fn node(&self) -> &str {
        self.task["node"].as_str().unwrap_or_default()
    }

    pub fn action(&self) -> &str {
        self.task["action"].as_str().unwrap_or_default()
    }

    fn is_silent(&self) -> bool {
        now_ms().saturating_sub(self.at_ms) > SILENCE.as_millis() as u64
    }

    fn done(mut self, result: Result<Value>) -> Self {
        (self.at_ms, self.completed) = (now_ms(), true);
        match result {
            Ok(response) => self.response = Some(response),
            Err(error) => self.error = serde_json::to_value(describe(&error)).ok(),
        }
        // As in Elasticsearch, where only the status tells of an end that
        // came early.
        if let Some(cancelled) = self.task.get_mut("cancelled") {
            *cancelled = false.into();
        }
        self
    }

    /// The task of a node that has stopped without another word.
    fn left_behind(self) -> Self {
        let at_ms = self.at_ms;
        let reason = format!("node [{}] has stopped before the task was done", self.node());
        let done = self.done(Err(Problem::new(500, "node_closed_exception", reason).into()));
        Self { at_ms, ..done }
    }
}

/// What has been asked for another node to do with its task.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Speed {
    at_ms: u64,
    /// Documents per second, if there is to be a limit.
    per_second: Option<f32>,
}

impl Node {
    /// A task of this node as it is now.
    pub(crate) fn record(&self, task: &Task) -> Record {
        Record {
            who: who(self),
            task: task.describe(true),
            at_ms: now_ms(),
            completed: false,
            response: None,
            error: None,
        }
    }

    /// Has a task go on by itself and returns its id, by which every node can
    /// tell how it is doing, and later what has come of it.
    pub(crate) async fn in_background<F>(&self, task: Registered, work: F) -> Result<String>
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        let id = Id { node: self.identity.id.clone(), number: task.number };
        let name = id.name().ok_or_else(|| Error::internal("a node with an odd id"))?;
        self.leave(RUNNING, &name, &self.record(&task)).await?;
        let node = self.clone();
        tokio::spawn(async move {
            let work = tokio::spawn(work);
            let result = tokio::select! {
                result = work => result.map_err(Error::internal).and_then(|result| result),
                never = node.keep_telling(&name, &task) => match never {},
            };
            task.settling.store(true, Ordering::Release);
            let record = node.record(&task).done(result);
            node.settle(&name, &record).await;
        });
        Ok(id.to_string())
    }

    async fn leave(&self, place: &str, name: &str, what: &impl Serialize) -> Result<()> {
        let bytes = serde_json::to_vec(what).map_err(Error::internal)?;
        self.storage.put(&format!("{place}{name}"), bytes.into()).await
    }

    async fn look<T: serde::de::DeserializeOwned>(&self, place: &str, name: &str) -> Result<Option<T>> {
        let found = self.storage.get(&format!("{place}{name}")).await?;
        found.map(|bytes| serde_json::from_slice(&bytes).map_err(Error::internal)).transpose()
    }

    async fn keep_telling(&self, name: &str, task: &Task) -> std::convert::Infallible {
        let mut speed = None;
        loop {
            tokio::time::sleep(BEAT).await;
            if let Err(error) = self.leave(RUNNING, name, &self.record(task)).await {
                tracing::warn!(task = task.id, %error, "could not tell how a task is doing");
            }
            if matches!(self.look::<Value>(CANCEL, name).await, Ok(Some(_))) {
                task.cancel(BY_REQUEST);
            }
            if let Ok(Some(asked)) = self.look::<Speed>(SPEED, name).await
                && speed.as_ref() != Some(&asked)
            {
                task.progress.rethrottle(asked.per_second.unwrap_or(f32::INFINITY));
                speed = Some(asked);
            }
        }
    }

    /// Leaves the result of a task where its record was.
    async fn settle(&self, name: &str, record: &Record) {
        for attempt in 1..=TRIES {
            // First the entry by which it is going to be removed.
            let ended = format!("{:015}-{name}", record.at_ms);
            let left = async {
                self.leave(ENDED, &ended, &json!({})).await?;
                self.leave(DONE, name, record).await
            };
            match left.await {
                Ok(()) => break,
                Err(error) => tracing::warn!(task = name, %error, "could not keep the result of a task"),
            }
            if attempt == TRIES {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1) * attempt).await;
        }
        self.forget(name).await;
    }

    /// Removes what was only of use while a task was running.
    async fn forget(&self, name: &str) {
        let keys = [RUNNING, CANCEL, SPEED].map(|place| format!("{place}{name}"));
        if let Err(error) = self.storage.delete_all(keys.to_vec()).await {
            tracing::warn!(task = name, %error, "could not remove the record of a task");
        }
    }

    /// A task of any node, running or done.
    pub(crate) async fn find_task(&self, id: &Id) -> Result<Option<Record>> {
        if id.node == self.identity.id
            && let Some(task) = self.tasks.get(id.number)
        {
            if !task.settling.load(Ordering::Acquire) {
                return Ok(Some(self.record(&task)));
            }
            // Other nodes may have seen its result already.
            task.until_ended().await;
        }
        let Some(name) = id.name() else { return Ok(None) };
        // In this order, or it could be done in between and be missed.
        let running: Option<Record> = self.look(RUNNING, &name).await?;
        if let Some(done) = self.look(DONE, &name).await? {
            return Ok(Some(done));
        }
        Ok(running.map(|record| if record.is_silent() { record.left_behind() } else { record }))
    }

    /// Waits for a task to be done, but no longer than `most`. `None` if
    /// there is no such task.
    pub(crate) async fn await_task(&self, id: &Id, most: Duration) -> Result<Option<Record>> {
        let end = Instant::now() + most;
        let mut last: Option<Record> = None;
        loop {
            let Some(record) = self.find_task(id).await? else {
                // One that somebody else has waited for leaves nothing.
                return Ok(last.map(|record| Record { completed: true, ..record }));
            };
            if record.completed {
                return Ok(Some(record));
            }
            let waits = async {
                match self.tasks.get(id.number).filter(|_| id.node == self.identity.id) {
                    Some(task) => task.until_ended().await,
                    None => tokio::time::sleep(LOOK).await,
                }
            };
            tokio::select! {
                () = waits => last = Some(record),
                () = self.tasks.until_stopping(), if id.node != self.identity.id => {
                    return Err(Error::Unavailable("the node is shutting down".into()));
                }
                () = tokio::time::sleep_until(end) => {
                    let text = crate::units::time_text(most.as_nanos());
                    let reason = format!("timed out after [{text}/{}ms]", most.as_millis());
                    let problem = Problem::new(429, "timeout_exception", reason);
                    return Err(problem.with("timed_out", json!(true)).into());
                }
            }
        }
    }

    /// Tasks that other nodes run for nobody in particular.
    pub(crate) async fn tasks_of_others(&self) -> Result<Vec<Record>> {
        let own = format!("{RUNNING}{}/", self.identity.id);
        let found = self.storage.list(RUNNING.trim_end_matches('/'), None).await?;
        let names = found.into_iter().map(|object| object.path).filter(|path| !path.starts_with(&own));
        let records = futures::stream::iter(names.collect::<Vec<_>>())
            .map(async |path| self.look::<Record>("", &path).await)
            .buffered(READS)
            .collect::<Vec<_>>()
            .await;
        let mut running = Vec::new();
        for record in records {
            running.extend(record?.filter(|record| !record.is_silent()));
        }
        Ok(running)
    }

    /// Has a task end early. `None` if it is not running.
    pub(crate) async fn cancel_task(&self, id: &Id) -> Result<Option<Record>> {
        if id.node == self.identity.id {
            return Ok(self.tasks.get(id.number).map(|task| {
                task.cancel(BY_REQUEST);
                self.record(&task)
            }));
        }
        let Some(mut record) = self.find_task(id).await?.filter(|record| !record.completed) else {
            return Ok(None);
        };
        if let Some(name) = id.name() {
            self.leave(CANCEL, &name, &json!({ "at_ms": now_ms() })).await?;
        }
        record.task["cancelled"] = true.into();
        Ok(Some(record))
    }

    /// Changes how fast a task goes. `None` if there is none that goes
    /// through documents.
    pub(crate) async fn rethrottle_task(&self, id: &Id, per_second: f32) -> Result<Option<Record>> {
        if id.node == self.identity.id {
            let task = self.tasks.get(id.number).filter(|task| task.progress.rethrottle(per_second));
            return Ok(task.map(|task| self.record(&task)));
        }
        let running = self.find_task(id).await?.filter(|record| !record.completed);
        let has_speed = |record: &Record| !record.task["status"]["requests_per_second"].is_null();
        let Some(mut record) = running.filter(has_speed) else { return Ok(None) };
        if let Some(name) = id.name() {
            let per_second = per_second.is_finite().then_some(per_second);
            self.leave(SPEED, &name, &Speed { at_ms: now_ms(), per_second }).await?;
        }
        record.task["status"]["requests_per_second"] = crate::by_query::speed(per_second);
        Ok(Some(record))
    }

    /// Removes results that are old or too many, and ends the tasks of nodes
    /// that have stopped.
    pub(crate) async fn sweep_tasks(&self) -> Result<()> {
        self.sweep_tasks_at(now_ms(), MAX_KEPT).await
    }

    async fn sweep_tasks_at(&self, now_ms: u64, most: usize) -> Result<()> {
        for object in self.storage.list(RUNNING.trim_end_matches('/'), None).await? {
            let Some(name) = object.path.strip_prefix(RUNNING) else { continue };
            let own = Id::from_name(name).is_some_and(|id| id.node == self.identity.id);
            match self.look::<Record>(RUNNING, name).await? {
                Some(record) if !own && record.is_silent() => match self.look::<Record>(DONE, name).await? {
                    Some(_) => self.forget(name).await,
                    None => self.settle(name, &record.left_behind()).await,
                },
                _ => {}
            }
        }
        // What was left for a task that ended at that moment. It was running
        // when that was written, so if it is not now it never will be.
        for place in [CANCEL, SPEED] {
            for object in self.storage.list(place.trim_end_matches('/'), None).await? {
                let Some(name) = object.path.strip_prefix(place) else { continue };
                if self.look::<Record>(RUNNING, name).await?.is_none() {
                    self.storage.delete(&object.path).await?;
                }
            }
        }
        // Their names begin with the time, so the oldest come first.
        let ended = self.storage.list(ENDED.trim_end_matches('/'), None).await?;
        let too_many = ended.len().saturating_sub(most);
        let mut old = Vec::new();
        for (n, object) in ended.into_iter().enumerate() {
            let entry = object.path.strip_prefix(ENDED).and_then(|entry| entry.split_once('-'));
            let Some((at_ms, name)) = entry else { continue };
            let age = now_ms.saturating_sub(at_ms.parse().unwrap_or(0));
            if n < too_many || age > KEPT_FOR.as_millis() as u64 {
                old.push(format!("{DONE}{name}"));
                old.push(object.path.clone());
            }
        }
        if !old.is_empty() {
            self.storage.delete_all(old).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::NodeConfig;
    use crate::tasks::{About, Silent};

    fn about() -> About {
        About { action: "a", description: "b".into(), cancellable: true, opaque_id: None }
    }

    #[test]
    fn ids() {
        assert_eq!(Id::read("a:1").unwrap().to_string(), "a:1");
        for bad in ["foo", ":1", "a:x", "a:-1", ""] {
            assert!(Id::read(bad).unwrap_err().to_string().contains("malformed"), "{bad}");
        }
        assert_eq!(Id::read("../x:1").unwrap().name(), None);
        assert_eq!(Id::from_name("a-b/3"), Some(Id { node: "a-b".into(), number: 3 }));
    }

    #[tokio::test]
    async fn results_are_kept_for_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(NodeConfig::in_memory(dir.path())).unwrap();
        let mut ids = Vec::new();
        for n in 0..3 {
            let task = node.tasks.begin(&node.identity.id, about(), Arc::new(Silent)).unwrap();
            let work = async move { if n == 2 { Err(Error::invalid("no")) } else { Ok(json!(n)) } };
            ids.push(Id::read(&node.in_background(task, work).await.unwrap()).unwrap());
            let done = node.await_task(&ids[n], Duration::from_secs(9)).await.unwrap().unwrap();
            assert_eq!((done.completed, done.response), (true, (n < 2).then(|| json!(n))));
            assert_eq!(done.error.is_some(), n == 2);
        }
        let kept = async || {
            let found = futures::future::join_all(ids.iter().map(|id| node.find_task(id))).await;
            found.into_iter().filter(|found| found.as_ref().unwrap().is_some()).count()
        };
        // The first ended just when others wanted something of it.
        for place in [CANCEL, SPEED] {
            let key = format!("{place}{}", ids[0].name().unwrap());
            node.storage.put(&key, "{}".into()).await.unwrap();
        }
        node.sweep_tasks_at(now_ms(), 2).await.unwrap();
        for place in [CANCEL, SPEED] {
            assert!(node.storage.list(place.trim_end_matches('/'), None).await.unwrap().is_empty());
        }
        assert_eq!((kept().await, node.find_task(&ids[0]).await.unwrap().is_none()), (2, true));
        node.sweep_tasks_at(now_ms() + 8 * 86_400_000, 2).await.unwrap();
        assert_eq!((kept().await, node.storage.list("system/tasks", None).await.unwrap().len()), (0, 0));
    }

    #[tokio::test]
    async fn a_node_that_falls_silent_has_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(NodeConfig::in_memory(dir.path())).unwrap();
        let task = node.tasks.unlisted("other", about(), Arc::new(Silent));
        let mut record = node.record(&task);
        node.leave(RUNNING, "other/1", &record).await.unwrap();
        let id = Id::read("other:1").unwrap();
        assert!(!node.find_task(&id).await.unwrap().unwrap().completed);
        assert_eq!(node.tasks_of_others().await.unwrap()[0].id(), "other:1");
        assert_eq!(node.cancel_task(&id).await.unwrap().unwrap().task["cancelled"], true);

        record.at_ms -= 61_000;
        node.leave(RUNNING, "other/1", &record).await.unwrap();
        assert!(node.tasks_of_others().await.unwrap().is_empty());
        assert!(node.cancel_task(&id).await.unwrap().is_none());
        for _ in 0..2 {
            let found = node.find_task(&id).await.unwrap().unwrap();
            assert_eq!(
                (found.completed, &found.error.unwrap()["type"]),
                (true, &json!("node_closed_exception"))
            );
            node.sweep_tasks().await.unwrap();
        }
        assert_eq!(node.storage.list("system/tasks", None).await.unwrap().len(), 2);
    }
}
