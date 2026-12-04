//! The HTTP proxy of the dev UI: one request answered by the Vite dev server on loopback.

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};

use crate::websocket::transport_support::status_only;

/// Answers one dev UI request from the Vite dev server on `_ui_port`.
pub async fn proxy(_request: Request<Body>, _ui_port: u16) -> Response<Body> {
    status_only(StatusCode::NOT_IMPLEMENTED)
}
