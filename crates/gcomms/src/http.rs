//! The native communications rows. Only the message list is routed; every other request
//! under the family's prefixes has no handler and is proxied to Python.

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Response, StatusCode};
use axum::routing::get;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use serde_json::{Value, json};

use crate::family::CommsFamily;

pub(crate) const MESSAGES: &str = "/api/comms/messages";

pub(crate) fn router<S: Clone + Send + Sync + 'static>(family: CommsFamily) -> Router<S> {
    Router::new().route(
        MESSAGES,
        get(move |request: Request| {
            let family = family.clone();
            async move { list_messages(&family, request).await }
        }),
    )
}

async fn list_messages(family: &CommsFamily, request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
    if let Err(refusal) = admit(&parts) {
        return refusal.into_response();
    }
    let _ = family;
    unbound()
}

/// Admits the request's verified caller on the message list, or returns the answer that
/// refuses it. Python's agent capability matrix names only `GET /api/comms/channels` among
/// these rows (`src/gobby/servers/auth_service.py:154`), so an agent bearer, renewing or
/// not, is refused as off its matrix. No request to these rows produces a runtime grant, an
/// in-process call or daemon-owned work, and the family declares no browser scope, so the
/// front door has refused a confined caller before this runs.
fn admit(parts: &Parts) -> Result<&Caller, Refusal> {
    match admission::of(parts) {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => {
            Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        Admission::Admitted(
            caller @ (Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. }),
        ) => Ok(caller),
        Admission::Admitted(Caller::Agent(_)) => Err(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
        Admission::Admitted(Caller::AgentRenewal(_)) => Err(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
        Admission::Admitted(Caller::RuntimeGrant(_)) => {
            Err(Refusal::new(StatusCode::FORBIDDEN, None))
        }
        Admission::Admitted(
            Caller::BrowserConfined(_) | Caller::Internal { .. } | Caller::DaemonOwned { .. },
        ) => Err(Refusal::new(StatusCode::FORBIDDEN, None)),
    }
}

/// The typed answer of a row whose native read is not bound yet.
fn unbound() -> Response<Body> {
    json_response(
        StatusCode::NOT_IMPLEMENTED,
        &json!({"status": "error", "message": "communications message reads are not bound"}),
    )
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
