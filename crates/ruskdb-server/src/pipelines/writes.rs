//! Documents on their way through pipelines to an index.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ruskdb_common::{Error, IndexConfig, Problem, Result, java_text};
use ruskdb_ingest::{Action, Condition, DocInput, Finish, Finished, NewRouting, Unfinished, Upsert};
use ruskdb_pipeline::{
    CIRCULAR, Document, FailedAt, Flow, MAX_TIME, Pipeline, PipelineCounters, Pipelines as _, Run, Value,
    read, write_map,
};

use super::{Book, Waiting, Workshop, timestamp};
use crate::Node;
use crate::api::{Operation, check_id, describe, validation_failed};
use crate::streams::LogStreams;
use crate::templates::Templates;

/// How old may be what is known of the settings of an index. Each write
/// learns of changes that were made through another node, so this is about
/// the first one after a while.
const SETTINGS_KNOWN_FOR: Duration = Duration::from_secs(60);

/// What stands for no pipeline.
const NONE: &str = "_none";

/// As a version, that it is of no concern.
pub(crate) const ANY_VERSION: i64 = -3;

/// The pipelines that an index has for whatever is written to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Own {
    /// Unless the request names another one.
    pub usual: Option<String>,
    /// After that.
    pub last: Option<String>,
}

/// What a trial has in place of what is stored.
#[derive(Debug, Default)]
pub(crate) struct Instead {
    pub pipelines: Arc<HashMap<String, Arc<Pipeline>>>,
    /// All templates there are then. Every index is taken for a new one.
    pub templates: Option<Templates>,
}

/// The pipelines that are still to run over a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    first: Option<String>,
    last: Option<String>,
}

fn unless_none(id: &str) -> Option<String> {
    (id != NONE).then(|| id.to_string())
}

impl Own {
    pub(crate) fn of(config: &IndexConfig) -> Self {
        let named = |name: &str| config.settings.get(name).and_then(|id| unless_none(&java_text(id)));
        Self { usual: named("default_pipeline"), last: named("final_pipeline") }
    }

    /// What is to run over a document that comes with a request which may ask
    /// for a pipeline itself.
    pub fn plan(&self, asked: Option<&str>, input: &DocInput) -> Plan {
        let first = |asked: Option<&str>| asked.map_or_else(|| self.usual.clone(), unless_none);
        let last = self.last.clone();
        match &input.action {
            Action::Index | Action::Create => Plan { first: first(asked), last },
            // Of an update they get what it may insert. For changes that
            // make a document the request has no say, in Elasticsearch.
            Action::Update(update) => match update.upsert {
                Upsert::No => Plan::default(),
                Upsert::Changes => Plan { first: first(None), last },
                Upsert::Document(_) => Plan { first: first(asked), last },
            },
            Action::Delete => Plan::default(),
        }
    }
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The next one, and whether it is the last.
    fn next(&mut self) -> Option<(String, bool)> {
        self.first.take().map(|id| (id, false)).or_else(|| Some((self.last.take()?, true)))
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        self.first.iter().chain(&self.last).map(String::as_str)
    }
}

/// A document that a request wants written.
#[derive(Debug)]
pub(crate) struct Sent {
    /// The index, the alias or the data stream it is for.
    pub name: String,
    pub input: DocInput,
    pub plan: Plan,
}

/// The same after the pipelines, which may have changed all of it.
#[derive(Debug)]
pub(crate) struct Arrived {
    pub name: String,
    pub input: DocInput,
    /// The pipelines that ran, without those that others called.
    pub executed: Vec<String>,
    pub end: End,
}

#[derive(Debug)]
pub(crate) enum End {
    Write,
    /// It is not to be written, and that is fine.
    Drop,
    /// The document is as it was sent.
    Fail(Failure),
}

/// Why a document did not make it.
#[derive(Debug)]
pub(crate) struct Failure {
    pub error: Error,
    pub at: Option<FailedAt>,
}

/// A document between two pipelines.
struct Moving {
    /// Its number among those of the request.
    place: usize,
    name: String,
    input: DocInput,
    plan: Plan,
    executed: Vec<String>,
    /// The names it was to be written to so far.
    names: Vec<String>,
    /// Once it has been read.
    document: Option<Document>,
    /// What it was read from, for when it fails.
    original: Option<String>,
    failed_at: Option<FailedAt>,
    /// Those of the pipeline that ran first.
    counters: Option<Arc<PipelineCounters>>,
    counting: Option<Counting>,
}

