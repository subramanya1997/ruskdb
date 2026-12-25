//! Failure stores: what a data stream could not take is kept in indexes of
//! its own, each document with the reason, so that nothing is lost and what
//! went wrong can be searched for.
//!
//! Whether a stream has such a store is only looked up once it has refused a
//! document. Those that are taken have nothing to do with this.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use ruskdb_common::{CURRENT_FORMAT, Error, IndexConfig, Mapping, Problem, Result, TIMESTAMP};
use ruskdb_ingest::{Action, DocInput, ItemResult, Outcome};
use ruskdb_metastore::{Backing, FailureOptions, Row, now_ms};
use ruskdb_pipeline::{FailedAt, read};
use ruskdb_split::instant;
use serde::Serialize;
use serde_json::json;
use serde_json::value::RawValue;

use super::{MAX_TRIES, name_today};
use crate::Node;
use crate::api::{EMPTY_ID, describe, settings};
use crate::cluster::KEEPS_FAILURES;

/// How often to look again when others change the same store.
const MAX_ROUNDS: usize = 5;

/// What the mapping of a failure store was made by. A later one may have
/// more fields.
const VERSION: &str = "1";

/// A document that was not taken.
#[derive(Debug)]
pub(crate) struct Refused {
    /// The name that the request had for the index, or the pipelines if it
    /// was not them that failed.
    pub asked: String,
    /// The one it was for in the end: of a data stream, of an alias, or of
    /// an index.
    pub name: String,
    pub input: DocInput,
    pub error: Error,
    /// The processor that failed, if it was one.
    pub at: Option<FailedAt>,
    /// Whether the error is that of this document alone. One that all share
    /// that were sent together is about none of them.
    pub own: bool,
}

/// What is to become of a document that was not taken, by the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fate {
    /// It would be the same next time: the mapping, a pipeline or somebody
    /// who has closed the index to documents does not want it. This is what
    /// failure stores are for.
    Keep,
    /// Nothing is wrong with it, or somebody else was faster. Whoever sent it
    /// has to know, as they may send it again.
    Return,
    /// It is the request that is wrong, and nothing about the document has
    /// been found out yet.
    Refuse,
}

/// The one place that says so for every error a write can end with. What is
/// kept is answered as if it had been written, so all that is not known to be
/// about the document goes back to the client.
pub(crate) fn fate_of(error: &Error, own: bool) -> Fate {
    match error {
        Error::InvalidRequest(why) if !own || why == EMPTY_ID => Fate::Refuse,
        Error::InvalidRequest(_) => Fate::Keep,
        Error::NotFound(_) | Error::AlreadyExists(_) | Error::Unauthorized(_) | Error::Forbidden(_) => {
            Fate::Refuse
        }
        Error::Conflict(_)
        | Error::Unavailable(_)
        | Error::Storage(_)
        | Error::Index(_)
        | Error::Internal(_) => Fate::Return,
        Error::Problem(problem) => match (problem.kind, problem.status) {
            // A block that somebody has set. The one that a full disk leads to
            // has another status, as it goes away.
            ("cluster_block_exception", 403) => Fate::Keep,
            (
                "action_request_validation_exception"
                | "index_closed_exception"
                | "resource_already_exists_exception"
                | "routing_missing_exception"
                | "security_exception",
                _,
            ) => Fate::Refuse,
            ("illegal_argument_exception", _) if problem.reason == EMPTY_ID => Fate::Refuse,
            // Those above, once they have been described.
            ("internal_exception" | "storage_exception", _) => Fate::Return,
            (_, 408 | 409 | 413 | 429 | 502..=504) => Fate::Return,
            (_, 401 | 403 | 404) => Fate::Refuse,
            _ if !own => Fate::Refuse,
            // A processor may fail with 500.
            _ => Fate::Keep,
        },
    }
}

/// Where a document that was not taken has ended up.
#[derive(Debug)]
pub(crate) enum Kept {
    /// It was for no data stream, or is not of a kind that is kept.
    No,
    /// The stream has no failure store.
    NotEnabled,
    /// In this index.
    In(String, ItemResult),
    /// Not there either, because of this.
    Failed(Error),
}

/// Where the failures of a data stream go.
#[derive(Clone)]
enum Store {
    None,
    NotEnabled,
    /// The data stream.
    Of(String),
    /// One that this document is to create.
    OfNew(String),
}

#[derive(Serialize)]
struct Failure<'a> {
    #[serde(rename = "@timestamp")]
    timestamp: &'a str,
    document: About<'a>,
    error: Why<'a>,
}

