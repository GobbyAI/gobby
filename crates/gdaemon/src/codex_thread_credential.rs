//! Dormant credential exchange for a kernel-attested Codex thread worker.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use gobby_core::{capability_signing_key::CapabilitySigningKey, postgres_pool::Pool};

pub const CODEX_THREAD_CREDENTIAL_PATH: &str = "/api/hooks/codex-thread-credential";

/// Handle the exchange after front-door admission. No router mounts this handler.
pub async fn exchange(
    _pool: &Pool,
    _hub_machine: &str,
    _signing_key: Option<&CapabilitySigningKey>,
    _request: Request<Body>,
) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "success": false,
            "error_code": "session_credential_unbound",
        })),
    )
        .into_response()
}

#[cfg(test)]
#[path = "codex_thread_credential/tests.rs"]
mod tests;
