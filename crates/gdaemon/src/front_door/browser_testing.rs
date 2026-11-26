//! The class B step at the front door's serving points: route-table dispatch for every
//! request that is not a forwarded preflight, whatever its entry, and every claim phase.
//!
//! A request whose last `gobby_session` value is a `browser-testing.` cookie, outside
//! `/api/internal/`, is declined while Python owns class B, so Python decides it. Under the
//! native owner the front door decides it as Python's `AuthService.authenticate` and
//! `AuthMiddleware.dispatch` do, once per request.

use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{HeaderMap, Request, Response};
use gobby_core::admission::Refusal;

use super::FrontDoorState;
use super::admission::browser::{
    BrowserTesting, ClassBGate, ClassBRequest, class_b_candidate, confine, decide, gate,
    unauthenticated_status,
};
use super::admission::cookie::session_cookie;
use super::ws;

/// The body a confined request may carry: axum's default body limit, the one a native
/// route's extractors apply. A larger body is refused as an unreadable one.
const CONFINED_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The peer gdaemon observed on the socket, recorded by the front door before routing.
#[derive(Clone, Copy, Debug)]
pub struct ObservedPeer(pub SocketAddr);

/// The local address of the connection a request arrived on, recorded by the accept loop.
/// It stands in for the ASGI `server` address when the `Host` header is unusable.
#[derive(Clone, Copy, Debug)]
pub struct LocalAddress(pub SocketAddr);

/// Marks a request the native class B decision already let through, so a later serving
/// point does not decide it again.
#[derive(Clone, Copy, Debug)]
struct Decided;

/// What a native serving point does with a request after the class B step.
pub enum Step {
    /// Not a class B candidate, or one the native decision let through: serve it as usual.
    Proceed(Request<Body>),
    /// A class B candidate while Python owns class B: the native claim is declined.
    Decline(Request<Body>),
    /// The native decision answered the request.
    Answer(Response<Body>),
}

/// The class B step for one request at a native serving point.
pub async fn step(state: &FrontDoorState, request: Request<Body>) -> Step {
    if request.extensions().get::<Decided>().is_some()
        || !class_b_candidate(request.headers(), request.uri().path())
    {
        return Step::Proceed(request);
    }
    let BrowserTesting::Native { registry, liveness } = &state.browser_testing else {
        return Step::Decline(request);
    };
    let token = session_cookie(request.headers()).unwrap_or_default();
    let websocket = ws::is_upgrade(request.headers());
    let decision = decide(
        registry,
        liveness.as_ref(),
        &ClassBRequest {
            token: &token,
            method: request.method(),
            path: request.uri().path(),
            websocket,
            peer: request
                .extensions()
                .get::<ObservedPeer>()
                .map(|peer| peer.0.ip()),
            host: first_host(request.headers()),
            local: request
                .extensions()
                .get::<LocalAddress>()
                .map(|local| local.0),
        },
    )
    .await;
    let session = match gate(request.method(), request.uri().path(), &decision) {
        ClassBGate::Refuse(refusal) => return Step::Answer(refusal.into_response()),
        ClassBGate::StatusUnauthenticated => return Step::Answer(unauthenticated_status()),
        ClassBGate::PassThrough => return Step::Proceed(decided(request)),
        ClassBGate::Admit => match decision {
            Ok(session) => session,
            Err(refusal) => return Step::Answer(refusal.into_response()),
        },
    };
    let (parts, body) = request.into_parts();
    // An upgrade carries no body, and its connection must stay unread for the upgrade.
    let bytes = if websocket {
        bytes::Bytes::new()
    } else {
        match axum::body::to_bytes(body, CONFINED_BODY_LIMIT).await {
            Ok(bytes) => bytes,
            Err(_) => return Step::Answer(body_refused().into_response()),
        }
    };
    if let Err(refusal) = confine(
        &session,
        parts.uri.path(),
        parts.uri.query(),
        &parts.headers,
        &bytes,
    ) {
        return Step::Answer(refusal.into_response());
    }
    Step::Proceed(decided(Request::from_parts(parts, Body::from(bytes))))
}

fn decided(mut request: Request<Body>) -> Request<Body> {
    request.extensions_mut().insert(Decided);
    request
}

/// The first `Host` header, as Starlette reads it. A value that is not visible ASCII
/// cannot match Starlette's host pattern, so it reads as unusable, like an absent one.
fn first_host(headers: &HeaderMap) -> Option<&str> {
    headers.get("host").and_then(|value| value.to_str().ok())
}

/// The refusal for a body the confinement check could not read.
fn body_refused() -> Refusal {
    Refusal {
        status: axum::http::StatusCode::FORBIDDEN,
        code: None,
        message: std::borrow::Cow::Borrowed("Browser body refused"),
    }
}
