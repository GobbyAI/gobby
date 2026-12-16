//! The Sessions family's terminal ports over the terminal rows: expiry's tracked lookup
//! and a CLI session's terminal binding.
//!
//! Dormant: nothing in production builds this yet, and the Sessions family keeps its
//! unbound ports until activation. Tracked termination stays unavailable until bind and
//! expiry share one exclusion boundary across the kill.

use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_sessions::ports::{TerminalBinding, recorded_cli_runs, terminate_untracked};
use gobby_sessions::terminal_kill::ExpiryTerminal;
use gobby_terminals::repository::{RepositoryError, session_binding};
use serde_json::{Map, Value};
use uuid::Uuid;

const UNAVAILABLE: &str = "Terminal runtime not available";

/// The terminal ports Sessions needs, over the daemon's pool.
pub struct SessionTerminals {
    pool: Arc<Pool>,
}

impl SessionTerminals {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl ExpiryTerminal for SessionTerminals {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| -> Result<_, RepositoryError> {
                    session_binding::live_for_session(tx, session_id).await
                })
                .await
                .map_err(DomainError::internal)
        })
    }

    /// The worker's kill takes only the terminal, and a bind can commit between expiry's
    /// lookup and the kill, so no tracked terminal is terminated from here yet.
    fn terminate_tracked(&self, _terminal_id: Uuid) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async { Err(DomainError::new(DomainErrorClass::Unavailable, UNAVAILABLE)) })
    }

    fn verify_and_terminate_untracked<'a>(
        &'a self,
        context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool> {
        let killed = terminate_untracked(context);
        Box::pin(async move { killed })
    }

    /// Python's activity trackers live in its own process; the daemon keeps none.
    fn clear_trackers(&self, _session_id: Uuid) {}
}

impl TerminalBinding for SessionTerminals {
    /// A pane whose holder still owns a terminal and whose recorded CLI still runs is never
    /// taken, so a nested CLI cannot take its parent's pane. The holder is read before the
    /// binding's transaction, as Python does; the binding's guard refuses a row whose
    /// holder changed since. A storage failure leaves the terminal as it was.
    fn bind_session<'a>(
        &'a self,
        terminal_id: &'a str,
        session_id: Uuid,
        project_id: Uuid,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let Ok(terminal) = terminal_id.parse::<Uuid>() else {
                return;
            };
            let Ok(holder) = self
                .pool
                .transaction(None, async |tx| -> Result<_, RepositoryError> {
                    session_binding::bound_holder(tx, terminal, session_id).await
                })
                .await
            else {
                return;
            };
            if holder.as_ref().is_some_and(|holder| {
                holder
                    .status
                    .as_deref()
                    .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
                    && recorded_cli_runs(holder.terminal_context.as_ref())
            }) {
                return;
            }
            let previous = holder.map(|holder| holder.session_id);
            // A cleared pane label goes unannounced: no native publisher of Python's
            // `pane.renamed` broadcast exists yet, and activation waits on one.
            let _outcome = self
                .pool
                .transaction(None, async |tx| -> Result<_, RepositoryError> {
                    session_binding::bind_session(tx, terminal, session_id, project_id, previous)
                        .await
                })
                .await;
        })
    }
}
