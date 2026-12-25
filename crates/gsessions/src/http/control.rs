//! Sessions stop control and the existing terminal owner's composer release route.

use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use chrono::Utc;
use gobby_core::admission::{self, Refusal};
use gobby_core::domain_error::DomainErrorClass;
use serde_json::{Value, json};

use super::{admit, detail, internal_error, json_response};
use crate::composer::{SELF_RELEASE, is_self_release};
use crate::family::SessionsHost;
use crate::model::isoformat;
use crate::stop;

/// The refusal for any caller but the unconfined ones `admit` passes. Election hands a
/// confined browser to Python, which serves it no control route, so one that reaches a
/// handler is refused here.
fn refused(parts: &Parts) -> Option<Response<Body>> {
    match admit(admission::of(parts)) {
        Ok(None) => None,
        Ok(Some(_)) => Some(
            Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused")).into_response(),
        ),
        Err(refusal) => Some(refusal.into_response()),
    }
}

fn stop_unavailable() -> Response<Body> {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Stop registry not available",
    )
}

pub(super) async fn post_stop<S: SessionsHost>(
    State(host): State<S>,
    Path(session_id): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    if let Some(refused) = refused(&parts) {
        return refused;
    }
    let Some(services) = host.session_services() else {
        return stop_unavailable();
    };
    let value = to_bytes(body, usize::MAX)
        .await
        .ok()
        .and_then(|bytes| admission::json_text(&bytes))
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    let Some(fields) = value.as_object() else {
        return internal_error();
    };
    let reason = match fields.get("reason") {
        None => Some("External stop request"),
        Some(Value::Null) => None,
        Some(Value::String(reason)) => Some(reason.as_str()),
        Some(_) => return internal_error(),
    };
    let source = match fields.get("source") {
        None => "http_api",
        Some(Value::String(source)) => source,
        Some(_) => return internal_error(),
    };
    let Ok(signal) =
        stop::signal_stop(services.pool(), &session_id, source, reason, Utc::now()).await
    else {
        return internal_error();
    };
    services
        .publish_stop_event("session_stop_signaled", &session_id)
        .await;
    json_response(
        StatusCode::OK,
        &json!({
            "status": "stop_signaled",
            "session_id": session_id,
            "reason": signal.reason,
            "source": signal.source,
            "signaled_at": isoformat(&signal.requested_at),
        }),
    )
}

pub(super) async fn get_stop<S: SessionsHost>(
    State(host): State<S>,
    Path(session_id): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    if let Some(refused) = refused(&parts) {
        return refused;
    }
    let Some(services) = host.session_services() else {
        return stop_unavailable();
    };
    let body = match stop::get_signal(services.pool(), &session_id).await {
        Ok(Some(signal)) => json!({
            "has_signal": true,
            "session_id": session_id,
            "reason": signal.reason,
            "source": signal.source,
            "signaled_at": isoformat(&signal.requested_at),
            "acknowledged": signal.acknowledged_at.is_some(),
            "acknowledged_at": signal.acknowledged_at.as_ref().map(isoformat),
        }),
        Ok(None) => json!({"has_signal": false, "session_id": session_id}),
        Err(_) => return internal_error(),
    };
    json_response(StatusCode::OK, &body)
}

pub(super) async fn delete_stop<S: SessionsHost>(
    State(host): State<S>,
    Path(session_id): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    if let Some(refused) = refused(&parts) {
        return refused;
    }
    let Some(services) = host.session_services() else {
        return stop_unavailable();
    };
    let Ok(cleared) = stop::clear(services.pool(), &session_id).await else {
        return internal_error();
    };
    if cleared {
        services
            .publish_stop_event("session_stop_cleared", &session_id)
            .await;
    }
    json_response(
        StatusCode::OK,
        &json!({
            "status": if cleared { "cleared" } else { "no_signal" },
            "session_id": session_id,
            "was_present": cleared,
        }),
    )
}

