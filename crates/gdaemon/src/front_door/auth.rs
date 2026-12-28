//! API-key identity at the public HTTP and WebSocket boundary.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use gobby_core::api_key_format;
use gobby_core::family::IDENTITY_ENTRY_HEADERS;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use tokio::sync::Semaphore;
use tokio::time::timeout_at;

use crate::native_pools::CONTROL_DB_WAIT;

use super::admission::browser::class_b_candidate;
use super::admission::cookie::bearer_token;
use super::admission::is_signed;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyIdentity {
    pub user_id: String,
    pub machine_id: String,
    pub key_id: String,
}

pub type ResolveFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<KeyIdentity>>> + Send + 'a>>;

/// The hub lookup, separated from the transport so forwarding tests own no database.
pub trait KeyResolver: Send + Sync {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a>;
}

pub struct PostgresKeyResolver {
    pool: Arc<Pool>,
    last_touch: Mutex<HashMap<String, Instant>>,
    touch_permit: Arc<Semaphore>,
}

impl PostgresKeyResolver {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            last_touch: Mutex::new(HashMap::new()),
            touch_permit: Arc::new(Semaphore::new(1)),
        }
    }

    fn record_usage(&self, key_id: &str) {
        let Ok(permit) = Arc::clone(&self.touch_permit).try_acquire_owned() else {
            return;
        };
        {
            let Ok(mut last_touch) = self.last_touch.lock() else {
                tracing::warn!(target: "gobby.auth", "API key usage bookkeeping unavailable");
                return;
            };
            let now = Instant::now();
            if last_touch
                .get(key_id)
                .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(60))
            {
                return;
            }
            last_touch.insert(key_id.to_owned(), now);
        }
        let pool = Arc::clone(&self.pool);
        let fence = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
        let deadline = tokio::time::Instant::now() + CONTROL_DB_WAIT;
        let key_id = key_id.to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            let transaction = pool.transaction_until(deadline, None, async |txn| {
                if !fence.is_current() {
                    return Ok(());
                }
                txn.execute(
                    "UPDATE api_keys SET last_used_at = CURRENT_TIMESTAMP \
                     WHERE id = $1::text::uuid AND revoked_at IS NULL",
                    &[&key_id],
                )
                .await
                .map(drop)
            });
            let result = timeout_at(deadline, fence.clone().scope(transaction)).await;
            if !matches!(result, Ok(Ok(()) | Err(TransactionError::Stale(_)))) {
                tracing::warn!(target: "gobby.auth", "API key usage update did not complete");
            }
        });
    }
}

impl KeyResolver for PostgresKeyResolver {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + CONTROL_DB_WAIT;
            let client = timeout_at(deadline, self.pool.get()).await??;
            let result = timeout_at(
                deadline,
                client.query_opt(
                    "SELECT k.user_id::text, m.id::text, k.id::text FROM api_keys k \
                 JOIN machines m ON m.id = k.machine_id \
                 WHERE k.key_hash = $1 AND k.revoked_at IS NULL",
                    &[&key_hash],
                ),
            )
            .await;
            let row = match result {
                Ok(result) => result?,
                Err(error) => {
                    // A query that may still be running must not go back into the pool.
                    drop(deadpool_postgres::Client::take(client));
                    return Err(error.into());
                }
            };
            drop(client);
            let Some(row) = row else { return Ok(None) };
            let identity = KeyIdentity {
                user_id: row.try_get(0)?,
                machine_id: row.try_get(1)?,
                key_id: row.try_get(2)?,
            };
            self.record_usage(&identity.key_id);
            Ok(Some(identity))
        })
    }
}

pub struct AuthState {
    secret: String,
    resolver: Option<Arc<dyn KeyResolver>>,
    pub(super) bootstrap_path: PathBuf,
}

impl AuthState {
    /// The API key resolver the hub reads keys through, when one is configured.
    pub(crate) fn key_resolver(&self) -> Option<Arc<dyn KeyResolver>> {
        self.resolver.clone()
    }

    pub(crate) fn backend_secret_matches(&self, candidate: &[u8]) -> bool {
        let secret = self.secret.as_bytes();
        candidate.len() == secret.len()
            && candidate
                .iter()
                .zip(secret)
                .fold(0u8, |diff, (a, b)| diff | (a ^ b))
                == 0
    }

    pub fn new(
        secret: String,
        resolver: Option<Arc<dyn KeyResolver>>,
        bootstrap_path: PathBuf,
    ) -> Result<Self> {
        if secret.is_empty() || HeaderValue::from_str(&secret).is_err() {
            anyhow::bail!("front-door secret must be nonempty and a valid header value");
        }
        Ok(Self {
            secret,
            resolver,
            bootstrap_path,
        })
    }

