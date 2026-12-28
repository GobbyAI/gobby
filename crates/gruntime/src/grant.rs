//! Native `GET /api/runtime/config`: a runtime grant of any principal kind is presented
//! here, and the machine's effective settings are served on success.

use std::error::Error;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use gobby_core::domain_error::http::python::hub_unavailable;
use gobby_core::grant::presentation::{
    PresentationContext, Rejection, decode_grant_header, verify_static,
};
use gobby_core::grant::{GRANT_HEADER, deployment_token};
use gobby_core::postgres_pool::Pool;
use serde_json::json;

use crate::RuntimeState;
use crate::config::{active_state, json_response, machine_values};
use crate::managed::is_pool_unavailable;
use crate::presentation::principal_revoked;

pub(crate) async fn runtime_config(
    State(state): State<Arc<RuntimeState>>,
    headers: HeaderMap,
) -> Response<Body> {
    // Python's order (runtime_config.py:26-38): the header, the grant service, then the decode.
    let Some(header) = headers.get(GRANT_HEADER).filter(|value| !value.is_empty()) else {
        return grant_required();
    };
    let Some(pool) = &state.pool else {
        return grant_unavailable();
    };
    let token = deployment_token(&state.home);
    let fence = match read_fence(pool, &token).await {
        Ok(Some(fence)) => fence,
        Ok(None) => return grant_unavailable(),
        Err(error) => return hub_failed(error),
    };
    let Some(grant) = header
        .to_str()
        .ok()
        .and_then(|value| decode_grant_header(value).ok())
    else {
        return malformed_grant();
    };
    let context = PresentationContext {
        token: &token,
        fencing_epoch: fence.epoch,
        signing_secret: fence.secret.as_bytes(),
    };
    if let Err(rejection) = verify_static(&grant, &context, unix_now()) {
        return rejection_response(rejection);
    }
    match principal_revoked(&state.home, pool, &grant).await {
        Ok(false) => {}
        Ok(true) => return rejection_response(Rejection::Revoked),
        Err(response) => return *response,
    }
    match active_state(pool, &token).await {
        Ok(Some(active)) => {
            let body = json!({
                "config_revision": active.revision,
                "settings": machine_values(&active),
            });
            let mut response = json_response(StatusCode::OK, body);
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(None) => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "runtime configuration unavailable"}),
        ),
        Err(error) => hub_failed(error),
    }
}

fn grant_required() -> Response<Body> {
    json_response(
        StatusCode::UNAUTHORIZED,
        json!({"detail": "Runtime grant required"}),
    )
}

/// The deployment's fencing epoch and grant-signing secret, read per request so a
/// bumped epoch is seen at once.
pub struct Fence {
    /// The current fencing epoch.
    pub epoch: i64,
    /// The secret used to verify grants for this deployment.
    pub secret: String,
}

/// Read the current signing fence for the deployment, if it has been registered.
pub async fn read_fence(
    pool: &Pool,
    token: &str,
) -> Result<Option<Fence>, Box<dyn std::error::Error + Send + Sync>> {
    let client = pool.get().await?;
    let Some(row) = client
        .query_opt(
            "SELECT fencing_epoch, grant_signing_secret FROM deployment_runtime WHERE deployment_token = $1",
            &[&token],
        )
        .await?
    else {
        return Ok(None);
    };
    let epoch: i64 = row.try_get(0)?;
    let secret: String = row.try_get(1)?;
    Ok(Some(Fence { epoch, secret }))
}

fn rejection_response(rejection: Rejection) -> Response<Body> {
    let status =
        StatusCode::from_u16(rejection.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_response(status, rejection.body())
}

pub(crate) fn grant_unavailable() -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "grant service unavailable"}),
    )
}

pub(crate) fn malformed_grant() -> Response<Body> {
    json_response(
        StatusCode::BAD_REQUEST,
        json!({"detail": "malformed grant"}),
    )
}

/// A failed hub read as Python's app handler answers it (exception_handlers.py:74-134): a pool
/// outage is 503 "Hub temporarily unavailable", anything else 500.
pub(crate) fn hub_failed(error: impl Into<Box<dyn Error + Send + Sync>>) -> Response<Body> {
    let error = error.into();
    if is_pool_unavailable(&*error) {
        tracing::warn!(
            target: "gobby.runtime",
            class = %gobby_core::postgres::error_class(error.as_ref()),
            "gdaemon runtime: hub temporarily unavailable"
        );
        let (status, body) = hub_unavailable();
        return json_response(status, body);
    }
    internal(error)
}

pub(crate) fn internal(error: impl Into<Box<dyn Error + Send + Sync>>) -> Response<Body> {
    let error = error.into();
    internal_with_class(gobby_core::postgres::error_class(error.as_ref()))
}

pub(crate) fn internal_with_class(class: impl std::fmt::Display) -> Response<Body> {
    tracing::error!(
        target: "gobby.runtime",
        %class,
        "gdaemon runtime: grant presentation failed"
    );
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"status": "error", "message": "Internal server error", "error_logged": true}),
    )
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "../tests/common/logging.rs"]
mod logging;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{StatusCode, internal, logging::Recorder};

    #[test]
    fn grant_warning_omits_debug_diagnostics() {
        let marker = "synthetic-grant-debug-marker";
        let records = Arc::new(Mutex::new(Vec::new()));
        let _recording = tracing::subscriber::set_default(Recorder(Arc::clone(&records)));
        let response = internal(std::io::Error::other(marker));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let events = records.lock().unwrap();
        let [(target, level, message)] = events.as_slice() else {
            panic!("expected one presentation error");
        };
        assert_eq!(target, "gobby.runtime");
        assert_eq!(*level, tracing::Level::ERROR);
        assert!(message.contains("grant presentation failed"));
        assert!(
            !message.contains(marker),
            "grant warning printed its Debug payload"
        );
    }
}
