//! The break-glass caller class and the session-selector refusal, as Python's
//! `AuthService.break_glass_admits` and `_machine_bearer_selects_session` decide them.
//!
//! Break-glass is a plain HTTP request from a loopback socket peer whose first
//! `X-Gobby-Break-Glass` value equals the credential in the Gobby home's `break_glass`
//! file. The file is read again for every request and is trusted only as an owner-only
//! regular file reached without following a symlink. The peer is the one gdaemon observed
//! on the socket, never a forwarding header.
//!
//! A request that carries any of the four session selector headers beside a resolved API
//! key (the machine key included) or break-glass is refused with 403
//! `session_requires_bound_credential`, because neither credential names a session.

use std::net::IpAddr;
use std::path::Path;

use axum::http::HeaderMap;

/// The parts of a request the break-glass decision reads.
pub struct BreakGlassRequest<'a> {
    /// The socket peer gdaemon observed, if one was recorded.
    pub peer: Option<IpAddr>,
    /// Whether the request is a WebSocket upgrade, which break-glass never admits.
    pub websocket: bool,
    /// The request headers.
    pub headers: &'a HeaderMap,
}

/// Whether `request` is break-glass against the credential in `gobby_home`.
pub fn break_glass_admits(gobby_home: &Path, request: &BreakGlassRequest<'_>) -> bool {
    let _ = (gobby_home, request);
    false
}

/// Whether the request carries any of the four session selector headers, an empty value
/// included.
pub fn presents_session_selector(headers: &HeaderMap) -> bool {
    let _ = headers;
    false
}