/// Counts a document while pipelines run over it.
struct Counting {
    workshop: Arc<Workshop>,
    started: Instant,
    failed: bool,
}

impl Counting {
    fn start(workshop: &Arc<Workshop>) -> Self {
        Self { workshop: workshop.clone(), started: workshop.stats.all.start(), failed: false }
    }
}

impl Drop for Counting {
    fn drop(&mut self) {
        self.workshop.stats.all.end(self.started, self.failed);
    }
}

/// How a document leaves the pipelines it was given.
enum Way {
    Done,
    Dropped,
    /// It is for another index now, which may have pipelines of its own.
    Moved,
}

fn illegal_state(reason: String) -> Problem {
    Problem::new(500, "illegal_state_exception", reason)
}

fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

impl Moving {
    fn new(place: usize, sent: Sent) -> Self {
        Self {
            place,
            names: vec![sent.name.clone()],
            name: sent.name,
            input: sent.input,
            plan: sent.plan,
            executed: Vec::new(),
            document: None,
            original: None,
            failed_at: None,
            counters: None,
            counting: None,
        }
    }

    /// What pipelines are to see of it.
    fn text(&mut self) -> &mut String {
        match &mut self.input.action {
            Action::Update(update) => match &mut update.upsert {
                Upsert::Document(raw) => raw,
                _ => &mut self.input.raw,
            },
            _ => &mut self.input.raw,
        }
    }

    fn read(&mut self, now: &str) -> Result<Document, Problem> {
        let raw = std::mem::take(self.text());
        let source = read(&raw).map_err(|why| why.of(&raw));
        let is_empty = raw.trim_ascii().is_empty();
        self.original = Some(raw);
        let source = match source? {
            Value::Map(source) => source,
            Value::Null if is_empty => {
                return Err(Problem::bad("parse_exception", "request body is required"));
            }
            _ => return Err(illegal("a document has to be an object")),
        };
        let mut document = Document::new(&self.name, self.input.id.as_deref(), source)?;
        let (version, kind) = match self.input.condition {
            Some(Condition::External { version, or_equal }) => (
                i64::try_from(version).unwrap_or(i64::MAX),
                if or_equal { "external_gte" } else { "external" },
            ),
            _ => (ANY_VERSION, "internal"),
        };
        document.set_meta("_version", Value::Long(version))?;
        document.set_meta("_version_type", kind.into())?;
        // For an update that says where the document is, not what it is to be
        // kept with.
        let is_update = matches!(self.input.action, Action::Update(_));
        if let Some(routing) = self.input.routing.as_ref().filter(|_| !is_update) {
            document.set_meta("_routing", routing.as_str().into())?;
        }
        document.ingest.insert("timestamp".into(), now.into());
        Ok(document)
    }

    /// Runs the pipelines it is planned for, until one of them sends it
    /// elsewhere.
    fn advance(&mut self, run: &mut Run, book: &Book, now: &str) -> Result<Way, Problem> {
        while let Some((id, is_last)) = self.plan.next() {
            let pipeline = book.find(&id)?;
            let pipeline =
                pipeline.ok_or_else(|| illegal(format!("pipeline with id [{id}] does not exist")))?;
            if self.counters.is_none()
                && let Some(counters) = &pipeline.counters
            {
                counters.taken.fetch_add(self.text().len() as u64, Relaxed);
                self.counters = Some(counters.clone());
            }
            let mut document = match self.document.take() {
                Some(document) => document,
                None => self.read(now)?,
            };
            let flow = run.pipeline(&pipeline, &mut document).map_err(|why| {
                self.failed_at = run.failed_at();
                if why.reason != CIRCULAR {
                    return why;
                }
                self.failed_at = self.failed_at.take().map(|at| FailedAt { kind: None, tag: None, ..at });
                self.no_source(&id).because(why)
            })?;
            if flow == Flow::Drop {
                return Ok(Way::Dropped);
            }
            let name = document.meta_text("_index").map(str::to_string);
            let name = name.ok_or_else(|| illegal("a pipeline has removed the [_index] of the document"))?;
            self.document = Some(document);
            self.executed.push(id.clone());
            if name != self.name {
                self.moves(name, &id, is_last, &book.logs).inspect_err(|_| {
                    self.failed_at = Some(FailedAt { kind: None, tag: None, trace: vec![id.clone()] });
                })?;
                return Ok(Way::Moved);
            }
        }
        Ok(Way::Done)
    }

