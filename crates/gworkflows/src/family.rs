//! The Rules route family: `/api/rules` and `/api/variables`.

use axum::Router;
use axum::http::request::Parts;
use gobby_core::route_family::RouteFamily;

/// The Rules family. It is dormant: it claims no request and has no native handler, so
/// every request the front door dispatches to it is proxied unchanged whatever its backend,
/// a project-confined caller's included. Its default backend is Proxy.
pub struct RulesFamily;

/// The one Rules family the daemon registers.
pub static RULES: RulesFamily = RulesFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for RulesFamily {
    fn name(&self) -> &'static str {
        "rules"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/rules", "/api/variables"]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    /// Declining every request also keeps the front door from answering with the refusal
    /// it would give a confined caller of a family that declares no browser scope.
    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}
