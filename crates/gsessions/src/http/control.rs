//! Sessions stop control and the existing terminal owner's composer release route.

use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{Response, StatusCode};
use chrono::Utc;
use gobby_core::admission;
use gobby_core::domain_error::DomainErrorClass;
use serde_json::{Value, json};

use super::{detail, internal_error, json_response, mutations::refusal};
use crate::family::SessionsHost;
use crate::model::isoformat;
use crate::stop;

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
    if let Some(refused) = refusal(admission::of(&parts)) {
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
    if let Some(refused) = refusal(admission::of(&parts)) {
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
    if let Some(refused) = refusal(admission::of(&parts)) {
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
    if let Some(refused) = refusal(admission::of(&parts)) {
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
    match owner.0.release(&session_id, None).await {
        Ok(terminal_id) => json_response(
            StatusCode::OK,
            &json!({
                "status": "released", "session_id": session_id, "terminal_id": terminal_id,
            }),
        ),
        Err(error) => {
            let status = if error.class() == DomainErrorClass::Missing {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            detail(status, error.message())
        }
    }
}
