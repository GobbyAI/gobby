//! Dormant session artifact routes; the implementation follows the contract tests.

use axum::Router;
use axum::body::Body;
use axum::http::{Response, StatusCode};
use axum::routing::{get, post};

use super::detail;
use crate::family::SessionsHost;

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new()
        .route("/api/sessions/{session_id}/token-events", get(unavailable))
        .route("/api/sessions/update_summary", post(unavailable))
}

async fn unavailable() -> Response<Body> {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Session artifacts unavailable",
    )
}
