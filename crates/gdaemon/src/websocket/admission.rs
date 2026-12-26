//! Python's public WebSocket entry decision for the worker-independent form.
//!
//! The front door has already authenticated the upgrade and attached its `Admission`, with
//! any resolved API key, and answered every earlier refusal. This maps that result to the
//! answer Python's owner gives on each entry. The direct entry is Python's API-key
//! listener (`src/gobby/servers/websocket/auth.py:27-90`): it reads the literal
//! `Authorization` value, then the identity the front door verified for an exact `Bearer `
//! key. The browser entry is `auth_service.authenticate` behind `native_bridge.py:157-171`,
//! which refuses with close 4401 after the upgrade. A confined browser reaches this only
//! once the front door's class B step held it to exact `/ws`, a live scope and a loopback
//! peer and Host.

use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, Response, StatusCode};
use gobby_core::admission::Caller;

use super::dispatch::verified_caller;
use super::subscriptions::EntryMode;
use crate::front_door::auth::ResolvedKey;

const MISSING_HEADER: &str = "Unauthorized: Missing Authorization header\n";
const EXPECTED_BEARER: &str = "Unauthorized: Expected Bearer token\n";
const INVALID_TOKEN: &str = "Forbidden: Invalid token\n";

/// Python's browser refusal, sent as the close after the upgrade.
pub(super) const AUTHENTICATION_REQUIRED: &str = "Authentication required";

/// Why Python's owner refuses a public upgrade.
pub(super) enum Refused {
    /// The direct listener answers before the upgrade with this status and raw body.
    Http(StatusCode, &'static str),
    /// The browser entry upgrades, then closes with 4401.
    Close,
}

/// A direct refusal as the `websockets` listener writes it: a status and a plain body.
pub(super) fn raw_response(status: StatusCode, body: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
}

/// The caller Python's owner admits for this upgrade on `entry`, or its refusal.
pub(super) fn decide<B>(entry: EntryMode, request: &Request<B>) -> Result<Caller, Refused> {
    if entry == EntryMode::Direct {
        let authorization = request
            .headers()
            .get(AUTHORIZATION)
            .map(|value| value.as_bytes())
            .unwrap_or_default();
        if authorization.is_empty() {
            return Err(Refused::Http(StatusCode::UNAUTHORIZED, MISSING_HEADER));
        }
        if !authorization.starts_with(b"Bearer ") {
            return Err(Refused::Http(StatusCode::UNAUTHORIZED, EXPECTED_BEARER));
        }
    }
    match entry {
        EntryMode::Direct => verified_caller(entry, request)
            .ok_or(Refused::Http(StatusCode::FORBIDDEN, INVALID_TOKEN)),
        EntryMode::Browser => verified_caller(entry, request)
            .or_else(|| resolved_key(request))
            .ok_or(Refused::Close),
    }
}

/// The refusal on `entry` of a caller whose credential cannot be followed.
pub(super) fn unproven(entry: EntryMode) -> Refused {
    match entry {
        EntryMode::Direct => Refused::Http(StatusCode::FORBIDDEN, INVALID_TOKEN),
        EntryMode::Browser => Refused::Close,
    }
}

/// Python's browser owner reads only the forwarded credential headers and the identity
/// the front door stamped for a resolved key. It never sees a session selector, so a
/// resolved key upgrades as an unbound API-key caller even where native admission refused
/// the selector beside it (ruling 9f369143). The selector confers no scope.
fn resolved_key<B>(request: &Request<B>) -> Option<Caller> {
    let ResolvedKey(key) = request.extensions().get::<ResolvedKey>()?;
    Some(Caller::ApiKey {
        user_id: key.user_id.clone(),
        machine_id: key.machine_id.clone(),
        key_id: key.key_id.clone(),
    })
}
