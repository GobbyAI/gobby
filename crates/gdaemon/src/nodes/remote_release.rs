//! Dormant operator release of a held run whose machine is gone (#27386).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::HubNodes;

pub struct ReleaseServices<'a> {
    pub pool: &'a Pool,
    pub nodes: &'a HubNodes,
    pub sessions: StatusSink,
    pub held_terminals: &'a [Uuid],
}

/// The hub front door binds admission before calling this handler.
pub async fn serve(
    _request: Request<Body>,
    _hub_machine: &str,
    _services: Option<&ReleaseServices<'_>>,
) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
