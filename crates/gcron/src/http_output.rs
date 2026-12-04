use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::output_files::{CaptureFacts, OutputFiles};

pub enum CaptureState<'a> {
    Ready(&'a CaptureFacts),
    Active,
    Missing,
    Failed,
}

/// Serve a bounded output read for a project admitted by the shared front door.
pub async fn serve_output<'a>(
    _db: &Client,
    _project: Uuid,
    _run: Uuid,
    _request: &Parts,
    _files: &OutputFiles,
    _capture: impl FnOnce() -> CaptureState<'a>,
) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}
