//! What to do about indexes that could not be searched.

use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::Manifest;
use serde_json::{Value, json};

use crate::response::Failure;

/// Why the search of an index ended early.
pub(super) enum Stop {
    /// There is something wrong with the request, whatever the index.
    Request(Error),
    /// It does not work out with this index.
    Index(Problem),
}

/// Types of errors that come from reading a request. The rest come up once
/// the request meets a mapping.
const OF_REQUESTS: &[&str] = &[
    "action_request_validation_exception",
    "json_parse_exception",
    "named_object_not_found_exception",
    "parsing_exception",
    "x_content_parse_exception",
];

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        match error {
            Error::Problem(problem) if !OF_REQUESTS.contains(&problem.kind) => Stop::Index(*problem),
            error => Stop::Request(error),
        }
    }
}

impl Failure {
    pub(super) fn new(manifest: &Manifest, reason: Problem) -> Self {
        let index = manifest.config.name.clone();
        let reason = match reason.kind {
            "query_shard_exception" => {
                reason.with("index_uuid", manifest.uuid.clone()).with("index", index.clone())
            }
            _ => reason,
        };
        Self { index, reason }
    }
}

/// The error of a search that failed in `failures`, out of so many indexes,
/// if it is one: unless `all_or_nothing`, some may fail.
pub(super) fn check(failures: &[Failure], indexes: usize, all_or_nothing: bool) -> Result<()> {
    let Some(first) = failures.first() else { return Ok(()) };
    let all = failures.len() == indexes;
    if !all && !all_or_nothing {
        return Ok(());
    }
    let shards: Vec<Value> = failures.iter().map(Failure::to_json).collect();
    let roots: Vec<Value> = failures.iter().map(|failure| failure.reason.root()).collect();
    let reason = if all { "all shards failed" } else { "Partial shards failure" };
    Err(Problem::new(first.reason.status, "search_phase_execution_exception", reason)
        .with("root_cause", roots)
        .with("phase", "query")
        .with("grouped", true)
        .with("failed_shards", shards)
        .because(first.reason.clone())
        .into())
}

/// The way Elasticsearch puts it when results do not fit together.
pub(super) fn in_fetch(cause: Problem) -> Error {
    Problem::bad("search_phase_execution_exception", "")
        .with("phase", "fetch")
        .with("grouped", true)
        .with("failed_shards", json!([]))
        .because(cause)
        .into()
}
