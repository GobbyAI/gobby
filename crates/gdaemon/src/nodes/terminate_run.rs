//! Dormant hub handler for remote run termination.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_agents::capture::RunTerminal;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::reported_panes::ReportedPaneStore;

pub struct TerminateRunServices<'a> {
    pub pool: &'a Pool,
    pub terminal: Option<&'a dyn RunTerminal>,
    pub completion: Option<&'a dyn CompletionDelivery>,
    pub sessions: StatusSink,
    pub panes: &'a ReportedPaneStore,
    pub held_terminals: &'a [Uuid],
    pub init_timeout_seconds: u64,
}

pub async fn serve(
    _request: Request<Body>,
    _hub_machine: &str,
    _services: Option<&TerminateRunServices<'_>>,
) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
