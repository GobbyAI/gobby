//! Dormant hub-side checkout registration.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_core::postgres_pool::Pool;

/// The front door binds admission and captures any client machine header before
/// stripping and stamping identity headers.
pub async fn serve(
    _request: Request<Body>,
    _hub_machine: &str,
    _pool: Option<&Pool>,
    _max_request_bytes: usize,
    _client_machine_header: bool,
) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
