//! Task-tool binding cleanup at lifecycle boundaries and on proven native failures.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gobby_core::shell_credit::{COMPLETED_AT, ShellCredit, UNCREDITED};
use gobby_sessions::execution_chain::{
    FUNCTIONS_EXEC_NAMES, WAIT_NAMES, WRITE_STDIN_NAMES, extract_direct_write_stdin_session_id,
    extract_functions_write_stdin_session_id, extract_wait_cell_id,
};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{ObserverRead, ObserverReads, ObserverResult};
use crate::event::{HookEvent, HookEventType, SessionSource};
use crate::normalize::segments::truthy;

mod lifecycle;
pub use lifecycle::complete_until;
pub use lifecycle::{
    AdmittedSession, BindingStart, UnreadableStart, begin_turn, complete, complete_archived,
    complete_denied, start,
};

#[cfg(test)]
mod tests;

const BINDINGS: &str = "task_tool_bindings";
const SELECTIONS: &str = "task_selection_history";
const TURN: &str = "task_tool_turn";
/// Each distinct checkout map once, by content key; a binding's `checkout_tasks` is that key.
const CHECKOUT_MAPS: &str = "task_tool_checkout_maps";
/// git_operation_ownership.py:26 `OPERATIONS_VARIABLE`.
const OPERATIONS: &str = "git_operation_ownership";
const SNAPSHOTS: [&str; 2] = ["claimed_shell_snapshots", "worktree_shell_calls"];
/// The keys `clear_pending` declares, in the order of task_tool_bindings.py.
const KEYS: [&str; 6] = [
    BINDINGS,
    TURN,
    CHECKOUT_MAPS,
    OPERATIONS,
    SNAPSHOTS[0],
    SNAPSHOTS[1],
];
const NATIVE_FAILURE_KEYS: [&str; 5] =
    [BINDINGS, SNAPSHOTS[0], SNAPSHOTS[1], OPERATIONS, SELECTIONS];

/// Return the outer call IDs eligible for transcript failure verification.
///
/// The caller supplies a locally admitted hook and its canonical session ID.
pub async fn pending_native_failure_candidates(
    reads: &dyn ObserverReads,
    session_id: Uuid,
    event: &HookEvent,
) -> ObserverRead<BTreeSet<String>> {
    if !is_native_tool_hook(event) {
        return ObserverRead::Available(BTreeSet::new());
    }
    match reads
        .variable_subset(session_id, &[BINDINGS, SELECTIONS])
        .await
    {
        ObserverRead::Available(variables) => {
            ObserverRead::Available(native_failure_candidates(&variables, event))
        }
        ObserverRead::Missing => ObserverRead::Missing,
        ObserverRead::Unavailable => ObserverRead::Unavailable,
        ObserverRead::Deadline => ObserverRead::Deadline,
    }
}

/// Retire transcript-proven native calls and their pending verification state.
///
/// Recheck each call under the session lock since eligibility may have changed
/// while the caller read the transcript.
pub async fn retire_native_failures(
    reads: &dyn ObserverReads,
    session_id: Uuid,
    event: &HookEvent,
    failed: &BTreeSet<String>,
) -> ObserverRead<()> {
    if failed.is_empty() || !is_native_tool_hook(event) {
        return ObserverRead::Available(());
    }
    reads
        .mutate_variables(
            session_id,
            &NATIVE_FAILURE_KEYS,
            Box::new(|variables| retire_proven_bindings(variables, event, failed)),
        )
        .await
}

/// Find candidate calls in a snapshot already scoped to the admitted session.
pub fn native_failure_candidates(
    variables: &Map<String, Value>,
    event: &HookEvent,
) -> BTreeSet<String> {
    eligible_native_bindings(variables, event)
        .map(|(outer, _, _)| outer.to_owned())
        .collect()
}

/// Check whether the current hook resolves to an abandoned task-tool binding.
pub fn native_completion_abandoned(variables: &Map<String, Value>, event: &HookEvent) -> bool {
    variables
        .get(BINDINGS)
        .and_then(Value::as_object)
        .and_then(|bindings| matching_binding(variables, bindings, event))
        .is_some_and(|(_, call)| is_true(call, "abandoned"))
}

