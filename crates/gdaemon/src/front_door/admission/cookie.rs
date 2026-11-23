//! The class A `gobby_session` cookie: an opaque token whose sha256 is a row in
//! `auth_sessions`, verified the way Python's `AuthStore.validate_session` verifies it.

use std::sync::Arc;

use axum::http::HeaderMap;
use gobby_core::admission::Admission;
use gobby_core::postgres_pool::Pool;

/// The browser session cookie's name.
pub const SESSION_COOKIE: &str = "gobby_session";

/// The prefix of a class B (`browser-testing.`) cookie value.
pub const BROWSER_COOKIE_PREFIX: &str = "browser-testing.";

/// The `gobby_session` value as Starlette's `request.cookies` reads it: every `Cookie`
/// header is parsed in order, and the last value for the name wins.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let _ = headers;
    None
}

/// The sha256 hex of the token's UTF-8 bytes, the value `auth_sessions.token_hash` holds.
pub fn token_hash(token: &str) -> String {
    let _ = token;
    String::new()
}

/// The class A token when Python's legacy order reaches the cookie: the cookie is present,
/// is not a class B value, and no `Authorization: Bearer` credential decides first.
pub fn class_a_candidate(headers: &HeaderMap) -> Option<String> {
    let _ = headers;
    None
}

/// Verifies class A tokens against `auth_sessions` through the hub pool.
pub struct SessionCookieVerifier {
    pool: Arc<Pool>,
}

impl SessionCookieVerifier {
    /// A verifier reading through `pool`.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// The admission for a class A token: the session's user when its row is live, and a
    /// 401 `session_invalid` refusal otherwise. An expired row is deleted, as Python does.
    pub async fn verify(&self, token: &str) -> Admission {
        let _ = (&self.pool, token);
        Admission::Unauthenticated
    }
}
