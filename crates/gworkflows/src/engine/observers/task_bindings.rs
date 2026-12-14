//! Task-tool binding cleanup at a turn or session boundary
//! (workflows/task_tool_bindings.py:185-208).

use std::collections::HashSet;

use serde_json::{Map, Value};
use uuid::Uuid;

use super::{ObserverRead, ObserverReads, ObserverResult};
use crate::event::{HookEvent, HookEventType};
use crate::normalize::segments::truthy;

const BINDINGS: &str = "task_tool_bindings";
const TURN: &str = "task_tool_turn";
/// git_operation_ownership.py:26 `OPERATIONS_VARIABLE`.
const OPERATIONS: &str = "git_operation_ownership";
const SNAPSHOTS: [&str; 2] = ["claimed_shell_snapshots", "worktree_shell_calls"];
/// The keys `clear_pending` declares, in its order (task_tool_bindings.py:422-431).
const KEYS: [&str; 5] = [BINDINGS, TURN, OPERATIONS, SNAPSHOTS[0], SNAPSHOTS[1]];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Prompt,
    Interrupt,
    TurnEnd,
    SessionEnd,
}

/// The mutation raised, so Python's transaction wrote nothing.
struct Raised;

/// Retire the boundary's abandoned calls in one locked mutation, then re-read the bindings
/// into the view. The re-read is assigned only when it differs from the held value, because
/// workflows/hooks.py:835-850 persists only such a difference. The other four keys change in
/// the store only.
pub(super) async fn observe(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    if event
        .metadata
        .get("_native_subagent_binding")
        .is_some_and(truthy)
    {
        return ObserverResult::Unchanged;
    }
    // :194-204.
    let boundary = match event.event_type {
        HookEventType::Stop | HookEventType::AfterAgent | HookEventType::StopFailure => {
            Boundary::TurnEnd
        }
        HookEventType::BeforeAgent => Boundary::Prompt,
        HookEventType::Interrupt => Boundary::Interrupt,
        HookEventType::SessionEnd => Boundary::SessionEnd,
        _ => return ObserverResult::Unchanged,
    };
    let mut raised = false;
    let flag = &mut raised;
    let mutated = reads
        .mutate_variables(
            session_id,
            &KEYS,
            Box::new(move |stored: &mut Map<String, Value>| {
                clear_pending(stored, boundary).unwrap_or_else(|Raised| {
                    *flag = true;
                    false
                })
            }),
        )
        .await;
    // Neither store call is guarded (:205-206): a store or a mutation that raises fails the
    // observer.
    if mutated == ObserverRead::Deadline {
        return ObserverResult::Deadline;
    }
    if mutated != ObserverRead::Available(()) || raised {
        return ObserverResult::Failed;
    }
    let persisted = match reads.variable_subset(session_id, &[BINDINGS]).await {
        ObserverRead::Available(persisted) => persisted,
        ObserverRead::Missing => Map::new(),
        ObserverRead::Unavailable => return ObserverResult::Failed,
        ObserverRead::Deadline => return ObserverResult::Deadline,
    };
    match persisted.get(BINDINGS) {
        Some(value) if variables.get(BINDINGS) != Some(value) => {
            ObserverResult::Changed(Map::from_iter([(BINDINGS.into(), value.clone())]))
        }
        _ => ObserverResult::Unchanged,
    }
}

/// `TaskToolBindings.clear_pending`'s mutation (:391-420); answers whether to write.
fn clear_pending(variables: &mut Map<String, Value>, boundary: Boundary) -> Result<bool, Raised> {
    let calls: Map<String, Value> = match variables.get(BINDINGS) {
        Some(Value::Object(raw)) => raw
            .iter()
            .filter(|(_, call)| call.is_object())
            .map(|(key, call)| (key.clone(), call.clone()))
            .collect(),
        _ => Map::new(),
    };
    // Every boundary here but session end keeps live background calls and abandoned calls.
    let kept: Map<String, Value> = calls
        .iter()
        .filter(|(_, call)| {
            boundary != Boundary::SessionEnd
                && ((is_true(call, "pending") && is_true(call, "background"))
                    || is_true(call, "abandoned"))
        })
        .map(|(key, call)| (key.clone(), call.clone()))
        .collect();
    let ends_turn = boundary != Boundary::Prompt;
    // `kept` is a sub-map of `calls`, so they differ exactly when a call was dropped.
    let changed = kept.len() != calls.len() || (ends_turn && variables.contains_key(TURN));
    // `key.partition(":")[2]`.
    let live: HashSet<String> = kept
        .keys()
        .map(|key| key.split_once(':').map_or("", |(_, id)| id).to_owned())
        .collect();
    let mut retired = retire_operation_calls(variables, &live)?;
    for name in SNAPSHOTS {
        if let Some(Value::Object(snapshots)) = variables.get_mut(name) {
            let held = snapshots.len();
            snapshots.retain(|key, _| live.contains(key));
            retired |= snapshots.len() != held;
        }
    }
    if changed {
        variables.insert(BINDINGS.into(), Value::Object(kept));
        if ends_turn {
            variables.remove(TURN);
        }
    }
    Ok(changed || retired)
}

/// `call.get(key) is True`.
fn is_true(call: &Value, key: &str) -> bool {
    call.get(key) == Some(&Value::Bool(true))
}

/// `retire_operation_calls` and `cancel_operation_calls` (git_operation_ownership.py:64-93).
/// Python collects the abandoned ids as `str(call_id)` but tests membership with the raw
/// call_id, so only a string call_id is ever cancelled. That is an accident of Python,
/// mirrored here and not pinned.
fn retire_operation_calls(
    variables: &mut Map<String, Value>,
    live: &HashSet<String>,
) -> Result<bool, Raised> {
    let Some(Value::Object(entries)) = variables.get(OPERATIONS) else {
        return Ok(false);
    };
    let mut abandoned = HashSet::new();
    for entry in entries.values().filter_map(Value::as_object) {
        match entry.get("call_id") {
            Some(Value::String(id)) if live.contains(id) => {}
            // `entry["call_id"]` raises KeyError; a list or dict is unhashable in `not in`.
            None | Some(Value::Array(_) | Value::Object(_)) => return Err(Raised),
            Some(id) => {
                abandoned.insert(py_str(id));
            }
        }
    }
    let mut entries = entries.clone();
    let mut changed = false;
    entries.retain(|_, entry| {
        let Value::Object(fields) = entry else {
            return true;
        };
        let cancelled = fields
            .get("call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| abandoned.contains(id))
            && fields.get("pending").is_some_and(truthy);
        if !cancelled {
            return true;
        }
        changed = true;
        // A prior proof is restored; with none the reservation is dropped.
        let previous = fields
            .get("previous")
            .filter(|previous| previous.is_object())
            .cloned();
        match previous {
            Some(previous) => {
                *entry = previous;
                true
            }
            None => false,
        }
    });
    if changed {
        variables.insert(OPERATIONS.into(), Value::Object(entries));
    }
    Ok(changed)
}

/// Python's `str()` of a hashable JSON scalar. A float takes serde's text, which differs from
/// Python's repr in exponent form.
pub(super) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}
