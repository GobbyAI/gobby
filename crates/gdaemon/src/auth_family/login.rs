//! `POST /api/auth/login`: verify an email and password, then open an auth session and set
//! its `gobby_session` cookie.
//!
//! A port of `login` (`src/gobby/servers/routes/auth.py:137-179`). The body is read and
//! validated first, then the failed-login limiter decides, then the password is verified
//! against the user's stored hash, or the dummy hash for an unknown or malformed email
//! (`src/gobby/servers/auth_service.py:739-747`).

use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::Arc;

use anyhow::Context as _;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use gobby_core::admission::{Refusal, py_strip};
use gobby_core::database_concurrency::pool_budget::PoolBudget;
use gobby_core::postgres_pool::Pool;
use tokio::sync::Semaphore;

use super::body::{LoginRequest, PyStr, UnicodeEncodeError, read_request_body};
use super::keys::no_database;
use super::limiter::{
    KeyConfig, LoginLimiter, MonotonicClock, SystemClock, lockout_response, login_client_key,
};
use super::password::{
    Argon2idKdf, DUMMY_PASSWORD_HASH, PasswordKdf, is_canonical_hash, verify_password_hash_with,
};
use super::sessions::AuthSessions;
use super::status::{global_handler_answer, log_uncaught};
use crate::front_door::admission::cookie::SESSION_COOKIE;

const METHOD: &str = "POST";
pub(super) const PATH: &str = "/api/auth/login";

/// The 401 for a failed verification (`src/gobby/servers/routes/auth.py:149-152`).
const INVALID_CREDENTIALS_BODY: &str = r#"{"ok":false,"error":"Invalid email or password"}"#;
/// The 200 for a login that opened a session (`src/gobby/servers/routes/auth.py:162`).
const SUCCESS_BODY: &str = r#"{"ok":true}"#;
/// The cookie's `Max-Age` with remember-me: 30 days (`src/gobby/servers/routes/auth.py:172`).
const REMEMBER_ME_MAX_AGE: u64 = 30 * 24 * 60 * 60;
/// The longest email `normalize_user_email` accepts (`src/gobby/identity.py:44`).
const MAX_EMAIL_LEN: usize = 254;

/// What login reads besides the request: the hub's users and sessions, the verification
/// permits and failed-login limiter it shares with `keys/bootstrap`, and the password
/// derivation.
pub struct Login<K = Argon2idKdf, C = SystemClock> {
    pool: Option<Arc<Pool>>,
    verifications: Arc<Semaphore>,
    limiter: Arc<LoginLimiter<C>>,
    kdf: Arc<K>,
}

