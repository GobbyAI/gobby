//! The door's terminal checks: whether a terminal session's recorded CLI still runs on this
//! host, and whether a hook's sender descends from that CLI's seat (py
//! terminal_ownership.py:100-115 `recorded_process_is_alive`, hooks/terminal_context.py:118-158
//! `hook_sender_belongs_to_seat`). Every process read goes through the peer-identity table; a
//! read that fails proves no seat.

use gobby_core::process_identity::is_codex_shared_host;
use gobby_core::route_family::BoxFut;
use gobby_ingress::sessions::cli_claim::ProcessLiveness;
use gobby_ingress::sessions::lookup::{BindingRow, TerminalChecks};
use gobby_workflows::event::HookEvent;
use serde_json::Value;

use crate::front_door::peer_identity::{ProcessTable, SystemTable};
use crate::hook_process_liveness::SystemLiveness;

/// The most ancestors a sender's walk to its seat visits.
const MAX_ANCESTORS: usize = 64;

/// The host's terminal checks.
pub(in crate::front_door::hook_execution) struct LaneTerminal;

impl TerminalChecks for LaneTerminal {
    /// A recorded CLI is alive while a process with its pid started within a second of the
    /// recorded start; one that cannot be inspected counts as alive. A record without both a
    /// pid and a start is not alive.
    fn recorded_process_is_alive<'a>(&'a self, row: &'a BindingRow) -> BoxFut<'a, bool> {
        let recorded = recorded_owner(row.terminal_context.as_ref());
        Box::pin(async move {
            let Some((pid, start)) = recorded else {
                return false;
            };
            blocking(move || !SystemLiveness.is_dead(pid, Some(start))).await
        })
    }

    /// The sender is the CLI process the admitted body names (`terminal_context.parent_pid`,
    /// which the session claim overwrites for a local hook). It belongs to the seat when it, or
    /// an ancestor short of a shared host, is the recorded CLI started within a second of the
    /// record.
    fn sender_belongs_to_seat<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        let sender = event.data.get("terminal_context").and_then(sender);
        let seat = recorded_owner(row.terminal_context.as_ref());
        Box::pin(async move {
            let (Some((sender, sender_start)), Some((seat, seat_start))) = (sender, seat) else {
                return false;
            };
            blocking(move || {
                descends_from_seat(&SystemTable, sender, sender_start, seat, seat_start)
            })
            .await
        })
    }
}

/// Runs a process-table read off the runtime; a read that cannot run proves nothing.
async fn blocking(read: impl FnOnce() -> bool + Send + 'static) -> bool {
    tokio::task::spawn_blocking(read).await.unwrap_or(false)
}

/// The recorded CLI's pid and start, in seconds: a positive pid and a finite, positive time.
fn recorded_owner(context: Option<&Value>) -> Option<(u32, f64)> {
    let context = context?.as_object()?;
    let pid = positive_pid(context.get("parent_pid")?)?;
    let start = seconds(context.get("parent_create_time")?).filter(|start| *start > 0.0)?;
    Some((pid, start))
}

/// The sender's pid and, when the body states one, its start. A stated start that is not a
/// time disqualifies the sender.
fn sender(context: &Value) -> Option<(u32, Option<f64>)> {
    let context = context.as_object()?;
    let pid = positive_pid(context.get("parent_pid")?)?;
    let start = match context.get("parent_create_time") {
        None | Some(Value::Null) => None,
        Some(value) => Some(seconds(value)?),
    };
    Some((pid, start))
}

fn positive_pid(value: &Value) -> Option<u32> {
    let pid = match value {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    u32::try_from(pid).ok().filter(|pid| *pid != 0)
}

fn seconds(value: &Value) -> Option<f64> {
    let seconds = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    seconds.is_finite().then_some(seconds)
}

/// Whether `sender`, started at `sender_start` when stated, is the seat's CLI `seat` started
/// at `seat_start`, or descends from it without passing a shared host.
fn descends_from_seat(
    table: &dyn ProcessTable,
    sender: u32,
    sender_start: Option<f64>,
    seat: u32,
    seat_start: f64,
) -> bool {
    let within = |pid: u32, recorded: f64| {
        table
            .start(pid)
            .is_some_and(|start| (start.legacy_seconds() - recorded).abs() < 1.0)
    };
    if sender_start.is_some_and(|recorded| !within(sender, recorded)) {
        return false;
    }
    let mut pid = sender;
    for _ in 0..MAX_ANCESTORS {
        let Some(info) = table.info(pid) else {
            return false;
        };
        if is_codex_shared_host(&info) {
            return false;
        }
        if pid == seat {
            return within(pid, seat_start);
        }
        let Some(parent) = info.parent.filter(|parent| *parent != 0 && *parent != pid) else {
            return false;
        };
        pid = parent;
    }
    false
}