    /// Resolves the request's API key and stamps the identity and proof headers, after
    /// removing any a client sent.
    ///
    /// A value is resolved only when `to_str` accepts it (visible ASCII, spaces and tabs),
    /// the text before its first space is `bearer` in any case, and the rest, with leading
    /// and trailing spaces and tabs trimmed, parses as an API key. So a key after more than
    /// one space, or followed by a trailing tab, is resolved too. Any other value Python
    /// reads as a bearer (an agent token, the scheme alone, a credential that does not
    /// parse as an API key, one whose scheme is followed by a tab or another whitespace
    /// character instead of a space, or one with a byte outside visible ASCII) goes on with
    /// no identity and no proof, so Python, or native admission, answers it as Python does.
    ///
    /// A class B candidate skips bearer resolution: Python reads the class B cookie before
    /// it looks at Authorization, so only the stamped headers are stripped, and
    /// Authorization reaches Python, or the native class B decision, unchanged.
    ///
    /// A signed restart skips it too, for a request that is not a class B candidate: Python
    /// hands any request on the signed restart route with any signed header to its signed
    /// verifier in place of `authenticate`, so no ordinary credential, and no resolver
    /// outage, answers it before the signed decision.
    ///
    /// On a public path a plain request is never refused for its credential: one that does
    /// not resolve goes on with no identity and its `Authorization` unchanged, as Python's
    /// middleware passes public paths before it examines a credential.
    pub async fn authenticate<B>(
        &self,
        request: &mut Request<B>,
    ) -> Result<(), Box<Response<Body>>> {
        let public = !super::ws::is_upgrade(request.headers())
            && is_public_path(&super::request_path::of(request));
        match self.resolve_identity(request).await {
            Err(_) if public => Ok(()),
            result => result,
        }
    }

    /// The resolution `authenticate` describes. A refusal stamps nothing, since the client's
    /// identity and proof headers are removed first and stamping is the last step.
    async fn resolve_identity<B>(
        &self,
        request: &mut Request<B>,
    ) -> Result<(), Box<Response<Body>>> {
        let path = super::request_path::of(request);
        let candidate = class_b_candidate(request.headers(), &path);
        let signed = is_signed(request.method(), &path, request.headers());
        let headers = request.headers_mut();
        strip_authenticated(headers);
        if candidate || signed {
            return Ok(());
        }
        let Some(authorization) = headers.get("authorization") else {
            return Ok(());
        };
        let Some((scheme, bearer)) = authorization
            .to_str()
            .ok()
            .and_then(|authorization| authorization.split_once(' '))
        else {
            // A value outside visible ASCII, or one with no space: a bearer (the scheme
            // alone, or a token after a tab) is Python's to answer; anything else is refused.
            // Python names the bearer scheme by splitting the latin-1 value on any
            // whitespace.
            return if bearer_token(headers).is_some() {
                Ok(())
            } else {
                Err(missing_auth())
            };
        };
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Ok(());
        }
        let Some(key) = api_key_format::parse(bearer.trim()) else {
            return Ok(());
        };
        let resolver = self.resolver.as_ref().ok_or_else(resolver_unavailable)?;
        let identity = resolver
            .resolve(&api_key_format::hash(key))
            .await
            .map_err(|_| resolver_unavailable())?
            .ok_or_else(missing_auth)?;
        if !self.stamp_key(headers, &identity) {
            return Err(resolver_unavailable());
        }
        request.extensions_mut().insert(ResolvedKey(identity));
        Ok(())
    }

    /// Writes `identity` and the front-door proof into `headers`. Returns false, writing
    /// nothing, when a value is empty or is not a valid header value.
    pub(crate) fn stamp_key(&self, headers: &mut HeaderMap, identity: &KeyIdentity) -> bool {
        let mut stamped = Vec::with_capacity(4);
        for (name, value) in authenticated_headers().zip([
            identity.user_id.as_str(),
            identity.machine_id.as_str(),
            identity.key_id.as_str(),
            self.secret.as_str(),
        ]) {
            match HeaderValue::from_str(value) {
                Ok(mut value) if !value.is_empty() => {
                    // The proof is the per-boot secret: no Debug of the headers renders it.
                    value.set_sensitive(name == FRONT_DOOR_PROOF_HEADER);
                    stamped.push((name, value));
                }
                _ => return false,
            }
        }
        for (name, value) in stamped {
            headers.insert(name, value);
        }
        true
    }

    /// Writes the per-boot secret into `headers` as the internal-call proof, which only
    /// gdaemon's own outbound client presents to the backend.
    pub(crate) fn stamp_internal_call(&self, headers: &mut HeaderMap) {
        // `new` refuses a secret that is not a valid header value, so this always writes.
        if let Ok(mut value) = HeaderValue::from_str(&self.secret) {
            value.set_sensitive(true);
            headers.insert(INTERNAL_CALL_HEADER, value);
        }
    }
}

