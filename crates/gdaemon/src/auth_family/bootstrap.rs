//! `POST /api/auth/keys/bootstrap`: verify an email and password, claim the machine for that
//! user, and mint the machine's API key.
//!
//! A port of `bootstrap_key` (`src/gobby/servers/routes/api_keys.py:120-153`). The route reads
//! no cookie and no `Authorization`: the body is read and validated first, then the
//! failed-login limiter it shares with login decides, then the password is verified, then the
//! limiter is reset and the machine is claimed and its key minted.

use std::net::IpAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::postgres_pool::Pool;

use super::limiter::{KeyConfig, LoginLimiter, MonotonicClock, SystemClock};
use super::password::{Argon2idKdf, PasswordKdf};

/// What bootstrap reads besides the request: the hub's users, machines and keys, the
/// failed-login limiter it shares with login, and the password derivation.
pub struct Bootstrap<K = Argon2idKdf, C = SystemClock> {
    pool: Arc<Pool>,
    limiter: Arc<LoginLimiter<C>>,
    kdf: Arc<K>,
}

impl<K, C> Bootstrap<K, C>
where
    K: PasswordKdf + Send + Sync + 'static,
    C: MonotonicClock + 'static,
{
    /// Bootstrap over the hub `pool`, counting failures in `limiter` and verifying with `kdf`.
    pub fn new(pool: Arc<Pool>, limiter: Arc<LoginLimiter<C>>, kdf: Arc<K>) -> Self {
        Self { pool, limiter, kdf }
    }

    /// Answer one bootstrap request from `peer`, keyed under `config` as login keys it.
    pub async fn serve(
        &self,
        _peer: Option<IpAddr>,
        _config: Option<KeyConfig<'_>>,
        _headers: &HeaderMap,
        _body: Body,
    ) -> Response<Body> {
        let _ = (&self.pool, &self.limiter, &self.kdf);
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
        response
    }
}
