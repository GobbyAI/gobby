//! Dormant observability family registration for gdaemon.

use axum::Router;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;

pub mod maintenance;
pub mod observations;
pub mod resources;

pub struct ObsFamily;

pub static OBS: ObsFamily = ObsFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for ObsFamily {
    fn name(&self) -> &'static str {
        "obs"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        // Keep observability requests unclaimed until the native routes exist.
        &[]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }
}
