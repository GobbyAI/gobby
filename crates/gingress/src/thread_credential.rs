//! The port through which the hooks family serves `POST /api/hooks/codex-thread-credential`.
//!
//! The exchange itself belongs to the daemon, which owns the pool, the hub's machine id and
//! the capability signing key. The daemon fills this port in the family context's
//! extensions, as it fills [`crate::Door`].

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, Response};
use gobby_core::route_family::BoxFut;

/// The route that exchanges a Codex thread id for its session credential.
pub const THREAD_CREDENTIAL_PATH: &str = "/api/hooks/codex-thread-credential";

/// The daemon's exchange: it answers the whole request, success or refusal.
pub trait ExchangeThreadCredential: Send + Sync {
    /// Answer one exchange request.
    fn exchange(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>>;
}

/// The extension the hooks family reads to serve the exchange.
#[derive(Clone)]
pub struct ThreadCredentialExchange(Arc<dyn ExchangeThreadCredential>);

impl ThreadCredentialExchange {
    /// Wrap the daemon's exchange.
    pub fn new(port: Arc<dyn ExchangeThreadCredential>) -> Self {
        Self(port)
    }

    /// Answer one exchange request through the daemon's exchange.
    pub fn exchange(&self, request: Request<Body>) -> BoxFut<'_, Response<Body>> {
        self.0.exchange(request)
    }
}
