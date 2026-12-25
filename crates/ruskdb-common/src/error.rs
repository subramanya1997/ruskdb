//! The error type every crate returns.

use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0} already exists")]
    AlreadyExists(String),
    #[error("{0}")]
    InvalidRequest(String),
    /// No valid credentials were presented.
    #[error("{0}")]
    Unauthorized(String),
    /// The credentials are valid but do not allow the action.
    #[error("{0}")]
    Forbidden(String),
    /// The state of the index does not allow it (any more): a document that
    /// was to be created exists, or a concurrent writer got there first.
    #[error("{0}")]
    Conflict(String),
    /// Nothing is wrong with the request; it may succeed when repeated.
    #[error("{0}")]
    Unavailable(String),
    #[error("storage: {0}")]
    Storage(String),
    #[error("index: {0}")]
    Index(String),
    #[error("internal: {0}")]
    Internal(String),
    /// Anything whose exact type or details clients look at.
    #[error("{}", .0.reason)]
    Problem(Box<Problem>),
}

impl Error {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::InvalidRequest(msg.into())
    }
    pub fn internal(msg: impl std::fmt::Display) -> Self {
        Error::Internal(msg.to_string())
    }
}

/// An error the way Elasticsearch describes one: a type, a reason, what
/// caused it, and details that depend on the type.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub status: u16,
    pub kind: &'static str,
    pub reason: String,
    pub cause: Option<Box<Problem>>,
    /// What caused it instead, if that was an exception in a script.
    pub thrown: Option<Box<Cause>>,
    pub details: Vec<(String, Detail)>,
}

const ALL_SHARDS_FAILED: &str = "search_phase_execution_exception";
const UNREADABLE: &str = "x_content_parse_exception";

/// Types that are Java's own or of a library. Elasticsearch does not take
/// them for the root of an error of its own.
const FOREIGN: &[&str] = &[
    "arithmetic_exception",
    "array_index_out_of_bounds_exception",
    "class_cast_exception",
    "date_time_parse_exception",
    "illegal_argument_exception",
    "illegal_state_exception",
    "index_out_of_bounds_exception",
    "input_coercion_exception",
    "json_parse_exception",
    "key_parse",
    "mustache_exception",
    "named_object_not_found_exception",
    "null_pointer_exception",
    "number_format_exception",
    "query_validation_exception",
    "pattern_parse",
    "runtime_exception",
    "unsupported_operation_exception",
    "x_content_parse_exception",
    "zone_rules_exception",
];

impl Problem {
    pub fn new(status: u16, kind: &'static str, reason: impl Into<String>) -> Self {
        Self { status, kind, reason: reason.into(), cause: None, thrown: None, details: Vec::new() }
    }

    /// A request that cannot be carried out as it is.
    pub fn bad(kind: &'static str, reason: impl Into<String>) -> Self {
        Self::new(400, kind, reason)
    }

    pub fn because(mut self, cause: Problem) -> Self {
        self.cause = Some(Box::new(cause));
        self
    }

    pub fn with(mut self, detail: &str, value: impl Into<Value>) -> Self {
        self.details.push((detail.to_string(), Detail::Value(value.into())));
        self
    }

    /// What went wrong in the parts of it, told along with it.
    pub fn with_suppressed(mut self, problems: Vec<Problem>) -> Self {
        self.details.push(("suppressed".into(), Detail::Problems(problems)));
        self
    }

    /// What caused it, unless that is told otherwise.
    fn told_cause(&self) -> Option<&Problem> {
        let cause = self.cause.as_deref()?;
        if self.failed_shards().is_none() {
            return Some(cause);
        }
        // The failed shards say it themselves, and only lack what is at the
        // bottom of it.
        let root = cause.root();
        (!std::ptr::eq(root, cause) || FOREIGN.contains(&cause.kind)).then_some(root)
    }

    /// This, having come up while searching the `index` with that uuid.
    pub fn in_search(self, index: &str, uuid: &str) -> Self {
        Self::of_shards(vec![FailedShard::new(self, index, uuid)], "query", "all shards failed")
    }

