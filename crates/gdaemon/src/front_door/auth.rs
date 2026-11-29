//! Operator API-key identity at the public HTTP and WebSocket boundary.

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
use gobby_core::postgres_pool::Pool;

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
}

impl PostgresKeyResolver {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            last_touch: Mutex::new(HashMap::new()),
        }
    }
}

impl KeyResolver for PostgresKeyResolver {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            let client = self.pool.get().await?;
            let row = tokio::time::timeout(
                Duration::from_secs(5),
                client.query_opt(
                    "SELECT k.user_id::text, m.id::text, k.id::text FROM api_keys k \
                 JOIN machines m ON m.id = k.machine_id \
                 WHERE k.key_hash = $1 AND k.revoked_at IS NULL",
                    &[&key_hash],
                ),
            )
            .await??;
            let Some(row) = row else { return Ok(None) };
            let identity = KeyIdentity {
                user_id: row.try_get(0)?,
                machine_id: row.try_get(1)?,
                key_id: row.try_get(2)?,
            };
            // Reserve the attempt before awaiting so concurrent requests cannot
            // touch the same key twice. Failed or cancelled attempts also throttle.
            let touch = {
                let mut last_touch = self
                    .last_touch
                    .lock()
                    .map_err(|_| anyhow::anyhow!("key usage lock poisoned"))?;
                let now = Instant::now();
                if last_touch
                    .get(&identity.key_id)
                    .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(60))
                {
                    false
                } else {
                    last_touch.insert(identity.key_id.clone(), now);
                    true
                }
            };
            if touch {
                tokio::time::timeout(Duration::from_secs(5), client.execute(
                    "UPDATE api_keys SET last_used_at = CURRENT_TIMESTAMP WHERE id = $1::text::uuid AND revoked_at IS NULL",
                    &[&identity.key_id],
                )).await??;
            }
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

    /// Resolves the request's API key into identity headers. On a public path a plain
    /// request is never refused for its credential: one that does not resolve is
    /// forwarded with no identity and its `Authorization` unchanged, as the backend's
    /// own middleware passes public paths before it examines a credential.
    pub async fn authenticate(
        &self,
        request: &mut Request<Body>,
    ) -> Result<(), Box<Response<Body>>> {
        let public =
            !super::ws::is_upgrade(request.headers()) && is_public_path(request.uri().path());
        let headers = request.headers_mut();
        match self.resolve_identity(headers).await {
            Err(_) if public => {
                for name in authenticated_headers() {
                    headers.remove(name);
                }
                Ok(())
            }
            result => result,
        }
    }

    async fn resolve_identity(&self, headers: &mut HeaderMap) -> Result<(), Box<Response<Body>>> {
        for name in authenticated_headers() {
            headers.remove(name);
        }
        let Some(authorization) = headers.get("authorization") else {
            return Ok(());
        };
        let authorization = authorization.to_str().map_err(|_| missing_auth())?;
        let Some((scheme, bearer)) = authorization.split_once(' ') else {
            return Err(missing_auth());
        };
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Ok(());
        }
        let bearer = bearer.trim();
        if bearer.starts_with("gobby-agent-v1.") {
            return Ok(());
        }
        let key = api_key_format::parse(bearer).ok_or_else(missing_auth)?;
        let resolver = self.resolver.as_ref().ok_or_else(resolver_unavailable)?;
        let identity = resolver
            .resolve(&api_key_format::hash(key))
            .await
            .map_err(|_| resolver_unavailable())?
            .ok_or_else(missing_auth)?;
        for (name, value) in authenticated_headers().zip([
            identity.user_id.as_str(),
            identity.machine_id.as_str(),
            identity.key_id.as_str(),
            self.secret.as_str(),
        ]) {
            if value.is_empty() {
                return Err(resolver_unavailable());
            }
            let value = HeaderValue::from_str(value).map_err(|_| resolver_unavailable())?;
            headers.insert(name, value);
        }
        Ok(())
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

/// Whether the raw request path is one the backend serves without authentication.
pub fn is_public_path(path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
        || PUBLIC_PREFIXES.iter().any(|prefix| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// The header carrying the front-door secret, which proves to the backend that a request
/// passed the front door. Checks that run before authentication read it; authentication
/// removes a client's value and writes its own only for a resolved API key.
pub const FRONT_DOOR_PROOF_HEADER: &str = "x-gobby-front-door";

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
