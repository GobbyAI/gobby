//! The Vite HMR WebSocket proxy: one browser socket relayed to the dev server on loopback.

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};

/// Answers one `/__vite_hmr` upgrade request from the Vite dev server on `_ui_port`.
pub async fn proxy(_request: Request<Body>, _ui_port: u16) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}
