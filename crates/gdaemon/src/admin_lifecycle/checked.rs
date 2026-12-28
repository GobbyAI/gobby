use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
#[cfg(any(unix, windows))]
use gobby_core::family::BackendStatus;
use gobby_core::pid_file::{CheckedDaemonIdentity, read_checked_daemon};
use serde_json::{Value, json};

use super::ports::AdminLifecyclePorts;
use super::{admission, bodies, handlers};
use crate::front_door::FrontDoorState;
use crate::front_door::health::{self, BackendState};
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionState};

const IDENTITY_HEADER: &str = "x-gobby-stop-identity";

pub(super) async fn shutdown(
    state: &FrontDoorState,
    parts: &Parts,
) -> Result<Value, Box<Response<Body>>> {
    let caller = admission::checked_operator(state, parts)?;
    let Some(backend) = backend_state(state) else {
        return Err(Box::new(bodies::unavailable(state)));
    };
    let expected = requested_identity(parts).ok_or_else(|| {
        Box::new(bodies::response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"status": "invalid_stop_identity"}),
        ))
    })?;
    let Some(ports) = state.context.extension::<AdminLifecyclePorts>() else {
        return Err(Box::new(bodies::unavailable(state)));
    };
    let admitted = ports.stop.admitted_under();
    if ports.stop.in_progress() {
        return Err(Box::new(bodies::shutdown_in_progress()));
    }
    let identity = require_current(state, &expected)?;
    if state.client.forwards() {
        let admission = state.admission.as_ref().map(AdmissionHandle::snapshot);
        if !admission.is_some_and(|snapshot| snapshot.state == AdmissionState::Open) {
            let mut body = health::unavailable_body(
                state.target,
                backend,
                state.backend_wait().as_deref(),
                admission,
            );
            if matches!(backend, BackendState::Down) && admission.is_some() {
                body["daemon_identity"] = json!(identity);
            }
            return Err(Box::new(health::json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                body,
                true,
            )));
        }
    }
    handlers::shutdown(state, &ports, parts, &caller, admitted, Some(&identity)).await
}

fn requested_identity(parts: &Parts) -> Option<CheckedDaemonIdentity> {
    let all = parts.headers.get_all(IDENTITY_HEADER);
    let mut values = all.iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    serde_json::from_slice(value.as_bytes()).ok()
}

fn backend_state(state: &FrontDoorState) -> Option<BackendState> {
    #[cfg(any(unix, windows))]
    if let Some(runtime) = &state.runtime {
        if runtime.standby() {
            return None;
        }
        return match &*runtime.backend.borrow() {
            BackendStatus::Starting { .. } => Some(BackendState::Starting),
            BackendStatus::Backoff { .. } => Some(BackendState::Down),
            BackendStatus::Standby | BackendStatus::Refused { .. } | BackendStatus::Stopped => None,
        };
    }
    Some(state.backend_state)
}

pub(super) fn require_current(
    state: &FrontDoorState,
    expected: &CheckedDaemonIdentity,
) -> Result<CheckedDaemonIdentity, Box<Response<Body>>> {
    let current = read_checked_daemon(&state.context.home().join("gobby.pid"));
    match current {
        Ok(Some(identity)) if identity.pid == std::process::id() && identity == *expected => {
            Ok(identity)
        }
        _ => Err(Box::new(bodies::response(
            StatusCode::CONFLICT,
            json!({"status": "stop_identity_mismatch"}),
        ))),
    }
}
