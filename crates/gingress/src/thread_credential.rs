//! The port through which the hooks family serves `POST /api/hooks/codex-thread-credential`.
//!
//! The exchange itself belongs to the daemon, which owns the pool, the hub's machine id and
//! the capability signing key. The daemon fills this port in the family context's
//! extensions, as it fills [`crate::Door`].

use std::sync::{Arc, Once};

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use gobby_core::family::FamilyContext;
use gobby_core::route_family::BoxFut;
use serde_json::json;

use crate::hook_responses;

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

/// Answer through the context's exchange. With none bound, refuse as the exchange refuses.
pub(crate) async fn serve(context: &FamilyContext, request: Request<Body>) -> Response<Body> {
    static MISSING: Once = Once::new();
    let Some(port) = context.extension::<ThreadCredentialExchange>() else {
        MISSING.call_once(|| {
            tracing::error!("hooks family has no thread credential exchange; refusing");
        });
        return hook_responses::json(
            StatusCode::FORBIDDEN,
            &json!({"success": false, "error_code": "session_credential_unbound"}),
        );
    };
    port.exchange(request).await
}
