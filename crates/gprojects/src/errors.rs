//! The checkout routes' refusals, as the shared domain errors and their HTTP adapters spell them.

use axum::body::Body;
use axum::http::Response;
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use serde_json::json;

use crate::user_document::{Refused, reply};

/// `message` in the `detail` of its class's status.
pub(crate) fn refused(class: DomainErrorClass, message: impl Into<String>) -> Refused {
    let error = DomainError::new(class, message);
    Refused::Detail(http::status(class), error.message().to_owned())
}

/// Why a project has no checkout to serve here. `kind` is the name Python's exception has.
pub(crate) fn no_checkout(kind: &str, message: String) -> Response<Body> {
    let error = DomainError::new(DomainErrorClass::Conflict, message);
    let (status, body) = http::parts_with(
        &error,
        |error| json!({"detail": {"error": kind, "message": error.message()}}),
    );
    reply(status, &body)
}
