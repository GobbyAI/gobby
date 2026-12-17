//! Fresh-startup deferral: whether a startup SessionStart may leave its row to the
//! thread's first activity hook, and the durable mark that a CLI's own startup did so
//! (src/gobby/hooks/event_handlers/_session_start/materialize.py:51-120). Dormant: no
//! SessionStart handler calls it until the flip.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::HookEvent;

use crate::pipeline::DispatchError;

use super::coordinator::StartupKey;

/// The start sources a startup deferral accepts (`_session_start/handoff.py:21`).
pub const STARTUP_SOURCES: [&str; 3] = ["startup", "new", ""];

/// Whether the CLI itself sent this SessionStart as its thread's startup. A start
/// Gobby built from activity never counts, nor does one the CLI reported as anything
/// else, such as a compaction.
pub fn is_cli_startup(_event: &HookEvent, _reported_source: Option<&str>) -> bool {
    // RED stub (order 4112): behavior arrives with GREEN 4113.
    false
}

/// Whether this startup SessionStart may defer row creation. `session_source` is the
/// resolved source; `reported_source` is the one the CLI sent, when resolution changed
/// it. `has_row` is whether a row, an expired one included, already exists.
pub async fn session_start_should_defer(
    _event: &HookEvent,
    _scope: EpochScope,
    _has_row: bool,
    _session_source: Option<&str>,
    _reported_source: Option<&str>,
) -> bool {
    // RED stub (order 4112): behavior arrives with GREEN 4113.
    false
}

/// The session owner's write of a startup mark. A first write wins: a mark that exists
/// keeps its creation time and any pin.
pub trait StartupMarkWriter: Send + Sync {
    fn record_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>>;
}

/// Leaves the durable mark that a thread's own startup deferred its row. Only a local
/// CLI startup with a session id writes one, keyed as `register_startup` reads it. A
/// failed write is logged and never fails the start.
pub fn record_deferred_startup<'a>(
    _writer: &'a dyn StartupMarkWriter,
    _event: &'a HookEvent,
    _scope: EpochScope,
    _hub_machine: &'a str,
    _reported_source: Option<&'a str>,
) -> BoxFut<'a, ()> {
    // RED stub (order 4112): behavior arrives with GREEN 4113.
    Box::pin(async {})
}

#[cfg(test)]
mod tests;
