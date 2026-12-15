//! The `startup_progress` route family: `GET /api/admin/startup-progress` from the process's
//! startup-progress state.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};

use super::progress::shared;
use crate::front_door::FrontDoorState;
use crate::lifecycle::worker_handshake::{RUNNER_DEFAULT, RunnerMode};

/// The row's one claim: an exact GET, answered after the refusal gate and without a
/// credential, as Python's route is.
static ROW_CLAIMS: &[RouteClaim] = &[RouteClaim {
    method: Some(Method::GET),
    path: PathMatch::Exact("/api/admin/startup-progress"),
    gate: Gate::AfterRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// The startup-progress row.
pub struct StartupProgressFamily;

impl RouteFamily<FrontDoorState> for StartupProgressFamily {
    fn name(&self) -> &'static str {
        "startup_progress"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        row_backend(RUNNER_DEFAULT)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        ROW_CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async { Err(row_response()) })
    }
}

/// The row's 200: the shared state's compact JSON body.
fn row_response() -> Response<Body> {
    let mut response = Response::new(Body::from(shared().body()));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// The row's backend when `front_door.routes` has no entry for it: Python mode proxies the
/// row to Python's route, and Rust mode serves it natively.
pub(crate) fn row_backend(mode: RunnerMode) -> RouteBackend {
    match mode {
        RunnerMode::Python => RouteBackend::Proxy,
        RunnerMode::Rust => RouteBackend::Native,
    }
}

#[cfg(test)]
mod tests;
