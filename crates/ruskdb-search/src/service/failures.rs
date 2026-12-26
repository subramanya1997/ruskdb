//! What to do about indexes that could not be searched.

use ruskdb_common::{Error, FailedShard, Problem, Result};

use super::SearchService;
use crate::query::ON_SHARDS;
use crate::request::SearchRequest;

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
            Error::Problem(problem) if problem.kind != ON_SHARDS && !OF_REQUESTS.contains(&problem.kind) => {
                Stop::Index(*problem)
            }
            error => Self::of_query(error),
        }
    }
}

impl Stop {
    /// Queries say themselves what is up to the index.
    pub(super) fn of_query(error: Error) -> Self {
        match error {
            Error::Problem(problem) if problem.kind == ON_SHARDS => match problem.cause {
                Some(cause) => Stop::Index(*cause),
                None => Stop::Index(*problem),
            },
            error => Stop::Request(error),
        }
    }
}

impl SearchService {
    /// Refuses a search that failed in `failures`, out of so many indexes:
    /// in all of them, or in some if nothing may be missing.
    pub(super) async fn check_failures(
        &self,
        failures: &[FailedShard],
        indexes: usize,
        request: &SearchRequest,
    ) -> Result<()> {
        let all = failures.len() == indexes;
        if failures.is_empty() || (!all && !self.wants_all(request).await?) {
            return Ok(());
        }
        Err(failed(failures.to_vec(), all))
    }
}

/// The error of a search that failed in `all` indexes or only in some.
pub(super) fn failed(failures: Vec<FailedShard>, all: bool) -> Error {
    let reason = if all { "all shards failed" } else { "Partial shards failure" };
    Problem::of_shards(failures, "query", reason).into()
}

/// The way Elasticsearch puts it when results do not fit together.
pub(super) fn in_fetch(cause: Problem) -> Error {
    let status = cause.status;
    Problem { status, ..Problem::of_shards(Vec::new(), "fetch", "") }.because(cause).into()
}

/// The same for an error of putting the results of all indexes together.
pub(super) fn in_reduction(error: Error) -> Error {
    match error {
        Error::Problem(problem) => in_fetch(*problem),
        error => error,
    }
}
