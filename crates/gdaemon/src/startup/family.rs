//! The `startup_progress` route family: `GET /api/admin/startup-progress` from the process's
//! startup-progress state.

use axum::Router;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{RouteClaim, RouteFamily};

use crate::front_door::FrontDoorState;
use crate::lifecycle::worker_handshake::{RUNNER_DEFAULT, RunnerMode};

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
        &[]
    }
}

/// The row's backend when `front_door.routes` has no entry for it, under runner mode `_mode`.
fn row_backend(_mode: RunnerMode) -> RouteBackend {
    RouteBackend::Proxy
}

#[cfg(test)]
mod tests;