pub(super) async fn release_composer<S: SessionsHost>(
    State(host): State<S>,
    Path(session_id): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    if let Some(refused) = refused(&parts) {
        return refused;
    }
    let services = host.session_services();
    let Some(owner) = services
        .as_ref()
        .and_then(|services| services.composer_release())
    else {
        return detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Terminal manager not available",
        );
    };
    release_from_http(&parts, &session_id, owner).await
}

async fn release_from_http(
    parts: &Parts,
    session_id: &str,
    owner: &crate::composer::ComposerReleasePort,
) -> Response<Body> {
    // Python reads the caller from this header, stripped, before the ledger sees it.
    let caller = parts
        .headers
        .get("x-gobby-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|caller| !caller.is_empty());
    if is_self_release(caller, session_id) {
        return detail(StatusCode::FORBIDDEN, SELF_RELEASE);
    }
    // The HTTP admission matrix has no authenticated session principal.
    match owner.0.release_verified(session_id, caller, None).await {
        Ok(terminal_id) => json_response(
            StatusCode::OK,
            &json!({
                "status": "released", "session_id": session_id, "terminal_id": terminal_id,
            }),
        ),
        Err(error) => {
            let status = match error.class() {
                DomainErrorClass::Forbidden => StatusCode::FORBIDDEN,
                DomainErrorClass::Missing => StatusCode::NOT_FOUND,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            detail(status, error.message())
        }
    }
}

#[cfg(test)]
mod composer_release_tests {
    use super::*;
    use crate::composer::{ComposerRelease, ComposerReleasePort, VerifiedComposerCaller};
    use gobby_core::admission::{Admission, AgentClaims, Caller};
    use gobby_core::domain_error::DomainError;
    use gobby_core::route_family::BoxFut;
    use std::sync::Arc;

    const CALLER: &str = "26000000-0000-4000-8000-000000000004";
    const TARGET: &str = "26000000-0000-4000-8000-000000000005";

    struct Owner;

    impl ComposerRelease for Owner {
        fn release<'a>(
            &'a self,
            session_id: &'a str,
            caller_session_id: Option<&'a str>,
        ) -> BoxFut<'a, Result<String, DomainError>> {
            assert_eq!(session_id, TARGET);
            assert_ne!(caller_session_id, Some(TARGET));
            Box::pin(async { Ok("fixture-terminal".into()) })
        }

        fn release_verified<'a>(
            &'a self,
            _session_id: &'a str,
            _caller_session_id: Option<&'a str>,
            verified: Option<VerifiedComposerCaller>,
        ) -> BoxFut<'a, Result<String, DomainError>> {
            assert!(verified.is_none(), "HTTP header cannot supply a principal");
            Box::pin(async { Err(DomainError::new(DomainErrorClass::Forbidden, "unverified")) })
        }
    }

    fn request(caller: Caller) -> Parts {
        Request::builder()
            .extension(Admission::Admitted(caller))
            .header("x-gobby-session-id", CALLER)
            .body(Body::empty())
            .expect("fixture request")
            .into_parts()
            .0
    }

    #[tokio::test]
    async fn operator_release_uses_http_admission_and_the_header_only_vetoes_self_release() {
        let mut parts = request(Caller::ApiKey {
            user_id: "fixture".into(),
            machine_id: "fixture".into(),
            key_id: "fixture".into(),
        });
        assert!(refused(&parts).is_none());
        let owner = ComposerReleasePort(Arc::new(Owner));
        assert_eq!(
            release_from_http(&parts, CALLER, &owner).await.status(),
            StatusCode::FORBIDDEN
        );
        let with_header = release_from_http(&parts, TARGET, &owner).await.status();
        parts.headers.remove("x-gobby-session-id");
        let sessionless = release_from_http(&parts, TARGET, &owner).await.status();
        assert_eq!((with_header, sessionless), (StatusCode::OK, StatusCode::OK));
    }

    #[test]
    fn agent_credentials_remain_outside_http_control_admission() {
        let parts = request(Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: CALLER.into(),
            project_id: "fixture".into(),
            machine_id: "fixture".into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 1,
            exp: 2,
        }));
        assert_eq!(
            refused(&parts).expect("agent route refusal").status(),
            StatusCode::UNAUTHORIZED
        );
    }
}
