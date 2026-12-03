//! `GET /api/auth/status` and `POST /api/auth/logout`: whether a request carries accepted
//! credentials, and closing the auth session its `gobby_session` cookie names.
//!
//! A port of `auth_status` and `logout` (`src/gobby/servers/routes/auth.py:181-198`). The
//! front door answers nothing on these public paths, so status resolves the request's
//! credentials itself in Python's order (`AuthService.authenticate` and `_legacy_rejection`,
//! `src/gobby/servers/auth_service.py:296-331`, `:461-480`). Logout reads the cookie alone.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::postgres_pool::Pool;

/// What status reads from one request besides its headers.
pub struct StatusRequest<'a> {
    /// The request headers, as the front door passes them on.
    pub headers: &'a HeaderMap,
    /// The socket peer the front door observed.
    pub peer: Option<IpAddr>,
    /// Whether the front door resolved a stamped API key for this request.
    pub stamped: bool,
}

/// Status and logout over the hub's `auth_sessions`, with the break-glass credential home and
/// the bootstrap file that holds the machine key.
pub struct StatusRoutes {
    pool: Arc<Pool>,
    credential_home: Option<PathBuf>,
    bootstrap_path: PathBuf,
}

impl StatusRoutes {
    /// Status and logout over `pool`, reading break-glass from `credential_home` and the
    /// machine key from the bootstrap file at `bootstrap_path`.
    pub fn new(pool: Arc<Pool>, credential_home: Option<PathBuf>, bootstrap_path: PathBuf) -> Self {
        Self {
            pool,
            credential_home,
            bootstrap_path,
        }
    }

    /// Answer one `GET /api/auth/status`.
    pub async fn status(&self, _request: StatusRequest<'_>) -> Response<Body> {
        let _ = (&self.pool, &self.credential_home, &self.bootstrap_path);
        not_implemented()
    }

    /// Answer one `POST /api/auth/logout`.
    pub async fn logout(&self, _headers: &HeaderMap) -> Response<Body> {
        not_implemented()
    }
}

fn not_implemented() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}
