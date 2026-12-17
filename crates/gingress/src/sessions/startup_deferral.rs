//! Fresh-startup deferral: whether a startup SessionStart may leave its row to the
//! thread's first activity hook, and the durable mark that a CLI's own startup did so
//! (src/gobby/hooks/event_handlers/_session_start/materialize.py:51-120). Dormant: no
//! SessionStart handler calls it until the flip.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::Value;

use crate::pipeline::DispatchError;

use super::coordinator::StartupKey;

/// The start sources a startup deferral accepts (`_session_start/handoff.py:21`).
pub const STARTUP_SOURCES: [&str; 3] = ["startup", "new", ""];

/// Whether the CLI itself sent this SessionStart as its thread's startup. A start
/// Gobby built from activity never counts, nor does one the CLI reported as anything
/// else, such as a compaction.
pub fn is_cli_startup(event: &HookEvent, reported_source: Option<&str>) -> bool {
    // Only a SessionStart is a startup; another hook passed here never marks one.
    if event.event_type != HookEventType::SessionStart {
        return false;
    }
    if event
        .metadata
        .get("_synthetic_session_start")
        .is_some_and(truthy)
    {
        return false;
    }
    STARTUP_SOURCES.contains(&reported_source.unwrap_or("startup"))
}

/// Python truthiness for a JSON metadata value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Whether this startup SessionStart may defer row creation. `session_source` is the
/// resolved source; `reported_source` is the one the CLI sent, when resolution changed
/// it. `has_row` is whether a row, an expired one included, already exists.
pub async fn session_start_should_defer(
    event: &HookEvent,
    scope: EpochScope,
    has_row: bool,
    session_source: Option<&str>,
    _reported_source: Option<&str>,
) -> bool {
    // `reported_source` only shapes Python's startup-thread enrichment hint, which the
    // native admitted enrichment does not take.
    if !STARTUP_SOURCES.contains(&session_source.unwrap_or("startup")) || has_row {
        // An expired row is revived through the register path; deferring it would hand
        // the row to lookup recovery with no activation.
        return false;
    }
    let mut enriched = event.clone();
    super::terminal_context::enrich_admitted_context(&mut enriched, scope).await;
    enriched
        .data
        .get("terminal_context")
        .and_then(|context| context.get("gobby_acp_child"))
        .and_then(Value::as_str)
        != Some("1")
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
    writer: &'a dyn StartupMarkWriter,
    event: &'a HookEvent,
    scope: EpochScope,
    hub_machine: &'a str,
    reported_source: Option<&'a str>,
) -> BoxFut<'a, ()> {
    Box::pin(async move {
        // Registration reads marks only under the hub machine and refuses a remote
        // node, so only a local start leaves one.
        if !is_cli_startup(event, reported_source)
            || event.session_id.is_empty()
            || hub_machine.is_empty()
            || !matches!(scope, EpochScope::Local)
        {
            return;
        }
        let key = StartupKey {
            machine_id: hub_machine,
            source: event.source,
            external_id: &event.session_id,
        };
        if let Err(error) = writer.record_mark(key).await {
            tracing::warn!(%error, "Could not record the startup mark");
        }
    })
}

#[cfg(test)]
mod tests;
