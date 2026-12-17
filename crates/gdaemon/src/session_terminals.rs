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
use gobby_terminals::control::{ControlClient, ControlError, Inventory};
use gobby_terminals::repository::{RepositoryError, session_binding};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;

const UNAVAILABLE: &str = "Terminal runtime not available";

/// The gterm host as expiry reaches it: each tracked kill opens one authenticated
/// control connection, so the identity read and the kill reach the same host epoch.
pub trait ExpiryHost: Send + Sync {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn ExpiryControl>, ControlError>>;
}

/// One authenticated control connection to the gterm host.
pub trait ExpiryControl: Send {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>>;
    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>>;
}

impl<S> ExpiryControl for ControlClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(ControlClient::list(self))
    }

    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        Box::pin(ControlClient::kill_reporting(
            self,
            host_terminal_id,
            grace_ms,
        ))
    }
}

/// The terminal ports Sessions needs, over the daemon's pool.
pub struct SessionTerminals {
    pool: Arc<Pool>,
    host: Option<Arc<dyn ExpiryHost>>,
}

impl SessionTerminals {
    /// No host: tracked termination is unavailable.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool, host: None }
    }

    /// Tracked termination through `host`.
    pub fn with_host(pool: Arc<Pool>, host: Arc<dyn ExpiryHost>) -> Self {
        Self {
            pool,
            host: Some(host),
        }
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
    fn terminate_tracked(
        &self,
        _session_id: Uuid,
        _terminal_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        // RED stub: the fenced kill through the host lands in the next order.
        let _host = self.host.as_ref();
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
