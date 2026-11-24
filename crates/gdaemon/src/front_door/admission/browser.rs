//! The class B `browser-testing.` cookie: a process-bound, revocable session confined to
//! one project and run, verified the way Python's `BrowserSessions` verifies it.
//!
//! The registry signs each token with a random key held for this process and keeps the
//! active sessions in memory. While Python owns class B, the front door declines the
//! native claim for any request that carries such a cookie, so Python serves it.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use gobby_core::admission::{AgentClaims, Refusal};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

pub use super::cookie::BROWSER_COOKIE_PREFIX;

/// How long a minted session stays valid, in seconds.
pub const SESSION_SECONDS: f64 = 3600.0;

/// The most sessions held at once; minting past it evicts the oldest.
pub const ACTIVE_LIMIT: usize = 1024;

/// The longest token the registry reads.
pub const TOKEN_LIMIT: usize = 8192;

/// Which side owns class B cookies. While Python owns them, the front door declines the
/// native claim for a request that carries one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BrowserTestingOwner {
    /// Python mints and verifies class B cookies (the compiled default).
    #[default]
    Python,
    /// The native registry verifies class B cookies.
    Native,
}

/// The wall clock the registry reads, in Unix seconds.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// An active session: the user it was minted for and the capability that backs it.
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserSession {
    /// The user the cookie was minted for.
    pub user_id: String,
    /// The capability the cookie is confined by.
    pub claims: AgentClaims,
    /// Expiry, in Unix seconds.
    pub expires_at: f64,
}

/// The process's class B sessions and their signing key.
pub struct BrowserTestingRegistry {
    _private: (),
}

impl BrowserTestingRegistry {
    /// A registry with a fresh random key, reading the system clock.
    pub fn new() -> Self {
        Self { _private: () }
    }

    /// A registry with a fresh random key, reading `clock`.
    pub fn with_clock(clock: Clock) -> Self {
        let _ = clock;
        Self { _private: () }
    }

    /// Mints a token for `user_id`, confined by `claims`.
    pub fn mint(&self, user_id: &str, claims: &AgentClaims) -> String {
        let _ = (user_id, claims);
        String::new()
    }

    /// The live session `token` names, if its signature holds and it has not expired.
    pub fn get(&self, token: &str) -> Option<BrowserSession> {
        let _ = token;
        None
    }

    /// Ends the session `token` names.
    pub fn revoke(&self, token: &str) {
        let _ = token;
    }
}

impl Default for BrowserTestingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether the request is a class B candidate: the last `gobby_session` value starts with
/// the class B prefix, and the path is not under `/api/internal/`.
pub fn class_b_candidate(headers: &HeaderMap, path: &str) -> bool {
    let _ = (headers, path);
    false
}

/// Python's `browser_route_allowed`: the routes a class B session may reach.
pub fn route_allowed(method: &Method, path: &str) -> bool {
    let _ = (method, path);
    false
}

/// Python's `browser_selectors_match`, with the session keys checked whenever a session
/// is given: every project and session selector at any depth must equal the claim.
pub fn selectors_match(body: &Value, project_id: &str, session_id: Option<&str>) -> bool {
    let _ = (body, project_id, session_id);
    false
}

/// Whether the capability behind a class B session is still live, read on every request.
pub trait CapabilityLiveness: Send + Sync {
    /// True while the session, agent run or managed execution `claims` names is live.
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool>;
}

/// The inputs of a class B decision.
pub struct ClassBRequest<'a> {
    /// The `gobby_session` cookie value.
    pub token: &'a str,
    /// The request method.
    pub method: &'a Method,
    /// The request path.
    pub path: &'a str,
    /// True for a WebSocket upgrade.
    pub websocket: bool,
    /// The peer observed on the socket, if any.
    pub peer: Option<IpAddr>,
    /// The `Host` header value, if any.
    pub host: Option<&'a str>,
    /// The local address of the listener that accepted the request, if known. The host is
    /// read from it when the `Host` header is absent, unparsable or names an invalid port,
    /// as Starlette's `URL` falls back to the ASGI `server` address.
    pub local: Option<SocketAddr>,
}

/// The class B decision in Python's order: the registry entry, the backing capability's
/// liveness, a loopback peer and Host, then the route.
pub async fn decide(
    registry: &BrowserTestingRegistry,
    liveness: &dyn CapabilityLiveness,
    request: &ClassBRequest<'_>,
) -> Result<BrowserSession, Refusal> {
    let _ = (registry, liveness, request);
    Err(unimplemented())
}

/// The confinement checks for an admitted session, in Python's order: session headers,
/// then the body, then the project selectors.
pub fn confine(
    session: &BrowserSession,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), Refusal> {
    let _ = (session, path, query, headers, body);
    Ok(())
}

/// What the front door does with a class B decision on one route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassBGate {
    /// The session is admitted; the confinement checks run next.
    Admit,
    /// The request reaches its handler unauthenticated.
    PassThrough,
    /// The answer is `{"authenticated": false}`.
    StatusUnauthenticated,
    /// The request is refused.
    Refuse(Refusal),
}

/// The disposition of a class B decision on `method` and `path`.
pub fn gate(method: &Method, path: &str, decision: &Result<BrowserSession, Refusal>) -> ClassBGate {
    let _ = (method, path, decision);
    ClassBGate::Refuse(unimplemented())
}

/// The `/api/auth/status` answer for a refused class B cookie.
pub fn unauthenticated_status() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}

fn unimplemented() -> Refusal {
    Refusal::new(StatusCode::NOT_IMPLEMENTED, Some("unimplemented"))
}
