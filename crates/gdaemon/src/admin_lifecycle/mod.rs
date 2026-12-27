//! Native restart, shutdown and cooperative lease handoff.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};

use crate::front_door::FrontDoorState;
use crate::front_door::worker_admission::AdmissionHandle;
use crate::lifecycle::worker_handshake::{RUNNER_DEFAULT, RunnerMode};
use crate::startup::family::row_backend;

pub mod admission;
pub mod bindings;
pub mod blockers;
pub mod bodies;
mod checked;
pub mod handlers;
pub mod handoff_guard;
pub mod native_activation;
pub mod ports;

pub const RESTART_PATH: &str = "/api/admin/restart";
pub const SHUTDOWN_PATH: &str = "/api/admin/shutdown";
const CHECKED_SHUTDOWN_PATH: &str = "/api/admin/shutdown/checked";
pub const LEASE_HANDOFF_PATH: &str = "/api/admin/lease/handoff";

const fn row(path: &'static str, gate: Gate) -> RouteClaim {
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(path),
        gate,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

pub static ADMIN_LIFECYCLE_CLAIMS: [RouteClaim; 4] = [
    row(LEASE_HANDOFF_PATH, Gate::AfterRefusal),
    row(RESTART_PATH, Gate::AfterRefusal),
    row(SHUTDOWN_PATH, Gate::AfterRefusal),
    row(CHECKED_SHUTDOWN_PATH, Gate::BeforeRefusal),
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

    /// Rust mode only. In Python mode the rows are Python's, so they never meet the claim's
    /// admission and are proxied as every other Python row is.
    fn claim_enabled(&self, state: &FrontDoorState) -> bool {
        let mode = state.context.extension::<RunnerMode>();
        mode.as_deref().copied().unwrap_or(RUNNER_DEFAULT) == RunnerMode::Rust
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            if parts.uri.path() == CHECKED_SHUTDOWN_PATH {
                return Err(match checked::shutdown(state, &parts).await {
                    Ok(body) => bodies::response(StatusCode::OK, body),
                    Err(response) => *response,
                });
            }
            // The signed verifier's shape check reads only the request head, so a malformed
            // signed set is refused as signed ahead of every availability answer.
            admission::refuse_malformed_signed(&parts).map_err(|refusal| *refusal)?;
            // A signed request's identity stays unresolved until the worker checks its proof,
            // so every claim-local availability check answers it with one generic closed body.
            let unresolved = admission::signed_selected(&parts);
            let closed = |detailed: fn(&FrontDoorState) -> Response<Body>| {
                if unresolved {
                    bodies::closed()
                } else {
                    detailed(state)
                }
            };
            let Some(ports) = state.context.extension::<ports::AdminLifecyclePorts>() else {
                return Err(closed(bodies::unavailable));
            };
            // Taken before the readiness check: the commit compares it under the reservation lock,
            // so a preflight that suspends across a respawn or a lease lifetime commits nothing.
            let admitted = ports.stop.admitted_under();
            if ports.stop.in_progress() {
                return Err(closed(|_| bodies::shutdown_in_progress()));
            }
            if state.client.forwards()
                && !state
                    .admission
                    .as_ref()
                    .is_some_and(AdmissionHandle::is_open)
            {
                return Err(closed(bodies::unavailable));
            }
            let caller = admission::admit(state, &ports, &parts, body)
                .await
                .map_err(|refusal| *refusal)?;
            let result = match parts.uri.path() {
                RESTART_PATH => handlers::restart(state, &ports, &parts, &caller, admitted).await,
                SHUTDOWN_PATH => {
                    handlers::shutdown(state, &ports, &parts, &caller, admitted, None).await
                }
                LEASE_HANDOFF_PATH => handlers::lease_handoff(state, &ports, admitted).await,
                _ => return Err(bodies::not_implemented()),
            };
            Err(match result {
                Ok(body) => bodies::response(StatusCode::OK, body),
                Err(response) => *response,
            })
        })
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests;
