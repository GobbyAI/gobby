//! The checkouts route family.

use axum::Router;
use axum::http::request::Parts;
use gobby_core::route_family::RouteFamily;

/// The checkouts family, registered dormant.
///
/// It declares no prefix, route, claim or browser scope yet, so every request under
/// `/api/source-control/worktrees` and `/api/source-control/clones` reaches the proxy
/// exactly as it does with no family registered, and its default backend is Proxy. The
/// handlers that port those rows declare the prefixes together with their routes.
pub struct CheckoutsFamily;

/// The one checkouts family the daemon registers.
pub static CHECKOUTS: CheckoutsFamily = CheckoutsFamily;

/// The agents family, declared and not registered.
///
/// It implements no route family yet, so the daemon serves every agents route through the
/// proxy. The agents rows add its routes, claims and registration.
pub struct AgentsFamily;

/// The one agents family.
pub static AGENTS: AgentsFamily = AgentsFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for CheckoutsFamily {
    fn name(&self) -> &'static str {
        "checkouts"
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
}
