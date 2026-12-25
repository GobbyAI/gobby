//! The class A `gobby_session` cookie: an opaque token whose sha256 is a row in
//! `auth_sessions`, verified the way Python's `AuthStore.validate_session` verifies it.
//!
//! Header values are read as Starlette reads them, decoded as latin-1, so a value that is
//! not visible ASCII still reaches the verifier and is refused there, as Python refuses it.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::header::{AUTHORIZATION, COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use gobby_core::admission::{Admission, Caller, Refusal};
use gobby_core::postgres_pool::{Pool, TransactionError};
use sha2::{Digest, Sha256};

pub(crate) use gobby_core::admission::{is_py_space, py_strip};

/// The browser session cookie's name.
pub const SESSION_COOKIE: &str = "gobby_session";

/// The prefix of a class B cookie value, Python's wire spelling.
pub const BROWSER_COOKIE_PREFIX: &str = "browser-testing.";

/// The code a refusal carries when the session lookup could not be made. It is the
/// front door's existing form for an unavailable hub pool.
const LOOKUP_UNAVAILABLE_CODE: &str = "key_resolver_unavailable";
const LOOKUP_UNAVAILABLE_MESSAGE: &str = "API key resolver unavailable";

/// The `gobby_session` value as Starlette's `request.cookies` reads it: every `Cookie`
/// header is parsed in order, and the last value for the name wins.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let mut found = None;
    for header in headers.get_all(COOKIE) {
        let text = latin1(header);
        // Starlette's `cookie_parser`, adapted from Django.
        for chunk in text.split(';') {
            let (key, value) = chunk.split_once('=').unwrap_or(("", chunk));
            if py_strip(key) == SESSION_COOKIE {
                found = Some(unquote(py_strip(value)));
            }
        }
    }
    found
}

/// The sha256 hex of the token's UTF-8 bytes, the value `auth_sessions.token_hash` holds.
pub fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The class A token when Python's legacy order reaches the cookie: the cookie is present,
/// is not a class B value, and no `Authorization: Bearer` credential decides first.
pub fn class_a_candidate(headers: &HeaderMap) -> Option<String> {
    if bearer_scheme(headers) {
        return None;
    }
    session_cookie(headers).filter(|token| !token.starts_with(BROWSER_COOKIE_PREFIX))
}

/// Whether `Authorization` names the bearer scheme, which Python's legacy order decides
/// before it reads the cookie.
pub fn bearer_scheme(headers: &HeaderMap) -> bool {
    bearer_token(headers).is_some()
}

/// The credential after the bearer scheme, split as Python's
/// `authorization.split(maxsplit=1)` splits it: `None` when `Authorization` does not name
/// the bearer scheme, and `Some(None)` when it names the scheme with nothing after it.
/// The token keeps any trailing whitespace, as Python's second part does.
pub fn bearer_token(headers: &HeaderMap) -> Option<Option<String>> {
    let text = latin1(headers.get(AUTHORIZATION)?);
    let rest = text.trim_start_matches(is_py_space);
    let (scheme, after) = rest.split_at(rest.find(is_py_space).unwrap_or(rest.len()));
    // `parts[0].casefold() == "bearer"`. No latin-1 character other than ASCII casefolds
    // into "bearer", so an ASCII case-insensitive comparison is exact.
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = after.trim_start_matches(is_py_space);
    Some((!token.is_empty()).then(|| token.to_owned()))
}

/// The admission for a class A token through `verifier`. An empty token is refused
/// without a lookup; a non-empty one with no verifier configured is refused as a lookup
/// that cannot be made.
pub async fn verify_cookie(verifier: Option<&SessionCookieVerifier>, token: &str) -> Admission {
    match verifier {
        Some(verifier) => verifier.verify(token).await,
        None if token.is_empty() => session_invalid(),
        None => lookup_unavailable(),
    }
}

/// Verifies class A tokens against `auth_sessions` through the hub pool. Its statements have
/// no time bound: Python's hub bounds a statement only under an active operation deadline
/// (`src/gobby/storage/hub/postgres_pool.py:405-425`), and request authentication opens none.
pub struct SessionCookieVerifier {
    pool: Arc<Pool>,
    clock: Clock,
}

/// The host clock a session's expiry is compared against.
type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

