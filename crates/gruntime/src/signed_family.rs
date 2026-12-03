//! The `runtime_signed` route family: `POST /api/runtime/signed-request/nonce` (rulings R22.2,
//! R24). Not built yet: it claims nothing, so every request is forwarded to Python.

use axum::Router;
use axum::http::request::Parts;
use gobby_core::route_family::RouteFamily;

pub struct RuntimeSignedFamily;

pub static RUNTIME_SIGNED: RuntimeSignedFamily = RuntimeSignedFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for RuntimeSignedFamily {
    fn name(&self) -> &'static str {
        "runtime_signed"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/runtime/signed-request"]
    }
    fn router(&self) -> Router<S> {
        Router::new()
    }
    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}
