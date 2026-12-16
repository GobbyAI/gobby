//! The Sessions family's terminal ports over the terminal rows and the worker's terminal
//! host: expiry's tracked kill and a CLI session's terminal binding.
//!
//! Dormant: nothing in production builds this yet, and the Sessions family keeps its
//! unbound ports until activation.

use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::ports::TerminalBinding;
use gobby_sessions::terminal_kill::ExpiryTerminal;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::state_services::terminal_effects::TerminalToolEffects;

/// The terminal ports Sessions needs, over the daemon's pool and the worker's ops.
pub struct SessionTerminals<C = WorkerLink> {
    #[expect(dead_code, reason = "red stub")]
    pool: Arc<Pool>,
    #[expect(dead_code, reason = "red stub")]
    effects: Option<TerminalToolEffects<C>>,
}

impl<C> SessionTerminals<C> {
    /// Without `ops`, a tracked terminal cannot be terminated and expiry is told so.
    pub fn new(pool: Arc<Pool>, ops: Option<WorkerOps<C>>) -> Self {
        Self {
            pool,
            effects: ops.map(TerminalToolEffects),
        }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> ExpiryTerminal for SessionTerminals<C> {
    fn find_tracked(&self, _session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        Box::pin(async { Ok(None) })
    }

    fn terminate_tracked(&self, _terminal_id: Uuid) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async {
            Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "Terminal runtime not available",
            ))
        })
    }

    fn verify_and_terminate_untracked<'a>(
        &'a self,
        _context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    /// Python's activity trackers live in its own process; the daemon keeps none.
    fn clear_trackers(&self, _session_id: Uuid) {}
}

impl<C: WorkerChannel + Send + Sync + 'static> TerminalBinding for SessionTerminals<C> {
    fn bind_session<'a>(
        &'a self,
        _terminal_id: &'a str,
        _session_id: Uuid,
        _project_id: Uuid,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}