    /// The error of a search that came to nothing because of what went wrong
    /// in these indexes.
    pub fn of_shards(failed: Vec<FailedShard>, phase: &str, reason: &str) -> Self {
        let first = failed.first().map(|shard| shard.reason.clone());
        let status = first.as_ref().map_or(400, |first| first.status);
        let mut problem =
            Problem::new(status, ALL_SHARDS_FAILED, reason).with("phase", phase).with("grouped", true);
        problem.details.push(("failed_shards".into(), Detail::FailedShards(failed)));
        problem.cause = first.map(Box::new);
        problem
    }

    fn is_foreign(&self) -> bool {
        // Lucene's parser of query strings has a type that Elasticsearch
        // has as well.
        let of_lucene = self.kind == "parse_exception" && self.reason.starts_with("Cannot parse '");
        of_lucene || FOREIGN.contains(&self.kind)
    }

    /// What it says under `root_cause`: itself, or what caused it, without
    /// what caused that.
    fn root(&self) -> &Problem {
        let is_told_alone = self.kind == "illegal_argument_exception";
        match &self.cause {
            Some(cause) if self.kind == ALL_SHARDS_FAILED => cause.root(),
            // The innermost of these tells the most.
            Some(cause) if self.kind == UNREADABLE && cause.kind == UNREADABLE => cause.root(),
            Some(cause) if !is_told_alone && !cause.is_foreign() => cause.root(),
            _ => self,
        }
    }

    fn failed_shards(&self) -> Option<&[FailedShard]> {
        self.details.iter().find_map(|(_, detail)| match detail {
            Detail::FailedShards(failed) if !failed.is_empty() => Some(failed.as_slice()),
            _ => None,
        })
    }

    /// The same, where each index of a search may have its own.
    fn roots(&self) -> Vec<&Problem> {
        match self.failed_shards() {
            Some(failed) => failed.iter().map(|shard| shard.reason.root()).collect(),
            // It came up where there are no shards.
            None if self.kind == ALL_SHARDS_FAILED => Vec::new(),
            None => vec![self.root()],
        }
    }

    /// The error of a whole answer, which starts with the root cause.
    pub fn with_root(self) -> impl Serialize {
        struct WithRoot(Problem);

        impl Serialize for WithRoot {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                struct Alone<'a>(&'a Problem);

                impl Serialize for Alone<'_> {
                    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                        let mut out = serializer.serialize_map(None)?;
                        self.0.describe(&mut out)?;
                        out.end()
                    }
                }

                let mut out = serializer.serialize_map(None)?;
                let roots: Vec<Alone<'_>> = self.0.roots().into_iter().map(Alone).collect();
                out.serialize_entry("root_cause", &roots)?;
                self.0.describe(&mut out)?;
                self.0.describe_cause(&mut out)?;
                out.end()
            }
        }
        WithRoot(self)
    }

    fn describe<M: SerializeMap>(&self, out: &mut M) -> Result<(), M::Error> {
        out.serialize_entry("type", self.kind)?;
        // Some of Java's exceptions have nothing to say.
        out.serialize_entry("reason", &Some(&self.reason).filter(|reason| !reason.is_empty()))?;
        self.details.iter().try_for_each(|(name, detail)| out.serialize_entry(name, detail))
    }

    fn describe_cause<M: SerializeMap>(&self, out: &mut M) -> Result<(), M::Error> {
        match (&self.thrown, self.told_cause()) {
            (Some(thrown), _) => out.serialize_entry("caused_by", thrown),
            (None, Some(cause)) => out.serialize_entry("caused_by", cause),
            (None, None) => Ok(()),
        }
    }
}

/// In the order of Elasticsearch: some clients look for a type followed by
/// its reason.
impl Serialize for Problem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_map(None)?;
        self.describe(&mut out)?;
        self.describe_cause(&mut out)?;
        out.end()
    }
}

/// An exception that a script of a user ran into: of any type, and possibly
/// without a reason.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Cause {
    /// For example `illegal_argument_exception`.
    #[serde(rename = "type")]
    pub kind: String,
    pub reason: Option<String>,
    #[serde(rename = "caused_by", skip_serializing_if = "Option::is_none")]
    pub cause: Option<Box<Cause>>,
}

/// More about an error than its reason.
#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    Value(Value),
    /// The indexes that could not be searched.
    FailedShards(Vec<FailedShard>),
    Problems(Vec<Problem>),
}

