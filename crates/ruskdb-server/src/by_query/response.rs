//! How far an operation has come, and what has become of it.

use std::time::Duration;

use ruskdb_common::Problem;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::request::Kind;
use crate::units::time_text;

/// What was done with documents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Tally {
    pub total: u64,
    pub updated: u64,
    pub created: u64,
    pub deleted: u64,
    pub batches: u64,
    pub conflicts: u64,
    pub noops: u64,
}

impl Tally {
    pub fn add(&mut self, more: &Self) {
        self.total += more.total;
        self.updated += more.updated;
        self.created += more.created;
        self.deleted += more.deleted;
        self.batches += more.batches;
        self.conflicts += more.conflicts;
        self.noops += more.noops;
    }

    /// Documents that count towards the most there may be.
    pub fn succeeded(&self) -> u64 {
        self.updated + self.created + self.deleted
    }
}

/// A document that could not be written.
#[derive(Debug, Clone)]
pub(super) struct Failure {
    pub index: String,
    pub id: String,
    pub cause: Problem,
}

impl Failure {
    fn describe(&self) -> Value {
        let cause = serde_json::to_value(&self.cause).unwrap_or_default();
        json!({ "index": self.index, "id": self.id, "cause": cause, "status": self.cause.status })
    }
}

/// How an operation, or a slice of one, is doing.
#[derive(Debug, Clone, Default)]
pub(super) struct Status {
    pub slice: Option<u32>,
    pub tally: Tally,
    pub waited: Duration,
    pub waits_for: Duration,
    pub per_second: f32,
    pub cancelled: Option<&'static str>,
    pub slices: Vec<Status>,
}

/// Which of the counters are of interest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Of<'a> {
    /// All, as in the description of a task.
    Task,
    Kind(&'a Kind),
}

/// Documents per second as they are written, as short as they were: the next
/// `f64` has many more digits.
pub(crate) fn speed(per_second: f32) -> Value {
    match per_second.is_finite() {
        true => per_second.to_string().parse::<f64>().unwrap_or_default().into(),
        false => json!(-1.0),
    }
}

impl Status {
    pub fn describe(&self, of: Of<'_>) -> Map<String, Value> {
        self.write(of, false)
    }

    /// With `readable`, times are written as people read them as well.
    fn write(&self, of: Of<'_>, readable: bool) -> Map<String, Value> {
        let Tally { total, updated, created, deleted, batches, conflicts, noops } = self.tally;
        let mut out = Map::new();
        let mut put = |name: &str, value: Value| out.insert(name.to_string(), value);
        if let Some(slice) = self.slice {
            put("slice_id", slice.into());
        }
        put("total", total.into());
        if of != Of::Kind(&Kind::Delete) {
            put("updated", updated.into());
        }
        if matches!(of, Of::Task | Of::Kind(Kind::Copy(_))) {
            put("created", created.into());
        }
        put("deleted", deleted.into());
        put("batches", batches.into());
        put("version_conflicts", conflicts.into());
        put("noops", noops.into());
        // Whatever can be tried again has been, before it comes to this.
        put("retries", json!({ "bulk": 0, "search": 0 }));
        if readable {
            put("throttled", time_text(whole_millis(self.waited)).into());
        }
        put("throttled_millis", (self.waited.as_millis() as u64).into());
        put("requests_per_second", speed(self.per_second));
        if let Some(why) = self.cancelled {
            put("canceled", why.into());
        }
        if readable {
            put("throttled_until", time_text(whole_millis(self.waits_for)).into());
        }
        put("throttled_until_millis", (self.waits_for.as_millis() as u64).into());
        if !self.slices.is_empty() {
            let slices = self.slices.iter().map(|slice| slice.write(of, readable));
            put("slices", slices.collect::<Vec<_>>().into());
        }
        out
    }
}

fn whole_millis(time: Duration) -> u128 {
    time.as_millis() * 1_000_000
}

/// The outcome of an operation.
#[derive(Debug, Clone, Default)]
pub(crate) struct Response {
    pub(super) took: Duration,
    pub(super) timed_out: bool,
    pub(super) status: Status,
    pub(super) failures: Vec<Failure>,
}

impl Response {
    /// The worst that has happened to a document, as an HTTP status.
    pub fn http_status(&self) -> u16 {
        self.failures.iter().map(|failure| failure.cause.status).max().unwrap_or(200)
    }

    /// For the client that waits for it, or with everything, for one that
    /// asks for it later.
    pub fn describe(&self, kind: Option<&Kind>) -> impl Serialize + use<> {
        let mut out = Map::new();
        out.insert("took".into(), (self.took.as_millis() as u64).into());
        out.insert("timed_out".into(), self.timed_out.into());
        out.extend(match kind {
            Some(kind) => self.status.write(Of::Kind(kind), false),
            None => self.status.write(Of::Task, true),
        });
        let failures: Vec<Value> = self.failures.iter().map(Failure::describe).collect();
        out.insert("failures".into(), failures.into());
        out
    }
}