#[derive(Serialize)]
struct About<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    routing: Option<&'a str>,
    index: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a RawValue>,
}

#[derive(Serialize)]
struct Why<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    message: &'a str,
    stack_trace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipeline_trace: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipeline: Option<&'a String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    processor_tag: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    processor_type: Option<&'a str>,
}

/// An error with what caused it, one to a line.
fn trace(problem: &Problem) -> String {
    let mut out = format!("{}: {}", problem.kind, problem.reason);
    let mut next = problem.cause.as_deref();
    while let Some(cause) = next {
        out += &format!("\nCaused by: {}: {}", cause.kind, cause.reason);
        next = cause.cause.as_deref();
    }
    let mut next = problem.thrown.as_deref();
    while let Some(cause) = next {
        out += &format!("\nCaused by: {}: {}", cause.kind, cause.reason.as_deref().unwrap_or("null"));
        next = cause.cause.as_deref();
    }
    out
}

impl Refused {
    /// Why the document is no JSON, if it is none. Then it cannot be put into
    /// any.
    fn malformed(&self) -> Option<Problem> {
        let raw = self.input.raw.trim_ascii();
        if raw.is_empty() { None } else { read(raw).err().map(|why| why.of(raw)) }
    }

    /// The document that is stored in its place.
    fn text(&self, now: &str) -> Result<String> {
        if let Some(why) = self.malformed() {
            return Err(why.into());
        }
        let raw = self.input.raw.trim_ascii();
        let source = (!raw.is_empty()).then(|| serde_json::from_str(raw)).transpose();
        let source = source.map_err(Error::internal)?;
        let problem = describe(&self.error);
        let at = self.at.as_ref();
        let failure = Failure {
            timestamp: now,
            document: About {
                id: self.input.id.as_deref(),
                routing: self.input.routing.as_deref(),
                index: &self.asked,
                source,
            },
            error: Why {
                kind: problem.kind,
                message: &problem.reason,
                stack_trace: trace(&problem),
                pipeline_trace: at.map(|at| at.trace.as_slice()),
                pipeline: at.and_then(|at| at.trace.last()),
                processor_tag: at.and_then(|at| at.tag.as_deref()),
                processor_type: at.and_then(|at| at.kind),
            },
        };
        serde_json::to_string(&failure).map_err(Error::internal)
    }
}

/// An index for failures. Templates have no say in it: what is stored there
/// has to go in whatever the documents of the stream are like.
fn design(name: String) -> Result<IndexConfig> {
    let keyword = || json!({ "type": "keyword" });
    let mapping = json!({
        "dynamic": "false",
        "_data_stream_timestamp": { "enabled": true },
        "properties": {
            TIMESTAMP: { "type": "date" },
            "document": { "properties": { "id": keyword(), "index": keyword(), "routing": keyword() } },
            "error": { "properties": {
                "message": { "type": "match_only_text" },
                "pipeline": keyword(),
                "pipeline_trace": keyword(),
                "processor_tag": keyword(),
                "processor_type": keyword(),
                "stack_trace": { "type": "text" },
                "type": keyword(),
            } },
        },
    });
    let mut config = IndexConfig {
        format: CURRENT_FORMAT,
        name,
        mapping: Mapping::from_request(&mapping)?,
        timestamp_field: Some(TIMESTAMP.into()),
        ..IndexConfig::default()
    };
    let kept = json!({
        "auto_expand_replicas": "0-1", "hidden": true, "number_of_replicas": 0, "number_of_shards": 1,
    });
    settings::apply(&mut config, &kept)?;
    config.settings.insert("failure_store.version".into(), VERSION.into());
    Ok(config)
}

impl Node {
    /// Whether a data stream keeps what it cannot take: as it says itself,
    /// or else as the settings of the cluster say for its name.
    pub(crate) async fn keeps_failures(&self, stream: &str, own: Option<&FailureOptions>) -> Result<bool> {
        match own.and_then(|own| own.enabled) {
            Some(enabled) => Ok(enabled),
            None => self.setting_names(KEEPS_FAILURES, stream).await,
        }
    }

    /// Whether an index is part of a data stream, as far as this node knows.
    pub(crate) async fn is_of_stream(&self, index: &str) -> bool {
        let streams = self.metastore.streams(self.config.search.manifest_staleness).await;
        streams.is_ok_and(|streams| streams.of(index).is_some())
    }

