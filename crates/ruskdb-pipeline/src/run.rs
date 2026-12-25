//! Runs pipelines over documents.

use std::collections::{HashMap, hash_map::Entry};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use ruskdb_common::{Problem, StoredScripts};
use ruskdb_script::{Asked, Context, Env};

use crate::document::Document;
use crate::error::{CIRCULAR, Result, first_reason, illegal};
use crate::pipeline::{Condition, Pipeline, Step};
use crate::value::{Value, read};

/// Pipelines that call each other, as in Elasticsearch.
const MOST_NESTED: usize = 100;
/// Processors inside processors, across pipelines. Each takes stack.
const MOST_DEEP: usize = 400;
/// How long all processors of one request may take.
pub const MAX_TIME: Duration = Duration::from_secs(30);
/// Bytes that the documents of one request may grow to while they are
/// waiting to be written, and that a simulation may keep.
pub const MAX_ROOM: usize = 512 << 20;

const CIRCLE: &str = "graph_structure_exception";

/// Finds pipelines by name.
pub trait Pipelines {
    fn find(&self, id: &str) -> Result<Option<Arc<Pipeline>>>;
}

/// How a processor leaves a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Next,
    /// It is not to be written.
    Drop,
}

/// Why a document did not make it, and at which processor.
#[derive(Debug)]
pub struct Failed {
    pub problem: Problem,
    at: Option<Box<FailedAt>>,
}

/// Where in the pipelines something went wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedAt {
    /// None if it was no processor.
    pub kind: Option<&'static str>,
    pub tag: Option<String>,
    /// The pipelines that were running, the innermost last.
    pub trace: Vec<String>,
}

impl From<Problem> for Failed {
    fn from(problem: Problem) -> Self {
        Failed { problem, at: None }
    }
}

/// One step of a run, for those who want to look on.
#[derive(Debug)]
pub struct Seen {
    pub kind: &'static str,
    pub tag: Option<String>,
    pub description: Option<String>,
    /// The condition, and whether it held.
    pub condition: Option<(String, bool)>,
    pub status: Status,
    pub error: Option<Problem>,
    /// The document behind it.
    pub document: Option<Document>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Success,
    Error,
    ErrorIgnored,
    Skipped,
    Dropped,
}

/// The run of the pipelines of one request.
pub struct Run<'r> {
    pipelines: &'r dyn Pipelines,
    scripts: &'r StoredScripts,
    until: Instant,
    /// Set when nobody waits any more, or when the time is up.
    cancelled: Arc<AtomicBool>,
    /// Scripts ready to run, by the address of what asks for them. That has
    /// to stay, or another one could take its place.
    ready: HashMap<*const Asked, (Arc<Asked>, Env)>,
    /// The document as conditions saw it last, with its number of changes.
    shown: Option<(u64, String)>,
    /// The names of the pipelines that are running, the innermost last.
    stack: Vec<String>,
    deep: usize,
    /// What ended the run for good. No handler may carry on.
    over: Option<Problem>,
    /// The same for the document at hand.
    spoilt: bool,
    /// Bytes left for what is kept, of so many.
    room: usize,
    most: usize,
    /// There was not enough of that.
    full: bool,
    failed_at: Option<FailedAt>,
    seen: Option<Vec<Seen>>,
}

impl<'r> Run<'r> {
    pub fn new(pipelines: &'r dyn Pipelines, scripts: &'r StoredScripts) -> Self {
        Run {
            pipelines,
            scripts,
            until: Instant::now() + MAX_TIME,
            cancelled: Arc::default(),
            ready: HashMap::new(),
            shown: None,
            stack: Vec::new(),
            deep: 0,
            over: None,
            spoilt: false,
            room: MAX_ROOM,
            most: MAX_ROOM,
            full: false,
            failed_at: None,
            seen: None,
        }
    }

    /// Takes away from the time that is left what others have used.
    pub fn until(mut self, until: Instant) -> Self {
        self.until = until;
        self
    }

    /// Keeps less than [`MAX_ROOM`].
    pub fn within(mut self, room: usize) -> Self {
        (self.room, self.most) = (room, room);
        self
    }