    /// A script has made something of it that cannot be written down.
    fn no_source(&self, pipeline: &str) -> Problem {
        let (name, id) = (&self.name, self.input.id.as_deref().unwrap_or("null"));
        illegal(format!(
            "Failed to generate the source document for ingest pipeline [{pipeline}] for document [{name}/{id}]"
        ))
    }

    /// Notes that a pipeline has chosen another index.
    fn moves(
        &mut self,
        name: String,
        pipeline: &str,
        is_last: bool,
        logs: &LogStreams,
    ) -> Result<(), Problem> {
        let id = self.input.id.as_deref().unwrap_or("null");
        if is_last {
            return Err(illegal_state(format!(
                "final pipeline [{pipeline}] can't change the target index (from [{}] to [{name}]) for document \
                 [{id}]",
                self.name
            )));
        }
        if let Some(stream) = logs.parent_of(&name)
            && !self.names.iter().any(|before| before == stream)
        {
            return Err(illegal(format!(
                "Pipeline [{pipeline}] can't change the target index (from [{}] to [{stream}] child stream \
                 [{name}]) History: [{}]",
                self.name,
                self.names.join(", ")
            )));
        }
        let known = self.names.contains(&name);
        self.names.push(name.clone());
        if known {
            return Err(illegal_state(format!(
                "index cycle detected while processing pipeline [{pipeline}] for document [{id}]: [{}]",
                self.names.join(", ")
            )));
        }
        self.name = name;
        Ok(())
    }

    /// Takes over what the pipelines have made of it.
    fn finish(&mut self, run: &mut Run) -> Result<(), Problem> {
        let Some(document) = self.document.take() else { return Ok(()) };
        let mut text = String::with_capacity(document.size() / 2);
        write_map(document.source(), &mut text);
        run.keep(text.len())?;
        if let Some(counters) = &self.counters {
            counters.made.fetch_add(text.len() as u64, Relaxed);
        }
        *self.text() = text;
        // An update is about the document it was about.
        if let Action::Update(update) = &mut self.input.action {
            self.name.clone_from(&self.names[0]);
            update.insert_if = condition(&document, None)?;
            // One that is there is changed by them only if they are changes.
            if update.upsert == Upsert::Changes
                && let Some(routing) = document.meta_text("_routing").filter(|routing| !routing.is_empty())
            {
                update.routing = NewRouting::Given(routing.to_string());
            }
            return Ok(());
        }
        let input = &mut self.input;
        // Pipelines are not told of those that the request has chosen.
        if let Some(Value::Map(templates)) = document.meta().get("_dynamic_templates") {
            let chosen = templates.iter().map(|(path, name)| (path.to_string(), name.show()));
            input.templates.extend(chosen);
        }
        input.id = document.meta_text("_id").map(str::to_string);
        input.routing =
            document.meta_text("_routing").filter(|routing| !routing.is_empty()).map(str::to_string);
        let operation = match input.action {
            Action::Create => Operation::Create,
            _ => Operation::Index,
        };
        let mut problems = Vec::new();
        check_id(input.id.as_deref(), operation, &mut problems).map_err(|error| describe(&error))?;
        if !problems.is_empty() {
            return Err(describe(&validation_failed(&problems)));
        }
        // Whatever it is to replace, there is no document with a new id.
        input.condition = match input.id {
            Some(_) => condition(&document, input.condition)?,
            None => None,
        };
        Ok(())
    }

    fn arrive(self, end: End) -> (usize, Arrived) {
        (self.place, Arrived { name: self.name, input: self.input, executed: self.executed, end })
    }

    fn fail(mut self, error: Error) -> (usize, Arrived) {
        if let Some(counting) = &mut self.counting {
            counting.failed = true;
        }
        if let Some(original) = self.original.take() {
            *self.text() = original;
        }
        let failure = Failure { error, at: self.failed_at.take() };
        self.arrive(End::Fail(failure))
    }
}