fn execution_id(event: &HookEvent) -> Option<&str> {
    event
        .data
        .get("verification_execution_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or(event.lifecycle.request_id.as_deref())
}

fn continuation_alias(event: &HookEvent) -> Option<String> {
    let name = event
        .data
        .get("_original_tool_name")
        .or_else(|| event.data.get("tool_name"))
        .and_then(Value::as_str)?;
    let arguments = event
        .data
        .get("arguments")
        .or_else(|| event.data.get("tool_input"))?;
    let (kind, token) = if WRITE_STDIN_NAMES.contains(&name) {
        ("session", extract_direct_write_stdin_session_id(arguments)?)
    } else if FUNCTIONS_EXEC_NAMES.contains(&name) {
        (
            "session",
            extract_functions_write_stdin_session_id(arguments)?,
        )
    } else if WAIT_NAMES.contains(&name) {
        let data = Map::from_iter([("tool_input".into(), arguments.clone())]);
        ("cell", extract_wait_cell_id(&data)?)
    } else if matches!(name, "TaskOutput" | "TaskStop") {
        let token = arguments.get("task_id").filter(|token| !token.is_null())?;
        ("job", py_str(token))
    } else {
        return None;
    };
    Some(format!("{}:{kind}:{token}", event.source.as_str()))
}

/// The bindings that the event names: the exact call alone, else every call with its alias.
fn named_bindings<'a>(
    bindings: &'a Map<String, Value>,
    event: &HookEvent,
) -> Vec<(&'a str, &'a Value)> {
    let key = execution_id(event).map(|id| format!("{}:{id}", event.source.as_str()));
    if let Some((key, call)) = key.as_ref().and_then(|key| bindings.get_key_value(key)) {
        return vec![(key, call)];
    }
    let alias = continuation_alias(event);
    bindings
        .iter()
        .filter(|(_, call)| {
            call.get("aliases")
                .and_then(Value::as_array)
                .is_some_and(|aliases| {
                    aliases.iter().filter_map(Value::as_str).any(|candidate| {
                        Some(candidate) == key.as_deref() || Some(candidate) == alias.as_deref()
                    })
                })
        })
        .map(|(key, call)| (key.as_str(), call))
        .collect()
}

fn matching_binding<'a>(
    variables: &Map<String, Value>,
    bindings: &'a Map<String, Value>,
    event: &HookEvent,
) -> Option<(&'a str, &'a Value)> {
    let mut named = named_bindings(bindings, event);
    if let Some(found) = named.pop() {
        return named.is_empty().then_some(found);
    }
    if execution_id(event).is_some() {
        return None;
    }
    let selection_count = variables
        .get(SELECTIONS)
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let tool_name = event
        .data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut matches = bindings.iter().filter(|(_, call)| {
        is_true(call, "anonymous")
            && call.get("source").and_then(Value::as_str) == Some(event.source.as_str())
            && call.get("tool_name").and_then(Value::as_str) == Some(tool_name)
            && is_true(call, "pending")
            && call.get("selection_count").and_then(Value::as_u64) == Some(selection_count as u64)
    });
    let (key, call) = matches.next()?;
    matches.next().is_none().then_some((key, call))
}

fn is_native_tool_hook(event: &HookEvent) -> bool {
    event.source == SessionSource::Codex
        && matches!(
            (
                event.event_type,
                event
                    .metadata
                    .get("_native_hook_type")
                    .and_then(Value::as_str)
            ),
            (HookEventType::BeforeTool, Some("PreToolUse"))
                | (HookEventType::AfterTool, Some("PostToolUse"))
        )
        && event
            .data
            .get("transcript_path")
            .is_some_and(Value::is_string)
}

fn eligible_native_bindings<'a>(
    variables: &'a Map<String, Value>,
    event: &'a HookEvent,
) -> impl Iterator<Item = (&'a str, &'a str, &'a str)> {
    let current_outer = event
        .metadata
        .get("_native_shell_outer_call_id")
        .and_then(Value::as_str);
    let mut unique = HashMap::new();
    let mut current_key = None;
    if let Some(Value::Object(bindings)) = variables.get(BINDINGS) {
        current_key = matching_binding(variables, bindings, event).map(|(key, _)| key);
        for (key, call) in bindings {
            if let Some(outer) = call
                .get("native_outer_call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                // Count settled and otherwise ineligible rows too.
                unique
                    .entry(outer)
                    .and_modify(|binding| *binding = None)
                    .or_insert(Some((key.as_str(), call)));
            }
        }
    }
    unique.into_iter().filter_map(move |(outer, binding)| {
        let (key, call) = binding?;
        let id = key.strip_prefix("codex:").filter(|id| !id.is_empty())?;
        (Some(outer) != current_outer
            && Some(key) != current_key
            && is_true(call, "pending")
            && !call.get("background").is_some_and(truthy)
            && !call.get("aliases").is_some_and(truthy))
        .then_some((outer, key, id))
    })
}

