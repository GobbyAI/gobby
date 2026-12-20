//! The door's health gate and terminal checks.
//!
//! The terminal checks port Python's `session_end_targets_live_cli` proof
//! (hooks/agent_run_ingress.py): a SessionEnd may not retire a terminal seat whose recorded CLI
//! still runs unless its sender runs inside that CLI.

use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::health::{HealthMonitor, HealthStatus};
use gobby_ingress::sessions::lookup::{BindingRow, TerminalChecks};
use gobby_workflows::event::HookEvent;
use serde_json::Value;

/// The door's health gate: every delivery finds the daemon ready, and none names a restart.
///
/// ghook keeps a hook in its inbox until a 2xx answers it, so a hook a stop cuts off is replayed
/// from the inbox; a 503 here would keep nothing more.
pub(in crate::front_door::hook_execution) struct DoorHealth;

impl HealthMonitor for DoorHealth {
    fn cached_status(&self) -> Result<HealthStatus, DispatchError> {
        Ok(HealthStatus {
            ready: true,
            status: "ready".to_owned(),
            reason: None,
        })
    }

    fn check_now(&self) -> BoxFut<'_, Result<bool, DispatchError>> {
        Box::pin(async { Ok(true) })
    }

    fn sleep(&self, duration: Duration) -> BoxFut<'_, ()> {
        Box::pin(tokio::time::sleep(duration))
    }

    fn restart_source(&self, _max_age: Duration) -> Result<Option<String>, DispatchError> {
        Ok(None)
    }
}

/// The door's terminal checks against this machine's process table.
pub(in crate::front_door::hook_execution) struct DoorTerminal;

impl TerminalChecks for DoorTerminal {
    fn recorded_process_is_alive<'a>(&'a self, _row: &'a BindingRow) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    fn sender_belongs_to_seat<'a>(
        &'a self,
        _event: &'a HookEvent,
        _row: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }
}

/// Whether the hook's `sender` terminal context names a process inside the `seat` context's
/// recorded CLI, asking `walk` with the parsed pids and start times: (sender pid, sender start,
/// seat pid, seat start). Values parse as Python's `hook_sender_belongs_to_seat` does.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "RED 5147 skeleton; GREEN 5148 asks it from DoorTerminal"
    )
)]
fn sender_in_seat(
    _sender: Option<&Value>,
    _seat: Option<&Value>,
    _walk: impl FnOnce(u32, Option<f64>, u32, f64) -> bool,
) -> bool {
    false
}

#[cfg(test)]
mod tests;
