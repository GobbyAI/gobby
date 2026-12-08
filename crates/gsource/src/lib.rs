//! Source-control route family for the Gobby daemon.
//!
//! The family is dormant: it declares no prefixes and no router, ships with the Proxy
//! default, and keeps its claim rows off until a native source-control service exists.
//! Its five `/api/source-control` rows bind the shared admission: an admitted API key,
//! break-glass or browser caller continues to Python, a confined browser caller continues
//! to Python before any native effect, and every other caller is refused.

mod http {
    pub(crate) mod admission;
}

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, Response};
use gobby_core::admission::BrowserScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};

/// The source-control family.
pub struct SourceControlFamily;

/// The family's registry entry.
pub static SOURCE_CONTROL: SourceControlFamily = SourceControlFamily;

impl SourceControlFamily {
    /// The family reading project checkouts through `pool`, as the daemon on `machine_id`.
    ///
    /// Nothing reads the checkouts yet: this constructor exists so tests can name it before the
    /// confined-caller project resolution does.
    pub fn with_checkouts(_pool: Arc<Pool>, _machine_id: impl Into<String>) -> Self {
        Self
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for SourceControlFamily {
    fn name(&self) -> &'static str {
        "source_control"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&http::admission::SourceControlScope)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        http::admission::CLAIMS
    }

    /// No native source-control service exists yet, so the rows stay off and every
    /// request reaches Python unchanged.
    fn claim_enabled(&self, _state: &S) -> bool {
        false
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            match http::admission::refusal(&parts) {
                Some(refusal) => Err(refusal),
                None => Ok(Request::from_parts(parts, body)),
            }
        })
    }
}