    /// Stops soon after the flag is set.
    pub fn cancelled_by(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancelled = flag;
        self
    }

    /// Runs one pipeline over a document. The flow is `Drop` if it is not to
    /// be written.
    pub fn pipeline(&mut self, pipeline: &Pipeline, document: &mut Document) -> Result<Flow> {
        self.stack.clear();
        self.shown = None;
        (self.spoilt, self.full) = (false, false);
        (document.rerouted, document.terminated) = (false, false);
        self.failed_at = None;
        let flow = self.whole(pipeline, document).map_err(|failed| {
            self.failed_at = failed.at.map(|at| *at);
            failed.problem
        });
        document.ingest.shift_remove("pipeline");
        flow
    }

    /// The same, and tells of every processor.
    pub fn watched(&mut self, pipeline: &Pipeline, document: &mut Document) -> (Vec<Seen>, Result<Flow>) {
        self.seen = Some(Vec::new());
        let flow = self.pipeline(pipeline, document);
        (self.seen.take().unwrap_or_default(), flow)
    }

    /// Where the last pipeline failed, if it did.
    pub fn failed_at(&mut self) -> Option<FailedAt> {
        self.failed_at.take()
    }

    /// Whether the last document has failed because all of them together were
    /// too much. That says nothing about this one.
    pub fn is_spent(&self) -> bool {
        self.full || self.over.is_some()
    }

    /// Fails once the documents that are kept take too much room.
    pub fn keep(&mut self, bytes: usize) -> Result<()> {
        match self.room.checked_sub(bytes) {
            Some(left) => {
                self.room = left;
                Ok(())
            }
            None => {
                // One that takes more than that alone always will.
                self.full = self.room < self.most;
                Err(illegal(format!(
                    "the documents of this request take more than {} MB; send fewer at once",
                    self.most >> 20
                )))
            }
        }
    }

    fn is_over(&self) -> bool {
        self.spoilt || self.over.is_some()
    }

    /// Fails for good when the time is up.
    pub fn check(&mut self) -> Result<()> {
        if let Some(over) = &self.over {
            return Err(over.clone());
        }
        let why = if self.cancelled.load(Relaxed) {
            "the request was cancelled".to_string()
        } else if Instant::now() > self.until {
            self.cancelled.store(true, Relaxed);
            format!(
                "the pipelines of this request have taken more than {} seconds; send fewer documents at once",
                MAX_TIME.as_secs()
            )
        } else {
            return Ok(());
        };
        let problem = illegal(why);
        self.over = Some(problem.clone());
        Err(problem)
    }

    /// Runs a pipeline by name, for a processor. None if there is no such
    /// pipeline.
    pub fn named(&mut self, id: &str, document: &mut Document) -> Result<Option<Flow>, Failed> {
        let Some(pipeline) = self.pipelines.find(id)? else { return Ok(None) };
        self.whole(&pipeline, document).map(Some)
    }

    /// Whether a pipeline by this name can be run now.
    pub fn may_run(&self, id: &str) -> Result<bool> {
        let there = self.pipelines.find(id)?.is_some();
        if there && self.stack.iter().any(|running| running == id) {
            return Err(crate::error::thrown(CIRCLE, format!("Cycle detected for pipeline: {id}")));
        }
        if self.stack.len() >= MOST_NESTED {
            return Err(crate::error::thrown(
                CIRCLE,
                format!("Too many nested pipelines. Cannot have more than {MOST_NESTED} nested pipelines"),
            ));
        }
        Ok(there)
    }

    /// Whether someone looks on. Elasticsearch words some errors otherwise
    /// then.
    pub fn is_watched(&self) -> bool {
        self.seen.is_some()
    }

    pub fn running(&self) -> Option<&str> {
        self.stack.last().map(String::as_str)
    }

