//! Source-control route family for the Gobby daemon.
//!
//! The family is dormant: it declares no prefixes and no router, ships with the Proxy
//! default, and keeps its claim rows off until a native source-control service exists.
//! Its five `/api/source-control` rows bind the shared admission: an admitted API key,
//! break-glass or browser caller continues to Python, a confined browser caller continues
//! to Python before any native effect, and every other caller is refused. A confined
//! caller's GET with no `project_id` continues only when its own project is the one Python
//! would read, which the family resolves once and forwards as the selector.

mod http {
    pub(crate) mod admission;
    pub(crate) mod branches;
    pub(crate) mod commits;
    pub(crate) mod diff;
    pub(crate) mod resolve;
    pub(crate) mod status;
    pub(crate) mod status_route;
}

pub mod merge;
pub use http::branches::list_branches;
pub use http::commits::list_branch_commits;
pub use http::diff::get_diff;
pub use http::status::get_local_status;
pub use http::status_route::{
    RemoteGitStatus, StatusDispatcher, StatusPort, StatusScope, StatusTarget, WorkspaceCounts,
};

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, Response};
use gobby_core::admission::{BrowserScope, Refusal};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};

/// The source-control family.
pub struct SourceControlFamily {
    /// Read to resolve a confined caller's project. Without them that resolution fails closed.
    checkouts: Option<http::resolve::Checkouts>,
}

/// The family's registry entry.
pub static SOURCE_CONTROL: SourceControlFamily = SourceControlFamily { checkouts: None };

impl SourceControlFamily {
    /// The family reading project checkouts through `pool`, as the daemon on `machine_id`.
    pub fn with_checkouts(pool: Arc<Pool>, machine_id: impl Into<String>) -> Self {
        Self {
            checkouts: Some(http::resolve::Checkouts::new(pool, machine_id.into())),
        }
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
            let (mut parts, body) = request.into_parts();
            if let Some(refusal) = http::admission::refusal(&parts) {
                return Err(refusal);
            }
            http::resolve::confined_project(self.checkouts.as_ref(), &mut parts)
                .await
                .map_err(Refusal::into_response)?;
            Ok(Request::from_parts(parts, body))
        })
    }
}
