//! The Sessions reads a confined browser caller reaches.
//!
//! Both address one session, which the handlers resolve within the confinement's
//! project, so another project's session reads as a 404. Every other path has no scope.

use axum::http::Method;
use gobby_core::admission::{BrowserScope, ObjectScope};

/// The last segment of the rendered-messages read.
pub(crate) const MESSAGES: &str = "/messages";
/// The last segment of the token-events read.
pub(crate) const TOKEN_EVENTS: &str = "/token-events";

/// The session id a `GET /api/sessions/{id}` read ending in `read` names. The claims and
/// the scope share this match, so a claimed read is always a scoped one.
pub(crate) fn session_read<'a>(method: &Method, path: &'a str, read: &str) -> Option<&'a str> {
    if method != Method::GET {
        return None;
    }
    path.strip_prefix("/api/sessions/")?
        .strip_suffix(read)
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

/// The browser scope of the Sessions family.
pub(crate) struct SessionsScope;

impl BrowserScope for SessionsScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        [MESSAGES, TOKEN_EVENTS]
            .iter()
            .any(|read| session_read(method, path, read).is_some())
            .then_some(ObjectScope::Object { kind: "session" })
    }
}