impl<K, C> Login<K, C>
where
    K: PasswordKdf + Send + Sync + 'static,
    C: MonotonicClock + 'static,
{
    /// Login over the hub `pool`, or with no hub database when `pool` is `None`, verifying with
    /// `kdf` under one of `verifications`' permits and counting failures in `limiter`.
    pub fn new(
        pool: Option<Arc<Pool>>,
        verifications: Arc<Semaphore>,
        limiter: Arc<LoginLimiter<C>>,
        kdf: Arc<K>,
    ) -> Self {
        Self {
            pool,
            verifications,
            limiter,
            kdf,
        }
    }

    /// Answer one login request from `peer`, keyed under `config` as Python keys it.
    ///
    /// A database error answers 503 `key_resolver_unavailable`, the front door's form for an
    /// unavailable hub, where Python's global handler answers 500. The limiter moves as
    /// Python's does around the failing call: a failed user lookup counts nothing, and a
    /// failed session insert follows the reset. A password Python cannot encode is no database
    /// error: it answers the global handler's 500 and counts nothing. Neither is a lookup with no
    /// hub database to read, which answers the same.
    pub async fn serve(
        &self,
        peer: Option<IpAddr>,
        config: Option<KeyConfig<'_>>,
        headers: &HeaderMap,
        body: Body,
    ) -> Response<Body> {
        // FastAPI reads and validates the body before the handler runs.
        let request = match read_request_body(headers, body).await {
            Ok(read) => match read.validate::<LoginRequest>() {
                Ok(request) => request,
                Err(answer) => return *answer,
            },
            Err(answer) => return *answer,
        };
        let client_id = login_client_key(peer, headers, config);
        if let Some(retry_after) = self.limiter.retry_after(&client_id) {
            return lockout_response(retry_after);
        }
        let verified = verify_password(
            self.pool.as_deref(),
            &self.verifications,
            &self.kdf,
            &request.email,
            &request.password,
        )
        .await;
        let (user_id, verified_hash) = match verified {
            Ok(Some(credential)) => credential,
            Ok(None) => return self.invalid_credentials(&client_id),
            Err(error) if self.pool.is_none() || error.is::<UnicodeEncodeError>() => {
                return global_handler_answer(METHOD, PATH, &error);
            }
            Err(error) => return unavailable(&error),
        };
        // The attempt counts as verified even if session storage is unavailable.
        self.limiter.reset(&client_id);
        // `_get_auth_store`'s 503, never reached: only a hub verifies a user.
        let Some(pool) = &self.pool else {
            return no_database();
        };
        let session = match AuthSessions::new(Arc::clone(pool))
            .create_verified(&user_id, &verified_hash, request.remember_me)
            .await
        {
            Ok(Some(session)) => session,
            Ok(None) => return self.invalid_credentials(&client_id),
            Err(error) => return unavailable(&error),
        };
        let mut response = json_response(StatusCode::OK, SUCCESS_BODY);
        match HeaderValue::from_str(&session_cookie(&session.token, request.remember_me)) {
            Ok(cookie) => {
                response.headers_mut().insert(SET_COOKIE, cookie);
            }
            // The token is 64 hex digits, always a valid header value.
            Err(error) => return unavailable(&error.into()),
        }
        tracing::info!(
            client_id = %client_id,
            remember_me = request.remember_me,
            "Login succeeded"
        );
        response
    }

    fn invalid_credentials(&self, client_id: &str) -> Response<Body> {
        self.limiter.record_failure(client_id);
        tracing::warn!(%client_id, "Failed login attempt");
        json_response(StatusCode::UNAUTHORIZED, INVALID_CREDENTIALS_BODY)
    }
}

/// `AuthService.verify_password` (`src/gobby/servers/auth_service.py:739-747`), which login
/// and `keys/bootstrap` both call. Return the user ID and the verified hash so session
/// creation can check that the password is still current.
/// An email `normalize_user_email` refuses, or one no user holds, is checked against the
/// dummy hash, so it costs the same derivation as a wrong password.
///
/// Python runs all of it, the user lookup included, on one thread of the database executor
/// (`src/gobby/servers/http.py:587-589`, `src/gobby/app_context.py:173-177`), whose
/// `executor_max_workers` threads bound how many run at once; the rest wait in its queue and
/// none is refused. One of `permits`, sized by [`verification_permits`], stands for that
/// thread: it is awaited before the lookup and held until the derivation returns, even when
/// the request is dropped first, as Python's thread runs on after its caller is cancelled.
///
/// # Errors
///
/// The user lookup failed, or had no `pool` to read (Python's `None.fetchone`,
/// `src/gobby/storage/users.py:114-119`), both before any derivation. Or the lookup succeeded and
/// `password` holds a lone surrogate: a [`UnicodeEncodeError`], raised where Python encodes the
/// password for the derivation.
pub(super) async fn verify_password<K>(
    pool: Option<&Pool>,
    permits: &Arc<Semaphore>,
    kdf: &Arc<K>,
    email: &PyStr,
    password: &PyStr,
) -> anyhow::Result<Option<(String, String)>>
where
    K: PasswordKdf + Send + Sync + 'static,
{
    // The permits are never closed, so this waits and is never refused.
    let permit = Arc::clone(permits).acquire_owned().await?;
    // An email with a lone surrogate matches no pattern, so `normalize_user_email` refuses it.
    let user = match email.as_str().and_then(normalize_user_email) {
        Some(email) => {
            let pool = pool.context("no hub database is configured")?;
            user_by_email(pool, email).await?
        }
        None => None,
    };
    let stored_hash = user
        .as_ref()
        .map_or(DUMMY_PASSWORD_HASH, |(_, hash)| hash.as_str())
        .to_owned();
    let kdf = Arc::clone(kdf);
    let password = password.clone();
    // Argon2id is CPU-bound work, as Python runs it on the executor's thread.
    let matches = tokio::task::spawn_blocking(move || {
        let matches = match password.encode() {
            Ok(password) => Ok(verify_password_hash_with(
                kdf.as_ref(),
                password,
                &stored_hash,
            )),
            // Python encodes the password only to derive under a canonical hash.
            Err(_) if !is_canonical_hash(&stored_hash) => Ok(false),
            Err(error) => Err(error),
        };
        drop(permit);
        matches
    })
    .await??;
    Ok(user.filter(|_| matches))
}