    fn whole(&mut self, pipeline: &Pipeline, document: &mut Document) -> Result<Flow, Failed> {
        if document.is_done() {
            return Ok(Flow::Next);
        }
        let access = std::mem::replace(&mut document.access, pipeline.access);
        let before = document.ingest.insert("pipeline".into(), pipeline.id.as_str().into());
        self.stack.push(pipeline.id.clone());
        let started = pipeline.counters.as_ref().map(|counters| counters.all.start());
        let done = match self.steps(&pipeline.steps, document, false) {
            Err(failed) if !pipeline.on_failure.is_empty() => {
                self.handle(failed, &pipeline.on_failure, document)
            }
            done => done,
        };
        if let (Some(counters), Some(started)) = (&pipeline.counters, started) {
            counters.all.end(started, done.is_err());
        }
        self.stack.pop();
        document.access = access;
        if let Some(before) = before {
            document.ingest.insert("pipeline".into(), before);
        }
        // A pipeline ends just itself, another index ends all of them.
        document.terminated = false;
        done
    }

    /// Runs what is there for failures, which can learn what went wrong.
    fn handle(&mut self, failed: Failed, steps: &[Step], document: &mut Document) -> Result<Flow, Failed> {
        if self.is_over() {
            return Err(failed);
        }
        let text = |text: Option<&str>| text.map_or(Value::Null, Value::from);
        let at = failed.at.as_ref();
        let known = [
            ("on_failure_message", Value::Str(first_reason(&failed.problem))),
            ("on_failure_processor_type", text(at.and_then(|at| at.kind))),
            ("on_failure_processor_tag", text(at.and_then(|at| at.tag.as_deref()))),
            ("on_failure_pipeline", text(at.and_then(|at| at.trace.last()).map(String::as_str))),
        ];
        for (name, value) in known.clone() {
            document.ingest.insert(name.to_string(), value);
        }
        let done = self.steps(steps, document, true);
        for (name, _) in known {
            document.ingest.shift_remove(name);
        }
        done
    }

    /// Runs processors one after the other. Those that are there for failures
    /// all run, even if one of them ends the pipeline.
    fn steps(&mut self, steps: &[Step], document: &mut Document, handling: bool) -> Result<Flow, Failed> {
        self.deep += 1;
        let done = if self.deep > MOST_DEEP {
            Err(illegal("there are too many processors inside each other").into())
        } else {
            steps.iter().try_fold(Flow::Next, |flow, step| match flow {
                Flow::Next if handling || !document.is_done() => self.step(step, document),
                flow => Ok(flow),
            })
        };
        self.deep -= 1;
        done
    }

    /// Runs one processor, with its condition and what handles its failures.
    pub fn step(&mut self, step: &Step, document: &mut Document) -> Result<Flow, Failed> {
        self.check()?;
        if let Some(condition) = &step.condition {
            match self.holds(condition, document) {
                Ok(true) => {}
                Ok(false) => {
                    self.saw(step, Some(false), Status::Skipped, None, None)?;
                    return Ok(Flow::Next);
                }
                Err(problem) => {
                    self.saw(step, None, Status::Error, Some(&problem), None)?;
                    return Err(Failed { problem, at: Some(self.at("conditional", step)) });
                }
            }
        }
        let started = step.counter.as_ref().map(|counter| counter.start());
        // What a pipeline does is told by itself.
        let tells_itself = step.kind == "pipeline";
        let place = self.seen.as_ref().map_or(0, Vec::len);
        if tells_itself {
            self.saw(step, Some(true), Status::Success, None, None)?;
        }
        let done = step.what.run(document, self);
        if let (Some(counter), Some(started)) = (&step.counter, started) {
            counter.end(started, done.is_err());
        }
        let failed = match done {
            Ok(flow) => {
                let status = if flow == Flow::Drop { Status::Dropped } else { Status::Success };
                if !tells_itself {
                    let document = (flow != Flow::Drop).then_some(&*document);
                    self.saw(step, Some(true), status, None, document)?;
                }
                return Ok(flow);
            }
            Err(failed) => failed,
        };
        let ignored = step.ignore_failure && !self.is_over();
        let status = if ignored { Status::ErrorIgnored } else { Status::Error };
        // Of pipelines that call each other in a circle only that is told.
        let inner_told = tells_itself
            && failed.problem.kind != CIRCLE
            && self.seen.as_ref().is_some_and(|seen| seen.len() > place + 1);
        if !inner_told {
            if tells_itself && let Some(seen) = &mut self.seen {
                seen.truncate(place);
            }
            self.saw(step, Some(true), status, Some(&failed.problem), ignored.then_some(&*document))?;
        }
        if ignored {
            return Ok(Flow::Next);
        }
        // To those outside, a processor with a condition is a conditional
        // one, in Elasticsearch at least.
        let is_plain = step.condition.is_none() || !step.on_failure.is_empty() || self.seen.is_some();
        let kind = if is_plain { step.kind } else { "conditional" };
        let failed = Failed { at: Some(failed.at.unwrap_or_else(|| self.at(kind, step))), ..failed };
        match step.on_failure.as_slice() {
            [] => Err(failed),
            handler => self.handle(failed, handler, document),
        }
    }

