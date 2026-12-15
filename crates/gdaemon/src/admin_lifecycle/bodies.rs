use axum::body::Body;
use axum::http::{Response, StatusCode};
use serde_json::{Value, json};

use crate::front_door::FrontDoorState;
use crate::front_door::health::{json_response, unavailable_with_admission};
use crate::front_door::worker_admission::AdmissionHandle;

pub const LOGIN_GUIDANCE: &str = "Authentication required. CLI clients need an API key in bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.";
pub const MANAGED_ACTIVATION_REFUSED: &str = "managed_activation_refused: managed callers may not stop, start, restart or cut over the daemon unless their definition holds activate_daemon; activation follows the configured owner";

pub(crate) fn response(status: StatusCode, body: Value) -> Response<Body> {
    json_response(status, body, false)
}

pub(crate) fn refusal(status: StatusCode, error: &str, code: &str) -> Response<Body> {
    response(status, json!({"error": error, "code": code}))
}

pub(crate) fn shutdown_in_progress() -> Response<Body> {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "Daemon is shutting down",
        "shutdown_in_progress",
    )
}

/// The one closed answer a request gets while its identity is unresolved, so it learns
/// nothing of which availability check closed the route.
pub(crate) fn closed() -> Response<Body> {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "Service unavailable",
        "service_unavailable",
    )
}

pub(crate) fn unavailable(state: &FrontDoorState) -> Response<Body> {
    unavailable_with_admission(
        state.target,
        state.backend_state,
        state.backend_wait().as_deref(),
        state.admission.as_ref().map(AdmissionHandle::snapshot),
    )
}

pub(crate) fn not_implemented() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}