/// The verification permits login and `keys/bootstrap` share: one per thread of Python's
/// database executor, whose size is the resolved `database_concurrency.executor_max_workers`
/// (`src/gobby/runner_init/storage.py:104-111`).
pub fn verification_permits(budget: &PoolBudget) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(
        budget.resolution.executor_max_workers as usize,
    ))
}

/// `LocalUserManager.get_by_email` after normalization: the id and stored hash of the user
/// whose email matches case-insensitively (`src/gobby/storage/users.py:113-119`). The statement
/// has no time bound, as Python's has none outside an operation deadline.
async fn user_by_email(pool: &Pool, email: &str) -> anyhow::Result<Option<(String, String)>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT id::text, password_hash FROM users WHERE lower(email) = lower($1) LIMIT 1",
            &[&email],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let user_id: String = row.try_get(0)?;
    // `User.from_row` stores `str(row["password_hash"])`, so a NULL is the text `None`,
    // which no verification matches.
    let hash: Option<String> = row.try_get(1)?;
    Ok(Some((user_id, hash.unwrap_or_else(|| "None".to_owned()))))
}

/// `normalize_user_email` (`src/gobby/identity.py:40-47`): the email stripped of Python's
/// whitespace, or `None` where Python raises `ValueError`.
pub fn normalize_user_email(email: &str) -> Option<&str> {
    let normalized = py_strip(email);
    (!normalized.is_empty()
        && normalized.chars().count() <= MAX_EMAIL_LEN
        && matches_email_pattern(normalized))
    .then_some(normalized)
}

/// `_EMAIL_PATTERN` (`src/gobby/identity.py:18-22`): dot-separated atoms of the RFC 5322
/// atext characters, `@`, then two or more labels of 1 to 63 ASCII letters, digits or
/// hyphens that start and end with a letter or digit.
fn matches_email_pattern(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    let atom_char = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+/=?^_`{|}~-".contains(c);
    let local_ok = local
        .split('.')
        .all(|atom| !atom.is_empty() && atom.chars().all(atom_char));
    let label_ok = |label: &str| {
        let bytes = label.as_bytes();
        match (bytes.first(), bytes.last()) {
            (Some(first), Some(last)) => {
                bytes.len() <= 63
                    && first.is_ascii_alphanumeric()
                    && last.is_ascii_alphanumeric()
                    && bytes
                        .iter()
                        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
            }
            _ => false,
        }
    };
    let labels: Vec<&str> = domain.split('.').collect();
    local_ok && labels.len() >= 2 && labels.into_iter().all(label_ok)
}

/// Starlette's `set_cookie` line for the session token: `HttpOnly; Path=/; SameSite=lax`,
/// with `Max-Age` only for remember-me and no `Secure`, attributes in `Morsel`'s sorted
/// order (`src/gobby/servers/routes/auth.py:163-174`).
fn session_cookie(token: &str, remember_me: bool) -> String {
    if remember_me {
        format!(
            "{SESSION_COOKIE}={token}; HttpOnly; Max-Age={REMEMBER_ME_MAX_AGE}; Path=/; SameSite=lax"
        )
    } else {
        format!("{SESSION_COOKIE}={token}; HttpOnly; Path=/; SameSite=lax")
    }
}

fn json_response(status: StatusCode, body: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// The 503 for a database error, in the front door's form for an unavailable hub. The error is
/// logged as Python's global handler, which answers it there, logs it.
fn unavailable(error: &anyhow::Error) -> Response<Body> {
    log_uncaught(METHOD, PATH, error);
    Refusal {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: Some("key_resolver_unavailable"),
        message: Cow::Borrowed("API key resolver unavailable"),
    }
    .into_response()
}
