//! The Sessions reads a confined browser caller reaches.
//!
//! The usage read counts one project, the confinement's own when the query names none.
//! Each of the others addresses one session, which the handlers resolve within the
//! confinement's project, so another project's session reads as a 404. Every other path
//! has no scope.

use axum::http::Method;
use gobby_core::admission::{BrowserScope, ObjectScope};

/// The last segment of the rendered-messages read.
pub(crate) const MESSAGES: &str = "/messages";
/// The last segment of the token-events read.
pub(crate) const TOKEN_EVENTS: &str = "/token-events";
/// The usage read.
pub(crate) const USAGE: &str = "/api/sessions/usage";
/// The last segment of the changed-files read.
const CHANGES: &str = "/changes";
/// The last segments of the file-diff read.
const DIFF: &str = "/changes/diff";
/// The names beneath `/api/sessions/` that are routes of their own, never a session id.
const LITERALS: [&str; 10] = [
    "usage",
    "register",
    "update_status",
    "update_summary",
    "bulk-move",
    "statusline",
    "find_current",
    "find_by_terminal_context",
    "web-chat",
    "restore-transcripts",
];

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

/// Whether this is the usage read, which selects a project instead of one session.
pub(crate) fn usage_read(method: &Method, path: &str) -> bool {
    method == Method::GET && path == USAGE
}

/// Whether this is a session's detail, changes or diff read. A GET of a path Python serves
/// only as a POST names no session, so it stays with Python.
pub(crate) fn object_read(method: &Method, path: &str) -> bool {
    session_read(method, path, "").is_some_and(|id| !LITERALS.contains(&id))
        || [CHANGES, DIFF]
            .iter()
            .any(|read| session_read(method, path, read).is_some())
}

/// The browser scope of the Sessions family.
pub(crate) struct SessionsScope;

impl BrowserScope for SessionsScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        if usage_read(method, path) {
            return Some(ObjectScope::ProjectSelector);
        }
        (object_read(method, path)
            || [MESSAGES, TOKEN_EVENTS]
                .iter()
                .any(|read| session_read(method, path, read).is_some()))
        .then_some(ObjectScope::Object { kind: "session" })
    }
}
