//! The class B step at the front door's serving points: route-table dispatch for every
//! request that is not a forwarded preflight, whatever its entry, and every claim phase.
//!
//! A request whose last `gobby_session` value is a class B cookie, outside
//! `/api/internal/`, is declined while Python owns class B, so Python decides it. The one
//! exception is `/mcp`, which serves no class B session: there the front door refuses the
//! methods Python's route gate would let through (see [`mcp_refusal`]). Under the native
//! owner the front door decides a candidate as Python's `AuthService.authenticate` and
//! `AuthMiddleware.dispatch` do, once per request.

use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{Extensions, HeaderMap, Method, Request, Response, StatusCode};
use gobby_core::admission::{Confinement, Refusal};

use super::FrontDoorState;
use super::admission::browser::{
    BrowserTesting, ClassBGate, ClassBRequest, class_b_candidate, confine, decide, gate,
    route_allowed, unauthenticated_status,
};
use super::admission::cookie::session_cookie;
use super::{request_path, ws};
use crate::mcp::surface::MCP_PATH;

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
/// point does not decide it again. It carries the admitted session's confinement, or
/// `None` when the request passes through unauthenticated.
#[derive(Clone, Debug)]
struct Decided(Option<Confinement>);

/// What the native class B decision let this request through as: `Some(Some(_))` for an
/// admitted session, `Some(None)` for a request that passes through unauthenticated, and
/// `None` when no native decision was made.
pub(crate) fn decided_confinement(extensions: &Extensions) -> Option<Option<&Confinement>> {
    extensions
        .get::<Decided>()
        .map(|decided| decided.0.as_ref())
}

/// What a native serving point does with a request after the class B step.
pub enum Step {
    /// Not a class B candidate, or one the native decision let through: serve it as usual.
    Proceed(Request<Body>),
    /// A class B candidate while Python owns class B, which [`mcp_refusal`] does not answer:
    /// the native claim is declined.
    Decline(Request<Body>),
    /// The native decision, or [`mcp_refusal`], answered the request.
    Answer(Response<Body>),
}

/// The class B step for one request at a native serving point.
pub async fn step(state: &FrontDoorState, request: Request<Body>) -> Step {
    // Python decides on the decoded path, so the candidacy, the route gate and the
    // confinement project segment read it too.
    let path = request_path::of(&request).into_owned();
    if request.extensions().get::<Decided>().is_some()
        || !class_b_candidate(request.headers(), &path)
    {
        return Step::Proceed(request);
    }
    let BrowserTesting::Native { registry, liveness } = &state.browser_testing else {
        return match mcp_refusal(request.method(), &path) {
            Some(refusal) => Step::Answer(refusal.into_response()),
            None => Step::Decline(request),
        };
    };
    let token = session_cookie(request.headers()).unwrap_or_default();
    let websocket = ws::is_upgrade(request.headers());
    let decision = decide(
        registry,
        liveness.as_ref(),
        &ClassBRequest {
            token: &token,
            method: request.method(),
            path: &path,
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
    let session = match gate(request.method(), &path, &decision) {
        ClassBGate::Refuse(refusal) => return Step::Answer(refusal.into_response()),
        ClassBGate::StatusUnauthenticated => return Step::Answer(unauthenticated_status()),
        ClassBGate::PassThrough => return Step::Proceed(decided(request, None)),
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
    if let Err(refusal) = confine(&session, &path, parts.uri.query(), &parts.headers, &bytes) {
        return Step::Answer(refusal.into_response());
    }
    let confinement = Confinement {
        user_id: session.user_id,
        project_id: session.claims.project_id,
        session_id: Some(session.claims.session_id),
        run_id: session.claims.agent_run_id,
        // Python keeps the expiry as float Unix seconds; whole seconds are kept here.
        expires_at: session.expires_at as i64,
    };
    let request = Request::from_parts(parts, Body::from(bytes));
    Step::Proceed(decided(request, Some(confinement)))
}

/// The refusal a class B candidate meets on `/mcp` while Python owns class B, for a method
/// Python's route gate lets through: the one [`super::admission::scope_refusal`] gives on a
/// route no browser scope serves. It reads neither the cookie's session nor any other
/// header. Every other method is left to Python, whose route gate refuses it.
fn mcp_refusal(method: &Method, path: &str) -> Option<Refusal> {
    (path == MCP_PATH && route_allowed(method, path))
        .then(|| Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")))
}

fn decided(mut request: Request<Body>, confinement: Option<Confinement>) -> Request<Body> {
    request.extensions_mut().insert(Decided(confinement));
    request
}

/// The first `Host` header, as Starlette reads it. A value that is not visible ASCII
/// cannot match Starlette's host pattern, so it reads as unusable, like an absent one.
pub(crate) fn first_host(headers: &HeaderMap) -> Option<&str> {
    headers.get("host").and_then(|value| value.to_str().ok())
}

/// The refusal for a body the confinement check could not read.
fn body_refused() -> Refusal {
    Refusal {
        status: StatusCode::FORBIDDEN,
        code: None,
        message: std::borrow::Cow::Borrowed("Browser body refused"),
    }
}
