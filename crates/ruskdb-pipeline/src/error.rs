//! The errors of processors, with the types and statuses Elasticsearch has.

use ruskdb_common::Problem;

/// What a script leaves behind that has itself inside.
pub const CIRCULAR: &str = "Iterable object is self-referencing itself (source document)";

pub type Result<T, E = Problem> = std::result::Result<T, E>;

#[cold]
pub fn illegal(reason: impl Into<String>) -> Problem {
    Problem::bad("illegal_argument_exception", reason)
}

/// What Java throws where it does not expect a value. The server is to blame
/// for it, to go by its status.
#[cold]
pub fn thrown(kind: &'static str, reason: impl Into<String>) -> Problem {
    Problem::new(500, kind, reason)
}

#[cold]
pub fn class_cast(from: &str, to: &str) -> Problem {
    thrown("class_cast_exception", format!("class {from} cannot be cast to class {to}"))
}

/// `NumberFormatException` for a text.
#[cold]
pub fn not_a_number(text: &str) -> Problem {
    Problem::bad("number_format_exception", format!("For input string: \"{text}\""))
}

/// What is told about an error in `_ingest.on_failure_message`: the reason of
/// what caused it in the first place.
pub fn first_reason(problem: &Problem) -> String {
    if let Some(thrown) = &problem.thrown {
        let mut cause = &**thrown;
        while let Some(next) = &cause.cause {
            cause = next;
        }
        return cause.reason.clone().unwrap_or_default();
    }
    match &problem.cause {
        Some(cause) => first_reason(cause),
        None => problem.reason.clone(),
    }
}
