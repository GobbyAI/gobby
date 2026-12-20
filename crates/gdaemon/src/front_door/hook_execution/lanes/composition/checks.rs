//! The door's health gate and terminal checks.
//!
//! The terminal checks port Python's `session_end_targets_live_cli` proof
//! (hooks/agent_run_ingress.py): a SessionEnd may not retire a terminal seat whose recorded CLI
//! still runs unless its sender runs inside that CLI.

use std::time::Duration;

use gobby_core::process_identity::process_descends_from;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::health::{HealthMonitor, HealthStatus};
use gobby_ingress::sessions::lookup::{BindingRow, TerminalChecks};
use gobby_sessions::ports::recorded_cli_runs;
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
    fn recorded_process_is_alive<'a>(&'a self, row: &'a BindingRow) -> BoxFut<'a, bool> {
        Box::pin(async move { recorded_cli_runs(row.terminal_context.as_ref()) })
    }

    fn sender_belongs_to_seat<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        Box::pin(async move {
            sender_in_seat(
                event.data.get("terminal_context"),
                row.terminal_context.as_ref(),
                process_descends_from,
            )
        })
    }
}

/// Whether the hook's `sender` terminal context names a process inside the `seat` context's
/// recorded CLI, asking `walk` with the parsed pids and start times: (sender pid, sender start,
/// seat pid, seat start). Values parse as Python's `hook_sender_belongs_to_seat` does.
fn sender_in_seat(
    sender: Option<&Value>,
    seat: Option<&Value>,
    walk: impl FnOnce(u32, Option<f64>, u32, f64) -> bool,
) -> bool {
    let (Some(Value::Object(sender)), Some(Value::Object(seat))) = (sender, seat) else {
        return false;
    };
    let (Some(sender_pid), Some(seat_pid)) = (
        recorded_pid(sender.get("parent_pid")),
        recorded_pid(seat.get("parent_pid")),
    ) else {
        return false;
    };
    let sender_start = match sender.get("parent_create_time") {
        None | Some(Value::Null) => None,
        Some(value) => match recorded_start(value) {
            Some(start) => Some(start),
            None => return false,
        },
    };
    let Some(seat_start) = seat.get("parent_create_time").and_then(recorded_start) else {
        return false;
    };
    walk(sender_pid, sender_start, seat_pid, seat_start)
}

/// A recorded pid: a JSON integer, or text holding one, above zero and within `u32`.
fn recorded_pid(value: Option<&Value>) -> Option<u32> {
    let pid = match value? {
        Value::Number(number) => number.as_i64()?,
        Value::String(text) => text.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    u32::try_from(pid).ok().filter(|pid| *pid > 0)
}

/// A recorded start time: a JSON number, or text holding one, that is finite.
fn recorded_start(value: &Value) -> Option<f64> {
    let start = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    start.is_finite().then_some(start)
}

#[cfg(test)]
mod tests;
