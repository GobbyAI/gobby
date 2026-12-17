//! The Git-backed [`CheckoutProbe`] of the native task claim tools.
//!
//! Dormant: nothing binds it until the Tasks tools are activated.

use std::sync::Arc;

use gobby_core::daemon_git::DaemonGit;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::write::claim_transfer::{CheckoutProbe, CheckoutState};
use uuid::Uuid;

/// Reads checkouts registered on one machine.
pub struct GitCheckoutProbe;

impl GitCheckoutProbe {
    /// `machine` is this machine's id; a session of another machine is never inspected.
    pub fn new(_pool: Arc<Pool>, _git: DaemonGit, _machine: Uuid) -> Self {
        Self
    }
}

impl CheckoutProbe for GitCheckoutProbe {
    fn holder_checkout<'a>(
        &'a self,
        _holder: &'a str,
        _task_id: &'a str,
    ) -> BoxFut<'a, CheckoutState> {
        Box::pin(async { CheckoutState::Unresolved })
    }
}
