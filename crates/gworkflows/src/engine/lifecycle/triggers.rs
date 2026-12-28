//! Observer dispatch order and rule trigger resolution for one hook event.

use serde_json::{Map, Value};

use crate::definitions::RuleTriggerEvent;
use crate::event::{HookEventType, SessionSource};

use super::super::driver::DriverError;
use super::super::observers::ObservationKind;
use super::state::{State, truthy};

/// event_utils.py:25 `_COMPACT_TURN_END_BYPASS_PENDING`.
const COMPACT_BYPASS: &str = "_compact_turn_end_bypass_pending";

/// The six ordinary observers, the turn-prompt capture, the task-binding cleanup, the
/// claimed-task reconcile, the task-claim tracking and the found-work capture in
/// observer_dispatch.py's order
/// (:89-191). Each observer gates on its own event types inside the observer, as Python's do;
/// this is the dispatch gate, and the reconcile's only one.
pub(super) fn observation_kinds(event: HookEventType) -> Vec<ObservationKind> {
    let mut kinds = vec![ObservationKind::Interrupt];
    if matches!(
        event,
        HookEventType::SessionStart | HookEventType::BeforeAgent
    ) {
        kinds.push(ObservationKind::Terminal);
    }
    // Python runs the cleanup on every event (:100-107); it acts only on these six boundaries
    // (task_tool_bindings.py:194-204).
    if matches!(
        event,
        HookEventType::Stop
            | HookEventType::AfterAgent
            | HookEventType::StopFailure
            | HookEventType::BeforeAgent
            | HookEventType::Interrupt
            | HookEventType::SessionEnd
    ) {
        kinds.push(ObservationKind::TaskBindings);
    }
    // observer_dispatch.py `_is_turn_end_event` is AfterAgent and Stop only (:29-31).
    if matches!(
        event,
        HookEventType::BeforeTool
            | HookEventType::AfterTool
            | HookEventType::AfterAgent
            | HookEventType::Stop
    ) {
        kinds.push(ObservationKind::Plan);
    }
    // The claimed-task reconcile runs at the hydration boundary and at turn end (:124-135).
    if matches!(
        event,
        HookEventType::SessionStart | HookEventType::AfterAgent | HookEventType::Stop
    ) {
        kinds.push(ObservationKind::ClaimedTasks);
    }
    // The task-claim tracking runs before the commit detection (:138-159).
    if event == HookEventType::AfterTool {
        kinds.extend([
            ObservationKind::TaskClaim,
            ObservationKind::Commit,
            ObservationKind::Mcp,
            ObservationKind::FoundWork,
            ObservationKind::Context,
        ]);
    }
    if event == HookEventType::BeforeAgent {
        kinds.extend([
            ObservationKind::TurnPrompt,
            ObservationKind::Plan,
            ObservationKind::Context,
        ]);
    }
    kinds
}

/// `_resolve_rule_events` (event_utils.py:125-154).
pub(super) fn resolve_rule_events(
    event: HookEventType,
    source: SessionSource,
) -> Vec<RuleTriggerEvent> {
    let mut resolved = Vec::new();
    if is_turn_start(event) {
        resolved.push(RuleTriggerEvent::TurnStart);
    }
    // AGY emits AfterAgent after each model invocation and Stop on normal turn completion.
    // Interrupt and session-exit paths without Stop do not run turn-end rules.
    if is_turn_end(event) && event != HookEventType::AfterAgent {
        resolved.push(RuleTriggerEvent::TurnEnd);
    }
    if let Some(trigger) = RuleTriggerEvent::from_wire(event.as_str()) {
        resolved.push(trigger);
    }
    if event == HookEventType::PostCompact && source == SessionSource::Grok {
        resolved.push(RuleTriggerEvent::SessionStart);
    }
    let mut deduped = Vec::with_capacity(resolved.len());
    for trigger in resolved {
        if !deduped.contains(&trigger) {
            deduped.push(trigger);
        }
    }
    deduped
}

/// The compact turn-end bypass (core.py:289-300): turn start disarms it; the next turn end
/// consumes it and drops its own `turn_end` trigger.
pub(super) fn apply_compact_bypass(state: &mut State, triggers: &mut Vec<RuleTriggerEvent>) {
    if triggers.contains(&RuleTriggerEvent::TurnStart) {
        if truthy(state.get(COMPACT_BYPASS)) {
            state.set(COMPACT_BYPASS, Value::Bool(false));
        }
    } else if triggers.contains(&RuleTriggerEvent::TurnEnd) && truthy(state.get(COMPACT_BYPASS)) {
        state.set(COMPACT_BYPASS, Value::Bool(false));
        triggers.retain(|trigger| *trigger != RuleTriggerEvent::TurnEnd);
    }
}

/// The `source` a Grok post-compact event gives its session-start rules (core.py:282-288).
/// Python's set membership raises on a list or an object.
pub(super) fn default_compact_source(data: &mut Map<String, Value>) -> Result<(), DriverError> {
    match data.get("source") {
        Some(Value::Array(_) | Value::Object(_)) => Err(DriverError::InputUnavailable),
        Some(Value::String(source))
            if matches!(source.as_str(), "startup" | "resume" | "clear" | "compact") =>
        {
            Ok(())
        }
        _ => {
            data.insert("source".into(), "compact".into());
            Ok(())
        }
    }
}

/// Whether a pre-compact event was asked for by hand (event_utils.py:104-114).
pub(super) fn is_manual_compact(data: &Map<String, Value>) -> bool {
    let manual = data
        .get("trigger")
        .and_then(Value::as_str)
        .is_some_and(|trigger| {
            matches!(
                trigger.to_lowercase().as_str(),
                "manual" | "user" | "clear" | "compact" | "compress"
            )
        });
    manual
        || data
            .get("custom_instructions")
            .is_some_and(|value| !value.is_null())
}

/// A manual compact lets the next turn end pass (core.py:302-303).
pub(super) fn arm_compact_bypass(state: &mut State) {
    state.set(COMPACT_BYPASS, Value::Bool(true));
}

/// event_utils.py:12-16.
fn is_turn_start(event: HookEventType) -> bool {
    event == HookEventType::BeforeAgent
}

/// event_utils.py:18-24.
pub(super) fn is_turn_end(event: HookEventType) -> bool {
    matches!(
        event,
        HookEventType::AfterAgent | HookEventType::Stop | HookEventType::StopFailure
    )
}