    /// Keeps documents that data streams could not take, as far as those
    /// have failure stores. The answer is in the same order. With `creates`
    /// a stream that was about to be created for such a document still is.
    pub(crate) async fn keep_failures(&self, refused: &[Refused], creates: bool) -> Vec<Kept> {
        let now = instant(i128::from(now_ms()) * 1_000_000, 3);
        let mut stores: HashMap<&str, Result<Store>> = HashMap::new();
        let mut out = Vec::with_capacity(refused.len());
        // Whether the stream is yet to be created, and what goes there.
        let mut to_write: HashMap<String, (bool, Vec<usize>, Vec<DocInput>)> = HashMap::new();
        for (place, refused) in refused.iter().enumerate() {
            out.push(Kept::No);
            let fate = fate_of(&refused.error, refused.own);
            if fate == Fate::Refuse || !matches!(refused.input.action, Action::Create | Action::Index) {
                continue;
            }
            let store = match stores.entry(&refused.name) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(place) => place.insert(self.store_of(&refused.name, creates).await),
            };
            match &*store {
                Ok(Store::None) => {}
                Ok(Store::NotEnabled) => out[place] = Kept::NotEnabled,
                _ if fate == Fate::Return => {}
                Ok(store @ (Store::Of(stream) | Store::OfNew(stream))) => match refused.text(&now) {
                    Ok(raw) => {
                        let is_new = matches!(store, Store::OfNew(_));
                        let group = to_write.entry(stream.clone());
                        let (_, places, docs) = group.or_insert((is_new, Vec::new(), Vec::new()));
                        places.push(place);
                        docs.push(DocInput { raw, action: Action::Create, ..DocInput::default() });
                    }
                    Err(error) => out[place] = Kept::Failed(error),
                },
                Err(error) => out[place] = Kept::Failed(error.clone()),
            }
        }
        for (stream, (is_new, places, docs)) in to_write {
            match self.write_failures(&stream, is_new, docs).await {
                Ok((index, items)) => {
                    for (place, mut item) in places.into_iter().zip(items) {
                        out[place] = match (item.outcome, item.error.take()) {
                            (Outcome::Created, None) => Kept::In(index.clone(), item),
                            (_, error) => {
                                Kept::Failed(error.unwrap_or_else(|| Error::internal("no reason given")))
                            }
                        };
                    }
                }
                Err(error) => {
                    tracing::warn!(stream, %error, "could not keep documents that were refused");
                    places.into_iter().for_each(|place| out[place] = Kept::Failed(error.clone()));
                }
            }
        }
        out
    }

    async fn store_of(&self, name: &str, creates: bool) -> Result<Store> {
        let staleness = self.config.search.manifest_staleness;
        let Ok(to) = self.metastore.index_to_write(name, false, staleness).await else {
            return Ok(Store::None);
        };
        if let Some(within) = to.within {
            let streams = self.metastore.streams(staleness).await?;
            let Some(stream) = streams.get(&within.stream) else { return Ok(Store::None) };
            // Whoever names an index of a stream is about to change a document
            // that they know, and has to hear that it is as it was.
            if within.direct {
                return Ok(Store::None);
            }
            return Ok(match self.keeps_failures(&within.stream, stream.failures.options.as_ref()).await? {
                true => Store::Of(within.stream),
                false => Store::NotEnabled,
            });
        }
        if self.is_known(&to.index) || self.is_index(&to.index).await? {
            return Ok(Store::None);
        }
        let templates = self.templates().await?;
        let template = templates.matching(&to.index, false).map(|(_, template)| template);
        let Some(template) = template.filter(|template| template.data_stream.is_some()) else {
            return Ok(Store::None);
        };
        let own = templates.compose(&to.index, template, &[])?.failure_options()?;
        if !self.keeps_failures(&to.index, own.as_ref()).await? {
            return Ok(Store::NotEnabled);
        }
        if !creates {
            return Ok(Store::None);
        }
        Ok(Store::OfNew(to.index.into_owned()))
    }

    async fn write_failures(
        &self,
        stream: &str,
        is_new: bool,
        docs: Vec<DocInput>,
    ) -> Result<(String, Vec<ItemResult>)> {
        if is_new {
            self.create_automatically(&*self.templates().await?, stream, true).await?;
        }
        let index = self.failures_go_to(stream).await?;
        let items = self.write(&index, docs.into(), false).await?;
        Ok((index, items))
    }

    /// The index that takes the next failures of a stream. It is created if
    /// there is none yet, or if the stream is to go on with a new one.
    async fn failures_go_to(&self, name: &str) -> Result<String> {
        let staleness = self.config.search.manifest_staleness;
        for round in 0..MAX_ROUNDS {
            let streams = self.metastore.streams(if round == 0 { staleness } else { Default::default() });
            if let Some(stream) = streams.await?.get(name)
                && let (Some(last), false) =
                    (stream.row(Row::Failures).last(), stream.failures.rollover_on_write)
            {
                return Ok(last.index.clone());
            }
            let stream = self.stream(name).await?;
            if stream.row(Row::Failures).is_empty() || stream.failures.rollover_on_write {
                match self.move_on(name, Row::Failures, &stream).await {
                    Err(Error::Conflict(_)) => {}
                    done => return done,
                }
            }
        }
        Err(Error::Unavailable(format!("the failure store of data stream [{name}] keeps changing")))
    }

    /// Creates an index for failures, with the first number from
    /// `generation` on that is free.
    pub(super) async fn create_failures(&self, stream: &str, generation: u64) -> Result<(Backing, u64)> {
        for generation in generation..generation.saturating_add(MAX_TRIES) {
            let config = design(name_today(stream, Row::Failures, generation)?)?;
            match self.create_index_with(config, Default::default()).await {
                Err(Error::AlreadyExists(_)) => {}
                created => return Ok((Backing::of(&*created?), generation)),
            }
        }
        Err(Error::Unavailable(format!("found no name for a new failure store of data stream [{stream}]")))
    }
}

