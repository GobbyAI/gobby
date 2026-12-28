//! The observability route family for gdaemon.
//!
//! It serves the admin projections, metrics reads and retained traces when its backend
//! is Native. Its default backend is Proxy.

use std::net::SocketAddr;
use std::sync::OnceLock;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response};
use gobby_core::admission::BrowserScope;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};

mod admin;
mod authority;
pub mod feedback;
pub mod hook_runtime;
pub mod hub_stats;
pub mod maintenance;
pub mod metrics_tools;
pub mod observations;
pub mod resources;
pub mod status;
mod usage_ledger;

pub use admin::collect_current_metrics;

/// Monotonic process start shared by live metrics reads and periodic snapshots.
pub struct MetricsStarted(pub std::time::Instant);

/// Exclusive writer of metric snapshots during the observability cutover.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MetricsOwner {
    /// The Python worker writes snapshots and contributes live Prometheus metrics.
    #[default]
    Python,
    /// The native daemon writes snapshots and serves live metrics from its registry.
    Native,
}

impl MetricsOwner {
    /// Resolve the same process-owned selection for live readers and the snapshot job.
    /// Wave 5 must drain the Python snapshot writer before selecting `Native`.
    pub fn from_context(ctx: &FamilyContext) -> Self {
        ctx.extension::<Self>()
            .as_deref()
            .copied()
            .unwrap_or_default()
    }
}

/// The observability family and the state its start hook takes from the context.
pub struct ObsFamily {
    admin: OnceLock<admin::AdminState>,
}

/// The one observability family the daemon registers.
pub static OBS: ObsFamily = ObsFamily::new();

impl Default for ObsFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl ObsFamily {
    pub const fn new() -> Self {
        Self {
            admin: OnceLock::new(),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for ObsFamily {
    fn name(&self) -> &'static str {
        "obs"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        // The admin reads are claim rows; no prefix is routed natively.
        &[]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&admin::AdminScope)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        admin::CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move { Err(admin::serve(self.admin.get(), request).await) })
    }

    /// Takes the serve pool, configuration and daemon port from the context. The hook
    /// runs only for a Native or Compare entry; a later start keeps the first state.
    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.admin
                .get_or_init(|| admin::AdminState::from_context(ctx));
            Ok(())
        })
    }
}
