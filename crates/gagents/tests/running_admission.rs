//! The agents family admits `GET /api/agents/running` as it admits the run list
//! (`gobby_agents::admission::agent_http_admission_class`), before it reaches for a pool.

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use gobby_agents::{AGENTS, AgentsFamily};
use gobby_core::{admission::Admission, route_family::RouteFamily};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Born passing: admission precedes the family's path dispatch.
#[tokio::test]
async fn an_unauthenticated_running_request_is_refused() -> TestResult {
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/api/agents/running")
        .body(Body::empty())?;
    request.extensions_mut().insert(Admission::Unauthenticated);
    let response = <AgentsFamily as RouteFamily<()>>::serve_claim(
        &AGENTS,
        &(),
        ([127, 0, 0, 1], 4100).into(),
        request,
    )
    .await
    .expect_err("the native running list answers directly");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}
