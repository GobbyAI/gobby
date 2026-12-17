//! Dormant hub response for node detection manifests.

use axum::http::{StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use gobby_core::postgres_pool::Pool;

/// The front door must bind admission before calling this handler.
pub async fn serve(_parts: Parts, _hub_machine: &str, _pool: Option<&Pool>) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
