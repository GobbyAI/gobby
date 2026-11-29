use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use serde_json::{Value, json};

use super::support::{Script, key, peer, request};
use super::{
    AGENT, Case, RESTART_PATH, RESTART_SUPERVISOR, bearer, break_glass, read_break_glass,
    response_json,
};

async fn assert_refusal(
    case: &Case,
    request: axum::http::Request<Body>,
    status: StatusCode,
    body: Value,
) {
    let admission = case.admit(request, peer()).await;
    assert!(admission.is_err(), "expected refusal, got {admission:?}");
    let response = admission.unwrap_err();
    assert_eq!(response.status(), status);
    assert_eq!(response_json(response).await, body);
    case.assert_no_port_call();
    assert!(!case.ports.stop.in_progress());
    case.assert_no_marker();
}

#[tokio::test]
async fn break_glass_with_agent_bearer_and_selector_refuses_both_restart_intents() {
    for path in [RESTART_PATH, RESTART_SUPERVISOR] {
        let case = Case::new(Script::default());
        let request = bearer(path, AGENT, "Bearer")
            .header(break_glass::HEADER, read_break_glass(case.home.path()))
            .header("x-gobby-session-id", "fixture-session")
            .body(Body::empty())
            .unwrap();
        assert_refusal(
            &case,
            request,
            StatusCode::FORBIDDEN,
            json!({
                "error":"Session selection requires a credential bound to that session",
                "code":"session_requires_bound_credential"
            }),
        )
        .await;
    }
}

async fn partial_signature(case: Case, builder: axum::http::request::Builder) {
    for signed_header in [
        "x-gobby-signed-payload",
        "x-gobby-signed-nonce",
        "x-gobby-signed-mac",
    ] {
        let mut request = request(RESTART_PATH);
        request
            .headers_mut()
            .unwrap()
            .clone_from(builder.headers_ref().unwrap());
        let request = request
            .header(signed_header, "fixture")
            .body(Body::empty())
            .unwrap();
        assert_refusal(
            &case,
            request,
            StatusCode::UNAUTHORIZED,
            json!({"error":"Request rejected","code":"signed_request_rejected"}),
        )
        .await;
    }
}

#[tokio::test]
async fn restart_refuses_partial_signature_with_api_key() {
    let case = Case::new(Script::default());
    let request = request(RESTART_PATH).header(AUTHORIZATION, format!("Bearer {}", key()));
    partial_signature(case, request).await;
}

#[tokio::test]
async fn restart_refuses_partial_signature_with_break_glass() {
    let case = Case::new(Script::default());
    let request =
        request(RESTART_PATH).header(break_glass::HEADER, read_break_glass(case.home.path()));
    partial_signature(case, request).await;
}

#[tokio::test]
async fn restart_refuses_partial_signature_with_agent_bearer() {
    let case = Case::new(Script::default());
    partial_signature(case, bearer(RESTART_PATH, AGENT, "Bearer")).await;
}