/// The condition that a document says it is to be written on. `before` is
/// that of the request.
fn condition(document: &Document, before: Option<Condition>) -> Result<Option<Condition>, Problem> {
    let number = |name: &str| {
        let unsigned = |number: i64| {
            u64::try_from(number)
                .map_err(|_| illegal(format!("[{name}] must not be negative, but is [{number}]")))
        };
        document.meta_number(name).map(unsigned).transpose()
    };
    if let Some(seq_no) = number("_if_seq_no")? {
        let primary_term = number("_if_primary_term")?.unwrap_or(0);
        return Ok(Some(Condition::SeqNo { seq_no, primary_term }));
    }
    let given = document.meta_number("_version").unwrap_or(ANY_VERSION);
    let or_equal = match document.meta_text("_version_type") {
        Some("external") => Some(false),
        Some("external_gte") => Some(true),
        _ => None,
    };
    Ok(match (u64::try_from(given), or_equal) {
        (Ok(version), Some(or_equal)) => Some(Condition::External { version, or_equal }),
        (Ok(version), None) => Some(Condition::Current(version)),
        (Err(_), None) => before.filter(|before| matches!(before, Condition::SeqNo { .. })),
        (Err(_), Some(or_equal)) => {
            let kind = if or_equal { "EXTERNAL_GTE" } else { "EXTERNAL" };
            return Err(illegal(format!("illegal version value [{given}] for version type [{kind}]")));
        }
    })
}

/// Runs pipelines over documents one after the other. Returns those that are
/// done, and those that go on to another index. `alone` is for a document
/// that has all the time and room for itself.
fn run_all(
    moving: Vec<Moving>,
    alone: bool,
    book: &Book,
    until: Instant,
    gone: Arc<AtomicBool>,
) -> (Vec<(usize, Arrived)>, Vec<Moving>) {
    let now = timestamp();
    let mut run = Run::new(book, &book.scripts).until(until).cancelled_by(gone);
    let (mut arrived, mut on) = (Vec::with_capacity(moving.len()), Vec::new());
    for mut document in moving {
        document.counting.get_or_insert_with(|| Counting::start(&book.workshop));
        let end = match run.check().and_then(|()| document.advance(&mut run, book, &now)) {
            Ok(Way::Moved) => {
                on.push(document);
                continue;
            }
            Ok(Way::Done) => document.finish(&mut run).map(|()| End::Write),
            Ok(Way::Dropped) => Ok(End::Drop),
            Err(why) => Err(why),
        };
        arrived.push(match end {
            Ok(end) => document.arrive(end),
            // With fewer others it may get through.
            Err(why) if run.is_spent() && !alone => {
                document.fail(Problem::new(429, "es_rejected_execution_exception", why.reason).into())
            }
            Err(why) => document.fail(why.into()),
        });
    }
    (arrived, on)
}

impl Node {
    /// The pipelines of the index that a name to write to stands for. That
    /// it stands for none is no error yet: the pipeline that a request asks
    /// for may choose another name.
    pub(crate) async fn own_pipelines(&self, name: &str) -> Result<Own> {
        match self.destination(name, None, Own::of).await {
            Err(error) if describe(&error).status == 400 => Ok(Own::default()),
            own => own,
        }
    }

