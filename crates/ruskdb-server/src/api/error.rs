//! Errors in Elasticsearch's JSON shape, so existing clients can parse them.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ruskdb_common::Error;
use serde_json::{Value, json};

pub struct ApiError(pub Error);

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

/// The HTTP status and Elasticsearch error type for an error.
pub fn classify(error: &Error) -> (StatusCode, &'static str) {
    match error {
        Error::NotFound(_) => (StatusCode::NOT_FOUND, "index_not_found_exception"),
        Error::AlreadyExists(_) => (StatusCode::BAD_REQUEST, "resource_already_exists_exception"),
        Error::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "illegal_argument_exception"),
        Error::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "security_exception"),
        Error::Forbidden(_) => (StatusCode::FORBIDDEN, "security_exception"),
        Error::Conflict(_) => (StatusCode::CONFLICT, "version_conflict_engine_exception"),
        Error::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable_shards_exception"),
        Error::Storage(_) => (StatusCode::SERVICE_UNAVAILABLE, "storage_exception"),
        Error::Index(_) | Error::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_exception"),
    }
}

/// An error as Elasticsearch describes it.
pub(super) fn error_body(kind: &str, reason: &str) -> Value {
    json!({ "type": kind, "reason": reason, "root_cause": [{ "type": kind, "reason": reason }] })
}

/// For errors of a type that [`classify`] does not know.
pub(super) fn error_response(status: StatusCode, kind: &str, reason: &str) -> Response {
    let body = json!({ "error": error_body(kind, reason), "status": status.as_u16() });
    (status, Json(body)).into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, kind) = classify(&self.0);
        if status.is_server_error() {
            tracing::error!(error = %self.0, "request error");
        }
        error_response(status, kind, &self.0.to_string())
    }
}
