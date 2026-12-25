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
    pub details: Vec<(String, Detail)>,
}

const ALL_SHARDS_FAILED: &str = "search_phase_execution_exception";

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
    "null_pointer_exception",
    "number_format_exception",
    "runtime_exception",
    "unsupported_operation_exception",
    "x_content_parse_exception",
];

impl Problem {
    pub fn new(status: u16, kind: &'static str, reason: impl Into<String>) -> Self {
        Self { status, kind, reason: reason.into(), cause: None, details: Vec::new() }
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

    /// What caused it, unless that is told otherwise.
    fn told_cause(&self) -> Option<&Problem> {
        // Trouble with a query is described by the failed shards alone.
        let told = |cause: &Problem| self.kind == ALL_SHARDS_FAILED && cause.kind == "query_shard_exception";
        self.cause.as_deref().filter(|cause| !told(cause))
    }

    /// This, having come up while searching the `index` with that uuid.
    pub fn in_search(self, index: &str, uuid: &str) -> Self {
        let this = match self.kind {
            "query_shard_exception" => self.with("index_uuid", uuid).with("index", index),
            _ => self,
        };
        let mut problem = Problem::new(this.status, ALL_SHARDS_FAILED, "all shards failed")
            .with("phase", "query")
            .with("grouped", true);
        let failed = Detail::FailedShard { index: index.to_string(), problem: Box::new(this.clone()) };
        problem.details.push(("failed_shards".into(), failed));
        problem.because(this)
    }

    /// What it says under `root_cause`: itself, or what caused it, without
    /// what caused that.
    fn root(&self) -> &Problem {
        match &self.cause {
            Some(cause) if self.kind == ALL_SHARDS_FAILED || !FOREIGN.contains(&cause.kind) => cause.root(),
            _ => self,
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
                out.serialize_entry("root_cause", &[Alone(self.0.root())])?;
                self.0.describe(&mut out)?;
                if let Some(cause) = self.0.told_cause() {
                    out.serialize_entry("caused_by", cause)?;
                }
                out.end()
            }
        }
        WithRoot(self)
    }

    fn describe<M: SerializeMap>(&self, out: &mut M) -> Result<(), M::Error> {
        out.serialize_entry("type", self.kind)?;
        out.serialize_entry("reason", &self.reason)?;
        self.details.iter().try_for_each(|(name, detail)| out.serialize_entry(name, detail))
    }
}

/// In the order of Elasticsearch: some clients look for a type followed by
/// its reason.
impl Serialize for Problem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = serializer.serialize_map(None)?;
        self.describe(&mut out)?;
        if let Some(cause) = self.told_cause() {
            out.serialize_entry("caused_by", cause)?;
        }
        out.end()
    }
}

/// More about an error than its reason.
#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    Value(Value),
    /// The part of an index that could not be searched. Here it is one.
    FailedShard {
        index: String,
        problem: Box<Problem>,
    },
}

impl Serialize for Detail {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Shard<'a> {
            shard: u32,
            index: &'a str,
            node: &'a str,
            reason: &'a Problem,
        }
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::FailedShard { index, problem } => {
                [Shard { shard: 0, index, node: "ruskdb", reason: problem }].serialize(serializer)
            }
        }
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
        // What Java itself has to say is no root.
        let foreign = Problem::bad("number_format_exception", "x");
        let outer = Problem::bad("parse_exception", "failed").because(foreign);
        let told = serde_json::to_value(outer.with_root()).unwrap();
        assert_eq!(told["root_cause"][0]["type"], "parse_exception");
        assert_eq!(told["caused_by"]["type"], "number_format_exception");
        let failed = Problem::bad("query_shard_exception", "no").in_search("logs", "u").with_root();
        let told = serde_json::to_value(failed).unwrap();
        assert_eq!(told["failed_shards"][0]["reason"]["index"], "logs");
        assert_eq!(told["root_cause"][0]["type"], "query_shard_exception");
        assert!(told["caused_by"].is_null());
    }
}