/// The error of a document that was not kept either.
pub(crate) fn with_suppressed(error: &Error, other: &Error) -> Problem {
    describe(error).with("suppressed", vec![json!(describe(other))])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything that a write can end with.
    #[test]
    fn only_what_is_wrong_with_a_document_is_kept() {
        let text = || "x".to_string();
        let problem = |status, kind| Error::from(Problem::new(status, kind, "x"));
        let named = |error: Error, own| {
            // One that is missing here needs a decision.
            match &error {
                Error::NotFound(_)
                | Error::AlreadyExists(_)
                | Error::InvalidRequest(_)
                | Error::Unauthorized(_)
                | Error::Forbidden(_)
                | Error::Conflict(_)
                | Error::Unavailable(_)
                | Error::Storage(_)
                | Error::Index(_)
                | Error::Internal(_)
                | Error::Problem(_) => {}
            }
            let fate = fate_of(&error, own);
            // It is the same if somebody has described the error before.
            let described = Error::from(describe(&error));
            let as_described = fate_of(&described, own);
            assert_eq!(as_described == Fate::Keep, fate == Fate::Keep, "{error}");
            fate
        };
        for error in [
            Error::invalid("no value for a field that needs one"),
            problem(400, "document_parsing_exception"),
            problem(400, "strict_dynamic_mapping_exception"),
            problem(400, "illegal_argument_exception"),
            problem(400, "script_exception"),
            problem(400, "timestamp_error"),
            problem(500, "fail_processor_exception"),
            problem(500, "illegal_state_exception"),
        ] {
            assert_eq!(named(error.clone(), true), Fate::Keep, "{error}");
            // If all have the same, nobody has looked at them.
            assert_eq!(named(error.clone(), false), Fate::Refuse, "{error}");
        }
        for own in [true, false] {
            for error in [
                Error::Conflict(text()),
                Error::Unavailable(text()),
                Error::Storage(text()),
                Error::Index(text()),
                Error::internal("x"),
                problem(409, "version_conflict_engine_exception"),
                problem(429, "circuit_breaking_exception"),
                problem(429, "es_rejected_execution_exception"),
                problem(503, "unavailable_shards_exception"),
                problem(504, "timeout_exception"),
                // The disk is full.
                problem(429, "cluster_block_exception"),
            ] {
                assert_eq!(named(error.clone(), own), Fate::Return, "{error}");
            }
            for error in [
                Error::NotFound(text()),
                Error::AlreadyExists(text()),
                Error::Unauthorized(text()),
                Error::Forbidden(text()),
                Error::invalid(EMPTY_ID),
                problem(400, "routing_missing_exception"),
                problem(400, "index_closed_exception"),
                problem(400, "action_request_validation_exception"),
                problem(404, "index_not_found_exception"),
                problem(403, "security_exception"),
            ] {
                assert_eq!(named(error.clone(), own), Fate::Refuse, "{error}");
            }
            // Elasticsearch keeps what an index must not take.
            assert_eq!(named(problem(403, "cluster_block_exception"), own), Fate::Keep);
        }
    }
}
