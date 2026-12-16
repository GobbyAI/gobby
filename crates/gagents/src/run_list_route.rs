//! `GET /api/agents/runs`, Python's `list_agent_runs` and `load_agent_runs`
//! (src/gobby/servers/routes/agents.py:641-711), dormant until the agents family activates.

use axum::{
    body::Body,
    http::{Response, StatusCode},
};
use gobby_core::postgres_pool::Pool;

/// Answers the run list for the request's query string.
pub async fn list_runs(pool: &Pool, query: Option<&str>) -> Response<Body> {
    let _ = (pool, query);
    let mut response = Response::new(Body::from("{}"));
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}
