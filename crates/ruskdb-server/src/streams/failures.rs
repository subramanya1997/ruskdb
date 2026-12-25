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
use crate::api::{describe, settings};
use crate::cluster::KEEPS_FAILURES;

/// How often to look again when others change the same store.
const MAX_ROUNDS: usize = 5;

/// What the mapping of a failure store was made by. A later one may have
/// more fields.
const VERSION: &str = "1";

const NO_ROUTING: &str = "routing_missing_exception";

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
    /// Whether it is the document that is to blame, or the index. Otherwise
    /// it may be sent again, and is not kept.
    pub for_good: bool,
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
    pub fn malformed(&self) -> Option<Problem> {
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
        let mut to_write: HashMap<String, (Vec<usize>, Vec<DocInput>)> = HashMap::new();
        for (place, refused) in refused.iter().enumerate() {
            out.push(Kept::No);
            // Who writes to an index that requires a routing has to know it.
            let lacks_routing =
                matches!(&refused.error, Error::Problem(problem) if problem.kind == NO_ROUTING);
            if lacks_routing || !matches!(refused.input.action, Action::Create | Action::Index) {
                continue;
            }
            let store = match stores.entry(&refused.name) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(place) => place.insert(self.store_of(&refused.name, creates).await),
            };
            match store {
                Ok(Store::None) => {}
                Ok(Store::NotEnabled) => out[place] = Kept::NotEnabled,
                Ok(Store::Of(_)) if !refused.for_good => {}
                Ok(Store::Of(stream)) => match refused.text(&now) {
                    Ok(raw) => {
                        let (places, docs) = to_write.entry(stream.clone()).or_default();
                        places.push(place);
                        docs.push(DocInput { raw, action: Action::Create, ..DocInput::default() });
                    }
                    Err(error) => out[place] = Kept::Failed(error),
                },
                Err(error) => out[place] = Kept::Failed(error.clone()),
            }
        }
        for (stream, (places, docs)) in to_write {
            match self.write_failures(&stream, docs).await {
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
            // It was to be written to the store itself.
            if within.direct && stream.failures.indexes.iter().any(|backing| backing.index == to.index) {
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
        self.create_automatically(&templates, &to.index, true).await?;
        Ok(Store::Of(to.index.into_owned()))
    }

    async fn write_failures(&self, stream: &str, docs: Vec<DocInput>) -> Result<(String, Vec<ItemResult>)> {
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

/// Whether an index takes nothing because somebody wants that.
pub(crate) fn is_blocked(error: &Error) -> bool {
    matches!(error, Error::Problem(problem) if problem.kind == "cluster_block_exception")
}

/// The error of a document that was not kept either.
pub(crate) fn with_suppressed(error: &Error, other: &Error) -> Problem {
    describe(error).with("suppressed", vec![json!(describe(other))])
}
