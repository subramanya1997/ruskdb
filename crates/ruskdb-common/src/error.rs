//! The error type every crate returns.

use serde_json::{Map, Value};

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
    pub details: Map<String, Value>,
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
        Self { status, kind, reason: reason.into(), cause: None, details: Map::new() }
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
        self.details.insert(detail.to_string(), value.into());
        self
    }

    /// `type`, `reason`, the details and `caused_by`.
    pub fn to_json(&self) -> Value {
        let mut out = self.head();
        // Trouble with a query is described by the failed shards alone.
        let told = |cause: &Problem| self.kind == ALL_SHARDS_FAILED && cause.kind == "query_shard_exception";
        if let (Some(cause), Some(out)) = (self.cause.as_ref().filter(|c| !told(c)), out.as_object_mut()) {
            out.insert("caused_by".into(), cause.to_json());
        }
        out
    }

    /// This, having come up while searching the `index` with that uuid.
    pub fn in_search(self, index: &str, uuid: &str) -> Self {
        let this = match self.kind {
            "query_shard_exception" => self.with("index_uuid", uuid).with("index", index),
            _ => self,
        };
        let shard =
            serde_json::json!({ "shard": 0, "index": index, "node": "ruskdb", "reason": this.to_json() });
        Problem::new(this.status, ALL_SHARDS_FAILED, "all shards failed")
            .with("phase", "query")
            .with("grouped", true)
            .with("failed_shards", vec![shard])
            .because(this)
    }

    fn head(&self) -> Value {
        let mut out = Map::new();
        out.insert("type".into(), self.kind.into());
        out.insert("reason".into(), self.reason.clone().into());
        out.extend(self.details.clone());
        Value::Object(out)
    }

    /// What it says under `root_cause`.
    pub fn root(&self) -> Value {
        match &self.cause {
            Some(cause) if self.kind == ALL_SHARDS_FAILED || !FOREIGN.contains(&cause.kind) => cause.root(),
            _ => self.head(),
        }
    }
}

impl From<Problem> for Error {
    fn from(problem: Problem) -> Self {
        Error::Problem(Box::new(problem))
    }
}
