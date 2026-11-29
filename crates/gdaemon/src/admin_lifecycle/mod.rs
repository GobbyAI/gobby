//! Native restart, shutdown and cooperative lease handoff.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, Response};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};

use crate::front_door::FrontDoorState;
use crate::lifecycle::worker_handshake::RUNNER_DEFAULT;
use crate::startup::family::row_backend;

pub mod admission;
pub mod bodies;
pub mod ports;

pub const RESTART_PATH: &str = "/api/admin/restart";
pub const SHUTDOWN_PATH: &str = "/api/admin/shutdown";
pub const LEASE_HANDOFF_PATH: &str = "/api/admin/lease/handoff";

const fn row(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

pub static ADMIN_LIFECYCLE_CLAIMS: [RouteClaim; 3] = [
    row(LEASE_HANDOFF_PATH),
    row(RESTART_PATH),
    row(SHUTDOWN_PATH),
];

pub struct AdminLifecycleFamily;

impl RouteFamily<FrontDoorState> for AdminLifecycleFamily {
    fn name(&self) -> &'static str {
        "admin_lifecycle"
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
        &ADMIN_LIFECYCLE_CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async { Ok(request) })
    }
}

#[cfg(all(test, unix))]
mod tests;
