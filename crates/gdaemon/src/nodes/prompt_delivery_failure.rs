//! Dormant hub handling of remote initial prompt-delivery failures.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_agents::capture::RunTerminal;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;

pub struct PromptFailureServices<'a> {
    pub pool: &'a Pool,
    pub terminal: &'a dyn RunTerminal,
    pub completion: &'a dyn CompletionDelivery,
    pub sessions: StatusSink,
}

/// The hub front door binds admission before calling this handler.
pub async fn serve(
    _request: Request<Body>,
    _hub_machine: &str,
    _services: Option<&PromptFailureServices<'_>>,
) -> Response {
    StatusCode::NOT_IMPLEMENTED.into_response()
}
