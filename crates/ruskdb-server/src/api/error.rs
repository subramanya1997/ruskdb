//! Errors in Elasticsearch's JSON shape, so existing clients can parse them.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::{Error, Problem};
use serde::Serialize;

pub struct ApiError(pub Error);

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

/// The HTTP status and Elasticsearch error type for an error.
pub fn classify(error: &Error) -> (StatusCode, &'static str) {
    match error {
        Error::NotFound(what) if !what.starts_with("index [") => {
            (StatusCode::NOT_FOUND, "resource_not_found_exception")
        }
        Error::NotFound(_) => (StatusCode::NOT_FOUND, "index_not_found_exception"),
        Error::AlreadyExists(_) => (StatusCode::BAD_REQUEST, "resource_already_exists_exception"),
        Error::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "illegal_argument_exception"),
        Error::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "security_exception"),
        Error::Forbidden(_) => (StatusCode::FORBIDDEN, "security_exception"),
        Error::Conflict(_) => (StatusCode::CONFLICT, "version_conflict_engine_exception"),
        Error::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable_shards_exception"),
        Error::Storage(_) => (StatusCode::SERVICE_UNAVAILABLE, "storage_exception"),
        Error::Index(_) | Error::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_exception"),
        Error::Problem(problem) => {
            (StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), problem.kind)
        }
    }
}

/// Any error with everything Elasticsearch would say about it.
pub(super) fn describe(error: &Error) -> Problem {
    if let Error::Problem(problem) = error {
        return (**problem).clone();
    }
    let (status, kind) = classify(error);
    let problem = |reason: String| Problem::new(status.as_u16(), kind, reason);
    let name = match error {
        Error::NotFound(what) | Error::AlreadyExists(what) => {
            what.strip_prefix("index [").and_then(|what| what.strip_suffix(']'))
        }
        _ => None,
    };
    match (error, name) {
        (Error::NotFound(_), Some(name)) => problem(format!("no such index [{name}]"))
            .with("resource.type", "index_or_alias")
            .with("resource.id", name)
            .with("index_uuid", "_na_")
            .with("index", name),
        (_, Some(name)) => problem(error.to_string()).with("index", name),
        _ => problem(error.to_string()),
    }
}

/// An error as Elasticsearch describes it, for itself or for one of several
/// things that were asked for.
pub(super) fn error_body(error: &Error) -> impl Serialize + use<> {
    describe(error).with_root()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, _) = classify(&self.0);
        if status.is_server_error() {
            tracing::error!(error = %self.0, "request error");
        }
        #[derive(Serialize)]
        struct Body<E> {
            error: E,
            status: u16,
        }
        (status, Json(Body { error: error_body(&self.0), status: status.as_u16() })).into_response()
    }
}