/// The path prefixes the backend serves without authentication. A prefix matches the
/// path itself and any path continuing it past a `/`.
pub const PUBLIC_PREFIXES: [&str; 3] = ["/api/auth", "/api/comms/webhooks", "/assets"];

/// The exact paths the backend serves without authentication.
pub const PUBLIC_PATHS: [&str; 7] = [
    "/",
    "/api/health",
    "/api/admin/startup-progress",
    "/api/runtime/handshake/challenge",
    "/api/runtime/signed-request/nonce",
    "/favicon.ico",
    "/logo.png",
];

/// Whether the request path, as Python decodes it, is one the backend serves without
/// authentication.
pub fn is_public_path(path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
        || PUBLIC_PREFIXES.iter().any(|prefix| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// The identity of the API key `authenticate` resolved for this request. Only
/// authentication inserts it, so admission reads it instead of the stamped headers.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedKey(pub(crate) KeyIdentity);

/// The header carrying the front-door secret, which proves to the backend that a request
/// passed the front door. Checks that run before authentication read it; authentication
/// removes a client's value and writes its own only for a resolved API key.
pub const FRONT_DOOR_PROOF_HEADER: &str = "x-gobby-front-door";

/// The internal-call headers only gdaemon's own outbound client presents to the backend.
/// Authentication removes them from every inbound request and never writes them.
pub const INBOUND_STRIPPED_ONLY: [&str; 2] = [INTERNAL_CALL_HEADER, CALLER_CLASS_HEADER];

/// The internal-call proof header: the per-boot secret, on compatibility requests only.
pub const INTERNAL_CALL_HEADER: &str = "x-gobby-internal-call";

/// The caller-class header the daemon-owned forward alone writes.
pub const CALLER_CLASS_HEADER: &str = "x-gobby-caller-class";

/// Removes every header authentication writes, so only authentication can supply them,
/// and the internal-call headers, which no inbound request may carry.
pub fn strip_authenticated(headers: &mut HeaderMap) {
    for name in authenticated_headers().chain(INBOUND_STRIPPED_ONLY) {
        headers.remove(name);
    }
}

/// The headers authentication writes, in order: the caller identity, then the proof.
pub fn authenticated_headers() -> impl Iterator<Item = &'static str> {
    IDENTITY_ENTRY_HEADERS
        .into_iter()
        .chain([FRONT_DOOR_PROOF_HEADER])
}

fn missing_auth() -> Box<Response<Body>> {
    Box::new(rejection(
        StatusCode::UNAUTHORIZED,
        "missing_auth",
        "Authentication required",
    ))
}

fn resolver_unavailable() -> Box<Response<Body>> {
    Box::new(rejection(
        StatusCode::SERVICE_UNAVAILABLE,
        "key_resolver_unavailable",
        "API key resolver unavailable",
    ))
}

pub(super) fn rejection(status: StatusCode, code: &str, message: &str) -> Response<Body> {
    let mut response = Response::new(Body::from(
        serde_json::json!({"error": message, "code": code}).to_string(),
    ));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
#[path = "auth/usage_fence_tests.rs"]
mod usage_fence_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "boot-secret";

    fn auth() -> AuthState {
        AuthState::new(SECRET.to_owned(), None, PathBuf::new()).expect("auth state")
    }

    fn assert_sensitive(headers: &HeaderMap, name: &str) {
        let value = headers.get(name).expect("the proof is stamped");
        assert!(
            value.is_sensitive(),
            "the stamped proof is marked sensitive"
        );
        assert!(
            !format!("{headers:?}").contains(SECRET),
            "Debug output carries the per-boot secret"
        );
    }

    #[test]
    fn the_stamped_front_door_proof_is_sensitive() {
        let identity = KeyIdentity {
            user_id: "user".to_owned(),
            machine_id: "machine".to_owned(),
            key_id: "key".to_owned(),
        };
        let mut headers = HeaderMap::new();
        assert!(auth().stamp_key(&mut headers, &identity));
        assert_sensitive(&headers, FRONT_DOOR_PROOF_HEADER);
    }

    #[test]
    fn the_stamped_internal_call_proof_is_sensitive() {
        let mut headers = HeaderMap::new();
        auth().stamp_internal_call(&mut headers);
        assert_sensitive(&headers, INTERNAL_CALL_HEADER);
    }
}