    /// Reads something of the index that a name to write to stands for. It
    /// may be that this index will be created by that; with other `templates`
    /// it always is.
    pub(crate) async fn destination<T>(
        &self,
        name: &str,
        templates: Option<&Templates>,
        read: impl Fn(&IndexConfig) -> T,
    ) -> Result<T> {
        let staleness = self.config.search.manifest_staleness;
        // An index is taken for one that these templates are to make. An
        // alias stands for the index it has.
        if let Some(templates) = templates
            && !self.metastore.is_alias(name, staleness).await?
        {
            return Ok(read(&templates.planned(name)?));
        }
        let mut to = self.metastore.index_to_write(name, false, staleness).await?.into_owned();
        let goes_on = |within: &ruskdb_metastore::names::Within| within.rollover_on_write && !within.direct;
        if !to.within.as_ref().is_some_and(goes_on) {
            match self.metastore.manifest(&to.index, SETTINGS_KNOWN_FOR).await {
                Ok(manifest) => return Ok(read(&manifest.config)),
                Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
            // As when it is about to be created.
            to = self.metastore.index_to_write(name, false, Duration::ZERO).await?.into_owned();
            if let Some(manifest) = self.metastore.cached(&to.index).filter(|manifest| !manifest.deleted) {
                return Ok(read(&manifest.config));
            }
        }
        let config = match &to.within {
            Some(within) => self.next_index_of(&within.stream).await?,
            None => self.templates().await?.planned(&to.index)?,
        };
        Ok(read(&config))
    }

    /// Takes documents through the pipelines planned for them. The answer has
    /// them in the same order. Those without a plan are not touched.
    pub(crate) async fn through_pipelines(&self, sent: Vec<Sent>) -> Result<Vec<Arrived>> {
        self.through_pipelines_with(sent, &Instead::default()).await
    }

    pub(crate) async fn through_pipelines_with(
        &self,
        sent: Vec<Sent>,
        instead: &Instead,
    ) -> Result<Vec<Arrived>> {
        let mut arrived: Vec<Option<Arrived>> = Vec::with_capacity(sent.len());
        let mut moving = Vec::new();
        for (place, sent) in sent.into_iter().enumerate() {
            if sent.plan.is_empty() {
                let Sent { name, input, .. } = sent;
                arrived.push(Some(Arrived { name, input, executed: Vec::new(), end: End::Write }));
            } else {
                arrived.push(None);
                moving.push(Moving::new(place, sent));
            }
        }
        let until = Instant::now() + MAX_TIME;
        let alone = moving.len() == 1;
        let waiting = Waiting::default();
        while !moving.is_empty() {
            let names = moving.iter().flat_map(|document| document.plan.names());
            let stored = names.filter(|name| !instead.pipelines.contains_key(*name));
            let book = Book { instead: instead.pipelines.clone(), ..self.book(stored).await? };
            let gone = waiting.gone();
            let running = tokio::task::spawn_blocking(move || run_all(moving, alone, &book, until, gone));
            let (done, on) = running.await.map_err(Error::internal)?;
            done.into_iter().for_each(|(place, document)| arrived[place] = Some(document));
            moving = Vec::with_capacity(on.len());
            let mut known: HashMap<String, Result<Own>> = HashMap::new();
            for mut document in on {
                if !known.contains_key(&document.name) {
                    let own = self.destination(&document.name, instead.templates.as_ref(), Own::of).await;
                    known.insert(document.name.clone(), own);
                }
                let own = match &known[&document.name] {
                    Ok(own) => own,
                    Err(error) => {
                        let (place, failed) = document.fail(error.clone());
                        arrived[place] = Some(failed);
                        continue;
                    }
                };
                // Only one that was sent there on purpose starts anew.
                let rerouted = document.document.as_mut().is_some_and(|it| std::mem::take(&mut it.rerouted));
                document.plan =
                    Plan { first: own.usual.clone().filter(|_| rerouted), last: own.last.clone() };
                moving.push(document);
            }
        }
        let lost = || Error::internal("a document was lost between pipelines");
        arrived.into_iter().map(|document| document.ok_or_else(lost)).collect()
    }

    /// What the pipelines of an index do to every document that an update
    /// leaves there. None if it has no pipelines.
    pub(crate) async fn finish_updates(&self, name: &str) -> Result<Option<Finishing>> {
        let known = |config: &IndexConfig| (Own::of(config), config.name.clone());
        let (own, index) = match self.destination(name, None, known).await {
            Err(error) if describe(&error).status == 400 => return Ok(None),
            known => known?,
        };
        let plan = own.plan(None, &DocInput::default());
        if plan.is_empty() {
            return Ok(None);
        }
        let book = self.book(plan.names()).await?;
        let last: Arc<Mutex<Option<(Unfinished, Finished)>>> = Arc::default();
        // An update may be worked out more than once, as when it brings new
        // fields. What has been done to the same document counts once.
        let known = last.clone();
        let finish = Finish::new(move |document| {
            if let Some((before, after)) = &*known.lock()
                && *before == document
            {
                return Ok(after.clone());
            }
            let Unfinished { id, routing, raw, .. } = document.clone();
            let input = DocInput { id: Some(id), routing, raw, ..DocInput::default() };
            let moving = Moving::new(0, Sent { name: index.clone(), input, plan: plan.clone() });
            let (arrived, _) = run_all(vec![moving], true, &book, Instant::now() + MAX_TIME, Arc::default());
            let after = match arrived.into_iter().next().map(|(_, document)| document) {
                Some(Arrived { end: End::Fail(failure), .. }) => return Err(failure.error),
                Some(Arrived { end: End::Drop, .. }) => Finished::Nothing,
                Some(Arrived { input: DocInput { id, raw, routing, condition, .. }, .. })
                    if id.as_ref() == Some(&document.id) =>
                {
                    Finished::Write { raw, routing, condition }
                }
                _ => Finished::Elsewhere,
            };
            *known.lock() = Some((document, after.clone()));
            Ok(after)
        });
        Ok(Some(Finishing { finish, last }))
    }
}

/// How what an update leaves goes through pipelines.
pub(crate) struct Finishing {
    pub finish: Finish,
    last: Arc<Mutex<Option<(Unfinished, Finished)>>>,
}

impl Finishing {
    /// The last document that was given to them, and what they made of it.
    pub fn last(&self) -> Option<(Unfinished, Finished)> {
        self.last.lock().take()
    }
}
