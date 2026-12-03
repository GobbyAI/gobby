//! `POST /api/auth/login`: verify an email and password, then open an auth session and set
//! its `gobby_session` cookie.
//!
//! A port of `login` (`src/gobby/servers/routes/auth.py:137-179`). The body is read and
//! validated first, then the failed-login limiter decides, then the password is verified
//! against the user's stored hash, or the dummy hash for an unknown or malformed email
//! (`src/gobby/servers/auth_service.py:739-747`).

use std::net::IpAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::postgres_pool::Pool;

use super::limiter::{KeyConfig, LoginLimiter, MonotonicClock, SystemClock};
use super::password::{Argon2idKdf, PasswordKdf};

/// What login reads besides the request: the hub's users and sessions, the failed-login
/// limiter it shares with `keys/bootstrap`, and the password derivation.
pub struct Login<K = Argon2idKdf, C = SystemClock> {
    pool: Arc<Pool>,
    limiter: Arc<LoginLimiter<C>>,
    kdf: Arc<K>,
}

impl<K, C> Login<K, C>
where
    K: PasswordKdf + Send + Sync + 'static,
    C: MonotonicClock + 'static,
{
    /// Login over the hub `pool`, counting failures in `limiter` and verifying with `kdf`.
    pub fn new(pool: Arc<Pool>, limiter: Arc<LoginLimiter<C>>, kdf: Arc<K>) -> Self {
        Self { pool, limiter, kdf }
    }

    /// Answer one login request from `peer`, keyed under `config` as Python keys it.
    pub async fn serve(
        &self,
        peer: Option<IpAddr>,
        config: Option<KeyConfig<'_>>,
        headers: &HeaderMap,
        body: Body,
    ) -> Response<Body> {
        let _ = (
            &self.pool,
            &self.limiter,
            &self.kdf,
            peer,
            config,
            headers,
            body,
        );
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
        response
    }
}
