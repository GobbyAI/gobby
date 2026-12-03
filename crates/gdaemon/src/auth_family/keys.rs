//! `GET`, `POST` and `DELETE /api/auth/keys`: list, mint and revoke the caller's API keys.
//!
//! A port of `create_api_keys_router`'s management routes
//! (`src/gobby/servers/routes/api_keys.py:155-187`). The front door answers nothing on these
//! public paths, so each route resolves its own principal in `_resolve_principal`'s order
//! (`src/gobby/servers/routes/api_keys.py:67-81`): the stamped key, then any `Authorization`
//! header, then the `gobby_session` cookie read without deleting an expired row.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::postgres_pool::Pool;

use crate::front_door::auth::KeyIdentity;

/// What a key route reads from one request besides its body or path.
pub struct KeyRequest<'a> {
    /// The request headers, as the front door passes them on.
    pub headers: &'a HeaderMap,
    /// The API key the front door resolved and stamped for this request, if any.
    pub stamp: Option<&'a KeyIdentity>,
}

/// The key routes over the hub's `api_keys`, `machines` and `auth_sessions`, with this
/// daemon's machine id for a cookie principal (`require_machine_id()`).
pub struct KeyRoutes {
    pool: Option<Arc<Pool>>,
    machine_id: String,
}

impl KeyRoutes {
    /// The key routes over `pool`, or with no hub database when `pool` is `None`, naming
    /// `machine_id` as a cookie principal's machine.
    pub fn new(pool: Option<Arc<Pool>>, machine_id: String) -> Self {
        Self { pool, machine_id }
    }

    /// Answer one `GET /api/auth/keys`.
    pub async fn list(&self, _request: KeyRequest<'_>) -> Response<Body> {
        let _ = (&self.pool, &self.machine_id);
        not_implemented()
    }

    /// Answer one `POST /api/auth/keys` carrying `body`.
    pub async fn mint(&self, _request: KeyRequest<'_>, _body: Body) -> Response<Body> {
        not_implemented()
    }

    /// Answer one `DELETE /api/auth/keys/{key_id}` for the decoded path segment `key_id`.
    pub async fn revoke(&self, _request: KeyRequest<'_>, _key_id: &str) -> Response<Body> {
        not_implemented()
    }
}

fn not_implemented() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}
