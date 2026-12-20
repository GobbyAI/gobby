//! The production [`RunTerminal`]: one run's native terminal, reached through the gterm
//! host when the host answers at the row's own epoch, and through the recorded process
//! group when it does not, as `terminate`, `_terminate_stale`, `_await_group_exit` and
//! `_snapshot` in `src/gobby/terminals/native_runtime.py` reach it.
//!
//! Dormant: nothing binds it yet. The unhealthy sweep's ports bind it in 5139/5140.
//!
//! Each call re-reads the terminal's row. A bound attempt the row no longer holds is
//! `OtherAttempt`, with no host or process effect. The host answers only when its control
//! connection opens and its inventory's epoch equals the row's `host_epoch`; a silent or
//! stale host is never trusted, not even its kill acknowledgement.
//!
//! present: the host's listing of the slot, else the recorded group (a live group is never
//! reported absent). capture: the host's full snapshot, as `snapshot_full` takes it
//! (`native_runtime.py:482-483`), retrying the host's transient refusals
//! (`native_runtime.py:71-73`); a silent host has no capture. stop: the host's kill, then
//! the group's exit proven before the deadline; else SIGTERM to a proven group, and SIGKILL
//! only on a later call to a group this value already sent SIGTERM to, with the same
//! identity. A kill acknowledgement alone is never `Confirmed`, and `Cancelled` is never
//! answered.
//!
//! Failure codes: `presence_unproven`, `capture_unavailable`, `stop_unproven` (no usable
//! identity, or one that differs), `stop_unproven_group` (members remain but the leader has
//! exited or cannot be read: named difference P1, where Python signals by pgid). Logs name
//! the run id and the code only, never a pgid, an argument, the environment or captured
//! text.

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::effects::EffectFailure;
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::group::GroupSystem;
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::{ControlClient, ControlError, Inventory, Snapshot};
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;

/// The gterm host as a run's terminal reaches it: one authenticated control connection a
/// call, so the listing and the effect reach the same host epoch.
pub trait RunHost: Send + Sync {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>>;
}

/// One authenticated control connection to the gterm host.
pub trait RunHostControl: Send {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>>;
    fn snapshot<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        mode: &'a str,
        max_bytes: usize,
        max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>>;
    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>>;
}

impl<S> RunHostControl for ControlClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(ControlClient::list(self))
    }

    fn snapshot<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        mode: &'a str,
        max_bytes: usize,
        max_lines: usize,
    ) -> BoxFut<'a, Result<Snapshot, ControlError>> {
        Box::pin(ControlClient::snapshot(
            self,
            host_terminal_id,
            mode,
            max_bytes,
            max_lines,
        ))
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

/// Every run terminal of this daemon. The daemon builds one and every port shares it, so
/// the in-flight stops and the record of groups sent SIGTERM are process-wide. Neither is
/// persisted: after a restart a stop sends SIGTERM again.
pub struct RunTerminals {
    pool: Arc<Pool>,
    host: Arc<dyn RunHost>,
    groups: Arc<dyn GroupSystem>,
}

impl RunTerminals {
    pub fn new(pool: Arc<Pool>, host: Arc<dyn RunHost>, groups: Arc<dyn GroupSystem>) -> Arc<Self> {
        Arc::new(Self { pool, host, groups })
    }

    /// The terminal `terminal_id` of run `run_id`.
    pub fn terminal(self: &Arc<Self>, run_id: Uuid, terminal_id: Uuid) -> RunTerminalPort {
        RunTerminalPort {
            terminals: Arc::clone(self),
            run_id,
            terminal_id,
        }
    }
}

/// One run's terminal, as [`RunTerminals::terminal`] names it.
pub struct RunTerminalPort {
    terminals: Arc<RunTerminals>,
    run_id: Uuid,
    terminal_id: Uuid,
}

impl RunTerminalPort {
    fn unwritten(&self, bound: Option<&TerminalIncarnation>) -> ! {
        let _ = (
            &self.terminals.pool,
            &self.terminals.host,
            &self.terminals.groups,
            self.run_id,
            self.terminal_id,
            bound,
        );
        unimplemented!("GREEN 5114")
    }
}

impl RunTerminal for RunTerminalPort {
    fn present<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async move { self.unwritten(bound) })
    }

    fn capture<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async move { self.unwritten(bound) })
    }

    fn stop<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
        deadline: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        let _ = deadline;
        Box::pin(async move { self.unwritten(bound) })
    }
}

#[cfg(test)]
mod tests;