    /// Where something goes wrong now.
    fn at(&self, kind: &'static str, step: &Step) -> Box<FailedAt> {
        Box::new(FailedAt { kind: Some(kind), tag: step.tag.clone(), trace: self.stack.clone() })
    }

    fn saw(
        &mut self,
        step: &Step,
        held: Option<bool>,
        status: Status,
        error: Option<&Problem>,
        document: Option<&Document>,
    ) -> Result<()> {
        let Some(seen) = &mut self.seen else { return Ok(()) };
        let condition = step.condition.as_ref().zip(held);
        seen.push(Seen {
            kind: step.kind,
            tag: step.tag.clone(),
            description: step.description.clone(),
            condition: condition.map(|(condition, held)| (condition.text.clone(), held)),
            status,
            error: error.cloned(),
            document: document.cloned(),
        });
        self.keep(256 + document.map_or(0, Document::size))
    }

    /// Tells those who look on that a processor had nothing to do, and that
    /// this is fine.
    pub fn excuse(&mut self, why: Problem, document: &Document) -> Result<()> {
        let Some(last) = self.seen.as_mut().and_then(|seen| seen.last_mut()) else { return Ok(()) };
        last.status = Status::ErrorIgnored;
        last.error = Some(why);
        last.document = Some(document.clone());
        self.keep(document.size())
    }

    // Scripts.

    fn holds(&mut self, condition: &Condition, document: &Document) -> Result<bool> {
        let changes = document.changes();
        let whole = match self.shown.take() {
            Some((seen, whole)) if seen == changes => whole,
            _ => document.whole(),
        };
        let env = self.env(&condition.script, Context::ProcessorConditional)?;
        let held = env.set_ctx(&whole).and_then(|()| env.run_bool());
        self.shown = Some((changes, whole));
        self.check()?;
        held.map_err(Problem::from)
    }

    /// Runs a script that may change the document.
    pub fn script(&mut self, script: &Arc<Asked>, document: &mut Document) -> Result<()> {
        let env = self.env(script, Context::Ingest)?;
        let done = env.set_ctx(&document.whole()).and_then(|()| env.run()).and_then(|_| env.ctx());
        self.check()?;
        let whole = done.map_err(|why| {
            let problem = Problem::from(why);
            if !CIRCULAR.starts_with(&first_reason(&problem)) {
                return problem;
            }
            // There is no document any more, so that nothing can go on.
            self.spoilt = true;
            illegal(CIRCULAR)
        })?;
        match read(&whole) {
            Ok(Value::Map(whole)) => document.replace(whole),
            _ => Err(illegal("the script made something of the document that is not one")),
        }
    }

    fn env(&mut self, asked: &Arc<Asked>, context: Context) -> Result<&mut Env> {
        let env = match self.ready.entry(Arc::as_ptr(asked)) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(place) => {
                let script = asked.compile(self.scripts, context)?;
                let env = script.env(&asked.params).cancelled_by(self.cancelled.clone());
                place.insert((asked.clone(), env))
            }
        };
        Ok(&mut env.1)
    }

    /// Does something without telling those who look on.
    pub fn unseen<T>(&mut self, what: impl FnOnce(&mut Self) -> T) -> T {
        let seen = self.seen.take();
        let done = what(self);
        self.seen = seen;
        done
    }
}