fn retire_proven_bindings(
    variables: &mut Map<String, Value>,
    event: &HookEvent,
    failed: &BTreeSet<String>,
) -> bool {
    let selected: Vec<_> = eligible_native_bindings(variables, event)
        .filter(|(outer, _, _)| failed.contains(*outer))
        .map(|(_, key, id)| (key.to_owned(), id.to_owned()))
        .collect();
    let Some(Value::Object(bindings)) = variables.get_mut(BINDINGS) else {
        return false;
    };
    let mut retired = HashSet::new();
    for (key, id) in selected {
        if let Some(Value::Object(call)) = bindings.get_mut(&key) {
            call.insert("pending".into(), Value::Bool(false));
            call.insert("abandoned".into(), Value::Bool(true));
            retired.insert(id);
        }
    }
    if retired.is_empty() {
        return false;
    }
    for name in SNAPSHOTS {
        if let Some(Value::Object(snapshots)) = variables.get_mut(name) {
            snapshots
                .retain(|key, entry| !retired.contains(key) || entry.get(COMPLETED_AT).is_some());
        }
    }
    cancel_pending_operations(variables, &retired);
    true
}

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
/// workflows/hooks.py:835-850 persists only such a difference. The other five keys change in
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
    // Python cleans up here too (#27331 in docs/port/record.md).
    if event.agy_turn_continues() {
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
                clear_pending(stored, session_id, boundary).unwrap_or_else(|Raised| {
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
fn clear_pending(
    variables: &mut Map<String, Value>,
    session_id: Uuid,
    boundary: Boundary,
) -> Result<bool, Raised> {
    let now = OffsetDateTime::now_utc().unix_timestamp_nanos() as f64 / 1_000_000_000.0;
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
    // A call can have an entry in both maps, and its lost credit is one line.
    let mut uncredited = BTreeMap::new();
    for name in SNAPSHOTS {
        if let Some(Value::Object(snapshots)) = variables.get_mut(name) {
            let held = snapshots.len();
            snapshots.retain(|key, entry| {
                live.contains(key) || keeps_credit(&mut uncredited, key, entry, boundary, now)
            });
            retired |= snapshots.len() != held;
        }
    }
    for (call_id, checkout) in uncredited {
        tracing::warn!(%session_id, call_id, ?checkout, "{UNCREDITED}");
    }
    if changed {
        variables.insert(BINDINGS.into(), Value::Object(kept));
        if ends_turn {
            variables.remove(TURN);
        }
    }
    retired |= drop_unused_checkout_maps(variables);
    Ok(changed || retired)
}

/// Drop each shared checkout map that no binding and no turn refers to. Returns whether one went.
fn drop_unused_checkout_maps(variables: &mut Map<String, Value>) -> bool {
    let used: HashSet<String> = variables
        .get(BINDINGS)
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::values)
        .chain(variables.get(TURN))
        .filter_map(|call| call.get("checkout_tasks")?.as_str())
        .map(str::to_owned)
        .collect();
    let Some(Value::Object(maps)) = variables.get_mut(CHECKOUT_MAPS) else {
        return false;
    };
    let held = maps.len();
    maps.retain(|key, _| used.contains(key));
    maps.len() != held
}

/// A binding's or turn's frozen checkout decisions, held inline or by reference to a shared map.
/// A reference whose map is gone answers nothing.
pub fn checkout_map<'a>(
    variables: &'a Map<String, Value>,
    call: &'a Value,
) -> Option<&'a Map<String, Value>> {
    match call.get("checkout_tasks")? {
        Value::String(key) => variables.get(CHECKOUT_MAPS)?.get(key)?.as_object(),
        inline => inline.as_object(),
    }
}

/// Whether a completed call's entry still waits for its queued hook to credit the call's files. One
/// whose credit ends here, after its time or with its session, is added to `uncredited` with its
/// checkout.
fn keeps_credit(
    uncredited: &mut BTreeMap<String, String>,
    call_id: &str,
    entry: &Value,
    boundary: Boundary,
    now: f64,
) -> bool {
    match ShellCredit::of(entry, now) {
        ShellCredit::Open => false,
        ShellCredit::Owed { .. } if boundary != Boundary::SessionEnd => true,
        ShellCredit::Owed { .. } | ShellCredit::Ended => {
            let root = entry.get("root").or_else(|| entry.get("checkout_root"));
            let checkout = root.and_then(Value::as_str).unwrap_or_default();
            uncredited.insert(call_id.to_owned(), checkout.to_owned());
            false
        }
    }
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
    Ok(cancel_pending_operations(variables, &abandoned))
}

fn cancel_pending_operations(
    variables: &mut Map<String, Value>,
    cancelled_calls: &HashSet<String>,
) -> bool {
    let Some(Value::Object(entries)) = variables.get_mut(OPERATIONS) else {
        return false;
    };
    let mut changed = false;
    entries.retain(|_, entry| {
        let Value::Object(fields) = entry else {
            return true;
        };
        let cancelled = fields
            .get("call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| cancelled_calls.contains(id))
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
    changed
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
