//! Dormant hub handling of remote code-index preflight warnings.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_core::postgres_pool::Pool;

/// The hub front door binds admission before calling this handler.
pub async fn serve(_request: Request<Body>, _hub_machine: &str, _pool: Option<&Pool>) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