impl SessionCookieVerifier {
    /// A verifier reading through `pool`, comparing expiry against the host clock.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self::with_clock(pool, Arc::new(SystemTime::now))
    }

    /// A verifier reading through `pool`, comparing expiry against `clock`.
    pub fn with_clock(pool: Arc<Pool>, clock: Clock) -> Self {
        Self { pool, clock }
    }

    /// The admission for a class A token: the session's user when its row is live, and a
    /// 401 `session_invalid` refusal otherwise. An expired row is deleted, as Python does.
    /// A lookup that cannot be made is refused with a 503, never admitted.
    pub async fn verify(&self, token: &str) -> Admission {
        if token.is_empty() {
            return session_invalid();
        }
        match self.user_for_hash(&token_hash(token)).await {
            Ok(Some(user_id)) => Admission::Admitted(Caller::Browser { user_id }),
            Ok(None) => session_invalid(),
            Err(error) => {
                tracing::warn!(error = %error, "session cookie lookup failed");
                lookup_unavailable()
            }
        }
    }

    /// The user of the live class A session whose token hash is `hash`, or `None` when no
    /// live row has it. A lookup that cannot be made is an error, never a `None`.
    pub(crate) async fn user_for_hash(&self, hash: &str) -> anyhow::Result<Option<String>> {
        Ok(self.live(hash).await?.map(|(user_id, _)| user_id))
    }

    /// [`SessionCookieVerifier::user_for_hash`] with the time the session has left.
    pub(crate) async fn remaining_for_hash(
        &self,
        hash: &str,
    ) -> anyhow::Result<Option<(String, Duration)>> {
        Ok(self.live(hash).await?.map(|(user_id, expires_at)| {
            let left = expires_at.duration_since((self.clock)());
            (user_id, left.unwrap_or_default())
        }))
    }

    async fn live(&self, hash: &str) -> anyhow::Result<Option<(String, SystemTime)>> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT user_id::text, expires_at FROM auth_sessions WHERE token_hash = $1",
                &[&hash],
            )
            .await?;
        // The read's checkout goes back before the delete takes its own.
        drop(client);
        let Some(row) = row else {
            return Ok(None);
        };
        // Python's `utc_now() > expires_at`: strictly past expiry on the daemon host's clock,
        // whatever the hub's clock reads.
        let expires_at: SystemTime = row.try_get(1)?;
        if (self.clock)() > expires_at {
            // `AuthStore.delete_session`: the row named by the hash is removed on read.
            let deleted = self
                .pool
                .transaction(None, async |txn| {
                    txn.execute("DELETE FROM auth_sessions WHERE token_hash = $1", &[&hash])
                        .await
                        .map(drop)
                })
                .await;
            match deleted {
                // A standby or superseded daemon still refuses the expired session; only the
                // delete, a write, waits for the lease.
                Ok(()) | Err(TransactionError::Stale(_)) => {}
                Err(error) => return Err(error.into()),
            }
            return Ok(None);
        }
        Ok(Some((row.try_get(0)?, expires_at)))
    }
}

fn session_invalid() -> Admission {
    Admission::Rejected(Refusal::new(
        StatusCode::UNAUTHORIZED,
        Some("session_invalid"),
    ))
}

/// The 503 refusal for an authority lookup that could not be made: the front door's
/// existing form for an unavailable hub pool.
pub(super) fn lookup_unavailable() -> Admission {
    Admission::Rejected(Refusal {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: Some(LOOKUP_UNAVAILABLE_CODE),
        message: Cow::Borrowed(LOOKUP_UNAVAILABLE_MESSAGE),
    })
}

/// The header value decoded as latin-1, as Starlette's `Headers` decodes it.
pub(crate) fn latin1(value: &HeaderValue) -> String {
    value
        .as_bytes()
        .iter()
        .map(|&byte| char::from(byte))
        .collect()
}

/// `http.cookies._unquote`: a value wrapped in double quotes loses them, and inside it
/// a backslash before three octal digits (the first 0-3) is that character, and a
/// backslash before any other character but a newline is that character.
fn unquote(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < 2 || chars[0] != '"' || chars[chars.len() - 1] != '"' {
        return value.to_owned();
    }
    let inner = &chars[1..chars.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut index = 0;
    while index < inner.len() {
        let current = inner[index];
        if current == '\\' {
            if let Some(octal) = octal_escape(&inner[index + 1..]) {
                out.push(octal);
                index += 4;
                continue;
            }
            if let Some(&next) = inner.get(index + 1)
                && next != '\n'
            {
                out.push(next);
                index += 2;
                continue;
            }
        }
        out.push(current);
        index += 1;
    }
    out
}

/// The character for `[0-3][0-7][0-7]` at the start of `rest`, if it is there.
fn octal_escape(rest: &[char]) -> Option<char> {
    let [first, second, third, ..] = rest else {
        return None;
    };
    let digit = |c: char, max: char| ('0'..=max).contains(&c).then(|| c as u32 - '0' as u32);
    let value = digit(*first, '3')? * 64 + digit(*second, '7')? * 8 + digit(*third, '7')?;
    char::from_u32(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_py_space_takes_the_latin1_characters_python_isspace_takes() {
        // `[chr(c) for c in range(256) if chr(c).isspace()]` in Python.
        let python: Vec<u32> = (0x09..=0x0d)
            .chain(0x1c..=0x20)
            .chain([0x85, 0xa0])
            .collect();
        let native: Vec<u32> = (0u32..=0xff)
            .filter(|&code| char::from_u32(code).is_some_and(is_py_space))
            .collect();
        assert_eq!(native, python);
    }

    #[test]
    fn py_strip_strips_python_whitespace_from_both_ends() {
        assert_eq!(py_strip("\x1f\t #3 \x0b"), "#3");
        assert_eq!(py_strip("\u{a0}a b\u{85}"), "a b");
        assert_eq!(py_strip(" \t\n"), "");
    }
}