impl Serialize for Detail {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::FailedShards(failed) => failed.serialize(serializer),
            Self::Problems(problems) => problems.serialize(serializer),
        }
    }
}

/// An index that could not be searched. Here it is one shard.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct FailedShard {
    shard: u32,
    index: String,
    node: &'static str,
    reason: Problem,
}

impl FailedShard {
    /// That `reason` came up in the `index` with that uuid.
    pub fn new(reason: Problem, index: &str, uuid: &str) -> Self {
        let reason = match reason.kind {
            "query_shard_exception" => reason.with("index_uuid", uuid).with("index", index),
            _ => reason,
        };
        Self { shard: 0, index: index.to_string(), node: "ruskdb", reason }
    }
}

impl From<Problem> for Error {
    fn from(problem: Problem) -> Self {
        Error::Problem(Box::new(problem))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_told_in_order() {
        let problem = Problem::bad("mapper_exception", "no").with("z", 1).with("a", "b");
        let told = r#"{"type":"mapper_exception","reason":"no","z":1,"a":"b"}"#;
        assert_eq!(serde_json::to_string(&problem).unwrap(), told);
        let outer = Problem::bad("parse_exception", "failed").because(problem);
        let expected = format!(
            r#"{{"root_cause":[{told}],"type":"parse_exception","reason":"failed","caused_by":{told}}}"#
        );
        assert_eq!(serde_json::to_string(&outer.with_root()).unwrap(), expected);
        // What a script threw is no root either, and neither is what made an
        // argument illegal.
        let thrown = Cause { kind: "arithmetic_exception".into(), reason: None, cause: None };
        let mut script = Problem::bad("script_exception", "runtime error");
        script.thrown = Some(Box::new(thrown));
        let told = r#"{"type":"script_exception","reason":"runtime error"}"#;
        let expected = format!(
            r#"{{"root_cause":[{told}],{},"caused_by":{{"type":"arithmetic_exception","reason":null}}}}"#,
            &told[1..told.len() - 1]
        );
        assert_eq!(serde_json::to_string(&script.clone().with_root()).unwrap(), expected);
        let outer = Problem::bad("illegal_argument_exception", "failed").because(script);
        let told = serde_json::to_value(outer.with_root()).unwrap();
        assert_eq!(told["root_cause"][0]["type"], "illegal_argument_exception");
        assert_eq!(told["caused_by"]["caused_by"]["type"], "arithmetic_exception");
        // What Java itself has to say is no root.
        let foreign = Problem::bad("number_format_exception", "x");
        let outer = Problem::bad("parse_exception", "failed").because(foreign);
        let told = serde_json::to_value(outer.with_root()).unwrap();
        assert_eq!(told["root_cause"][0]["type"], "parse_exception");
        assert_eq!(told["caused_by"]["type"], "number_format_exception");
        // Of what could not be read, the innermost part is.
        let inner = Problem::bad("x_content_parse_exception", "inner")
            .because(Problem::bad("number_format_exception", "x"));
        let outer = Problem::bad("x_content_parse_exception", "outer").because(inner);
        let told = serde_json::to_value(outer.with_root()).unwrap();
        assert_eq!((&told["root_cause"][0]["reason"], &told["reason"]), (&"inner".into(), &"outer".into()));
        let failed = Problem::bad("query_shard_exception", "no").in_search("logs", "u").with_root();
        let told = serde_json::to_value(failed).unwrap();
        assert_eq!(told["failed_shards"][0]["reason"]["index"], "logs");
        assert_eq!(told["root_cause"][0]["type"], "query_shard_exception");
        assert!(told["caused_by"].is_null());
        let broken =
            Problem::bad("query_shard_exception", "no").because(Problem::bad("script_exception", "x"));
        let told = serde_json::to_value(broken.in_search("logs", "u")).unwrap();
        assert_eq!(told["caused_by"]["type"], "script_exception");
        let failed = ["a", "b"].map(|index| FailedShard::new(Problem::bad("x", index), index, "u"));
        let failed = Problem::of_shards(failed.to_vec(), "query", "all shards failed");
        let told = serde_json::to_value(failed.with_root()).unwrap();
        let roots = told["root_cause"].as_array().unwrap();
        assert_eq!(roots.iter().map(|root| &root["reason"]).collect::<Vec<_>>(), ["a", "b"]);
    }
}
