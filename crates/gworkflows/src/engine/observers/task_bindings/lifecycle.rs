//! Dormant start and completion for native task-tool bindings.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

use chrono::{DateTime, NaiveDateTime};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use gobby_sessions::execution_chain::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, WAIT_NAMES, decoded_exec_results,
    definitive_exit_code, exec_session_id, extract_direct_exec_running_session_id,
    extract_direct_exec_terminal_result, extract_functions_exec_command, extract_yielded_cell_id,
    structured_exec_results,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use super::super::claimed_tasks::isoformat_utc;
use super::super::normalize_task_checkout_root;
use super::{
    BINDINGS, CHECKOUT_MAPS, HookEvent, SELECTIONS, SessionSource, TURN, continuation_alias,
    execution_id, is_true, matching_binding, named_bindings, py_str, truthy,
};
use crate::evidence::{hex, receipt::background_job_receipt};

const CLAIMED: &str = "claimed_tasks";

/// Decision returned to the before-tool owner after attempting to bind a call.
#[derive(Debug, PartialEq, Eq)]
pub enum BindingStart {
    Accepted,
    StaleNativeAgents(Vec<String>),
    MissingSelectedTask(String),
    CheckoutSnapshotUnavailable,
}

#[derive(Default)]
pub(super) struct CheckoutFacts {
    pub(super) roots: Map<String, Value>,
    pub(super) selected_lineage: BTreeSet<String>,
}

enum StartPlan {
    NoChange(BindingStart),
    AddAlias { binding: String, alias: String },
    Insert { key: String, anonymous: bool },
}

enum StartRequest {
    Finished(BindingStart),
    Snapshot(Option<String>),
}

/// The session a delivery was admitted to, with the identity its admission verified.
#[derive(Clone, Copy)]
pub struct AdmittedSession<'a> {
    pub session_id: Uuid,
    /// The machine resolving the session's checkouts, from trusted local configuration.
    pub execution_machine_id: Uuid,
    pub project_id: Uuid,
    pub source: &'a str,
    pub external_id: &'a str,
}

/// Start a binding for the admitted session. A session that no longer matches its admission
/// writes nothing and answers [`BindingStart::CheckoutSnapshotUnavailable`]; Python checks none
/// of it.
pub async fn start(
    pool: &Pool,
    admitted: AdmittedSession<'_>,
    event: &HookEvent,
) -> Result<BindingStart, SessionVariableError> {
    let AdmittedSession {
        session_id,
        execution_machine_id,
        project_id,
        ..
    } = admitted;
    pool.transaction(None, async |txn| {
        if !still_admitted(txn, admitted).await? {
            return Ok(BindingStart::CheckoutSnapshotUnavailable);
        }
        let request = mutate_in(txn, session_id, &[BINDINGS, CLAIMED], false, |variables| {
            let plan = plan_start(variables, event);
            if matches!(plan, StartPlan::Insert { .. }) {
                let selected = claimed_selection(variables, event.timestamp);
                (StartRequest::Snapshot(selected), false)
            } else {
                let (outcome, changed) =
                    apply_start(variables, event, plan, &CheckoutFacts::default());
                (StartRequest::Finished(outcome), changed)
            }
        })
        .await?;
        let selected = match request {
            StartRequest::Finished(outcome) => return Ok(outcome),
            StartRequest::Snapshot(selected) => selected,
        };
        // The first scoped mutation keeps the session-variable lock through checkout lookup
        // and insertion. A concurrent task selection cannot change the snapshot in between.
        let facts = match checkout_facts(txn, project_id, execution_machine_id, selected.as_deref())
            .await?
        {
            Ok(facts) => facts,
            Err(outcome) => return Ok(outcome),
        };
        let keys = [BINDINGS, CHECKOUT_MAPS, CLAIMED];
        mutate_in(txn, session_id, &keys, false, |variables| {
            start_in(variables, event, &facts)
        })
        .await
    })
    .await
}

/// Record a Codex turn's task selection and checkout snapshot for the admitted session
/// (task_tool_bindings.py:234-249). Any other event writes nothing, and neither does a session
/// that no longer matches its admission, as for [`start`].
pub async fn begin_turn(
    pool: &Pool,
    admitted: AdmittedSession<'_>,
    event: &HookEvent,
) -> Result<BindingStart, SessionVariableError> {
    if turn_id(event).is_none() {
        return Ok(BindingStart::Accepted);
    }
    let AdmittedSession {
        session_id,
        execution_machine_id,
        project_id,
        ..
    } = admitted;
    pool.transaction(None, async |txn| {
        if !still_admitted(txn, admitted).await? {
            return Ok(BindingStart::CheckoutSnapshotUnavailable);
        }
        let selected = mutate_in(txn, session_id, &[TURN, CLAIMED], false, |variables| {
            (claimed_selection(variables, event.timestamp), false)
        })
        .await?;
        let facts = match checkout_facts(txn, project_id, execution_machine_id, selected.as_deref())
            .await?
        {
            Ok(facts) => facts,
            Err(outcome) => return Ok(outcome),
        };
        let keys = [TURN, CHECKOUT_MAPS, CLAIMED];
        mutate_in(txn, session_id, &keys, false, |variables| {
            (
                BindingStart::Accepted,
                begin_turn_in(variables, event, &facts),
            )
        })
        .await
    })
    .await
}

/// Lock the session's variables, then check its row against the admission. The share lock keeps
/// a matching row as admitted until the transaction ends, so no project move lands before the
/// write.
async fn still_admitted(
    txn: &Transaction<'_>,
    admitted: AdmittedSession<'_>,
) -> Result<bool, SessionVariableError> {
    txn.acquire_lock(&SessionVariableMutation {
        session_id: admitted.session_id,
    })
    .await?;
    let row = txn
        .query_opt(
            "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
             AND source = $4 AND external_id = $5 FOR SHARE",
            &[
                &admitted.session_id,
                &admitted.execution_machine_id,
                &admitted.project_id,
                &admitted.source,
                &admitted.external_id,
            ],
        )
        .await?;
    Ok(row.is_some())
}

/// Complete a binding for the admitted session, including a before-tool refusal.
pub async fn complete(
    pool: &Pool,
    session_id: Uuid,
    event: &HookEvent,
) -> Result<(), SessionVariableError> {
    pool.transaction(None, async |txn| {
        complete_binding(txn, session_id, event).await
    })
    .await
}

/// Complete an AfterTool binding within the shell receipt's remaining database budget.
pub async fn complete_until(
    pool: &Pool,
    session_id: Uuid,
    event: &HookEvent,
    cutoff: Instant,
) -> Result<(), SessionVariableError> {
    if Instant::now() >= cutoff {
        return Err(TransactionError::DeadlinePassed.into());
    }
    pool.transaction_until(cutoff.into(), None, async |txn| {
        complete_binding(txn, session_id, event).await
    })
    .await
}

async fn complete_binding(
    txn: &Transaction<'_>,
    session_id: Uuid,
    event: &HookEvent,
) -> Result<(), SessionVariableError> {
    mutate_in(txn, session_id, &[BINDINGS], false, |variables| {
        ((), complete_in(variables, event))
    })
    .await
}

pub(super) fn start_in(
    variables: &mut Map<String, Value>,
    event: &HookEvent,
    facts: &CheckoutFacts,
) -> (BindingStart, bool) {
    let plan = plan_start(variables, event);
    apply_start(variables, event, plan, facts)
}

/// Record a Codex turn's task selection (task_tool_bindings.py:234-249). Returns whether the
/// variables changed.
pub(super) fn begin_turn_in(
    variables: &mut Map<String, Value>,
    event: &HookEvent,
    facts: &CheckoutFacts,
) -> bool {
    let Some(turn) = turn_id(event) else {
        return false;
    };
    let selected = selection_at(variables, event.timestamp);
    let checkouts = checkout_tasks(variables, selected, facts);
    let turn = json!({
        "turn_id": turn,
        "started_at": epoch_seconds(event.timestamp),
        "selection_count": selection_count(variables),
        "checkout_tasks": share_checkout_map(variables, checkouts)
    });
    variables.insert(TURN.into(), turn);
    true
}

/// The turn id of a Codex turn; any other provider's turn records nothing.
fn turn_id(event: &HookEvent) -> Option<&Value> {
    (event.source == SessionSource::Codex)
        .then(|| event.data.get("turn_id"))
        .flatten()
        .filter(|turn| truthy(turn))
}

fn claimed_selection(variables: &Map<String, Value>, at: OffsetDateTime) -> Option<String> {
    selection_at(variables, at)
        .filter(|task| is_claimed(variables, task))
        .map(str::to_owned)
}

fn epoch_seconds(at: OffsetDateTime) -> f64 {
    at.unix_timestamp() as f64 + f64::from(at.nanosecond()) / 1e9
}

fn selection_count(variables: &Map<String, Value>) -> usize {
    variables
        .get(SELECTIONS)
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// Freeze owned checkouts, and the selected task for checkouts of its lineage
/// (checkout_task_attribution.py:32-56).
fn checkout_tasks(
    variables: &Map<String, Value>,
    selected: Option<&str>,
    facts: &CheckoutFacts,
) -> Map<String, Value> {
    facts
        .roots
        .iter()
        .map(|(root, owner)| {
            let task = owner.as_str().and_then(|task| {
                if facts.selected_lineage.contains(task) {
                    selected
                } else {
                    is_claimed(variables, task).then_some(task)
                }
            });
            (root.clone(), json!(task))
        })
        .collect()
}

/// Store a checkout map under its content key, unless an equal one is there, and return the value
/// that refers to it. An empty map stays inline.
fn share_checkout_map(variables: &mut Map<String, Value>, checkouts: Map<String, Value>) -> Value {
    if checkouts.is_empty() {
        return Value::Object(checkouts);
    }
    // Rows come from the database in any order.
    let sorted: BTreeMap<_, _> = checkouts.iter().collect();
    let key = hex(&Sha256::digest(json!(sorted).to_string()));
    let maps = variables.entry(CHECKOUT_MAPS).or_insert_with(|| json!({}));
    if !maps.is_object() {
        *maps = json!({});
    }
    maps[&key] = Value::Object(checkouts);
    Value::String(key)
}

fn plan_start(variables: &Map<String, Value>, event: &HookEvent) -> StartPlan {
    let source = event.source.as_str();
    let execution = execution_id(event);
    let anonymous = execution.is_none();
    let key = execution.map_or_else(
        || format!("{source}:anonymous:{}", isoformat_utc(event.timestamp)),
        |id| format!("{source}:{id}"),
    );
    let calls = variables.get(BINDINGS).and_then(Value::as_object);
    if continuation_alias(event).is_some() {
        let matched = calls.and_then(|calls| matching_binding(variables, calls, event));
        if let Some((binding, call)) = matched.filter(|(_, call)| call.is_object())
            && !call
                .get("aliases")
                .and_then(Value::as_array)
                .is_some_and(|aliases| aliases.iter().any(|alias| alias.as_str() == Some(&key)))
        {
            return StartPlan::AddAlias {
                binding: binding.into(),
                alias: key,
            };
        }
        return StartPlan::NoChange(BindingStart::Accepted);
    }
    if event
        .metadata
        .get("_native_subagent_binding")
        .is_some_and(truthy)
    {
        let mut stale: Vec<String> = calls
            .into_iter()
            .flatten()
            .filter(|(_, call)| {
                is_true(call, "pending")
                    && matches!(
                        call.get("tool_name").and_then(Value::as_str),
                        Some("Task" | "Agent")
                    )
                    && call
                        .get("task_id")
                        .and_then(Value::as_str)
                        .is_some_and(|task| !is_claimed(variables, task))
            })
            .map(|(key, _)| key.clone())
            .collect();
        if !stale.is_empty() {
            stale.sort_unstable();
            return StartPlan::NoChange(BindingStart::StaleNativeAgents(stale));
        }
    }
    if calls
        .and_then(|calls| calls.get(&key))
        .is_some_and(Value::is_object)
    {
        return StartPlan::NoChange(BindingStart::Accepted);
    }
    StartPlan::Insert { key, anonymous }
}

fn apply_start(
    variables: &mut Map<String, Value>,
    event: &HookEvent,
    plan: StartPlan,
    facts: &CheckoutFacts,
) -> (BindingStart, bool) {
    let (key, anonymous) = match plan {
        StartPlan::NoChange(outcome) => return (outcome, false),
        StartPlan::AddAlias { binding, alias } => {
            let mut calls = bindings(variables);
            let Some(call) = calls.get_mut(&binding).and_then(Value::as_object_mut) else {
                return (BindingStart::Accepted, false);
            };
            let mut aliases = match call.remove("aliases") {
                Some(Value::Array(aliases)) => aliases,
                _ => Vec::new(),
            };
            aliases.push(json!(alias));
            call.insert("aliases".into(), Value::Array(aliases));
            variables.insert(BINDINGS.into(), Value::Object(calls));
            return (BindingStart::Accepted, true);
        }
        StartPlan::Insert { key, anonymous } => (key, anonymous),
    };
    let selected = selection_at(variables, event.timestamp).map(str::to_owned);
    let checkouts = checkout_tasks(variables, selected.as_deref(), facts);
    let mut call = json!({
        "started_at": epoch_seconds(event.timestamp),
        "task_id": selected,
        "tool_name": event.data.get("tool_name").map_or_else(String::new, py_str),
        "pending": true,
        "fences_switch": fences_switch(event),
        "checkout_tasks": share_checkout_map(variables, checkouts)
    });
    if event.source == SessionSource::Codex
        && let Some(outer) = event
            .metadata
            .get("_native_shell_outer_call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    {
        call["native_outer_call_id"] = json!(outer);
    }
    if anonymous {
        call["anonymous"] = json!(true);
        call["source"] = json!(event.source.as_str());
        call["selection_count"] = json!(selection_count(variables));
    }
    let mut calls = bindings(variables);
    calls.insert(key, call);
    variables.insert(BINDINGS.into(), Value::Object(calls));
    (BindingStart::Accepted, true)
}

pub(super) fn complete_in(variables: &mut Map<String, Value>, event: &HookEvent) -> bool {
    let mut calls = bindings(variables);
    let Some((key, previous)) = matching_binding(variables, &calls, event) else {
        return false;
    };
    if is_true(previous, "abandoned") {
        return false;
    }
    let key = key.to_owned();
    let returned = returned_aliases(event, is_true(previous, "fences_switch"));
    let continuation = continuation_alias(event).is_some();
    let failed = event.metadata.get("is_failure") == Some(&Value::Bool(true));
    let mut pending =
        event.data.get("_verification_pending") == Some(&Value::Bool(true)) || !returned.is_empty();
    if continuation && is_true(previous, "background") {
        pending |= !terminal_background_receipt(event);
    }
    if failed && !continuation {
        pending = false;
    }
    let mut aliases = returned;
    if let Some(previous) = previous.get("aliases").and_then(Value::as_array) {
        aliases.extend(previous.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let Some(call) = calls.get_mut(&key).and_then(Value::as_object_mut) else {
        return false;
    };
    call.insert("aliases".into(), json!(aliases));
    call.insert("pending".into(), json!(pending));
    call.insert("background".into(), json!(pending));
    variables.insert(BINDINGS.into(), Value::Object(calls));
    true
}

/// Completes the binding of a call the CLI denied, as a failure that returned nothing.
/// Only the exact `source:call_id` key counts. An alias or an anonymous match could end a
/// different call that is still running.
pub fn complete_denied(variables: &mut Map<String, Value>, source: &str, call_id: &str) -> bool {
    let Some(call) = variables
        .get_mut(BINDINGS)
        .and_then(|calls| calls.get_mut(format!("{source}:{call_id}")))
        .filter(|call| is_true(call, "pending") && !is_true(call, "abandoned"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    call.insert("pending".into(), json!(false));
    call.insert("background".into(), json!(false));
    true
}

/// The stored call has no readable start, so nothing proves that a late hook belongs to it.
#[derive(Debug, PartialEq, Eq)]
pub struct UnreadableStart;

/// Completes the one pending call that an archived after-tool hook proves ended, and answers
/// its call id. A call that started after the hook's own time reused the id and stays open, and
/// so does a job that the hook reports as still running. An anonymous match never counts.
pub fn complete_archived(
    variables: &mut Map<String, Value>,
    event: &HookEvent,
) -> Result<Option<String>, UnreadableStart> {
    let Some(calls) = variables.get(BINDINGS).and_then(Value::as_object) else {
        return Ok(None);
    };
    let named = named_bindings(calls, event);
    let &[(key, call)] = named.as_slice() else {
        return Ok(None);
    };
    if !is_true(call, "pending") || is_true(call, "abandoned") {
        return Ok(None);
    }
    let key = key.to_owned();
    let started = call.get("started_at").and_then(Value::as_f64);
    let mut trial = Map::from_iter([(BINDINGS.to_owned(), json!({ key.as_str(): call }))]);
    let ended = complete_in(&mut trial, event)
        && trial
            .get(BINDINGS)
            .and_then(|calls| calls.get(&key))
            .is_some_and(|call| !is_true(call, "pending"));
    if !ended {
        return Ok(None);
    }
    if started.ok_or(UnreadableStart)? > epoch_seconds(event.timestamp) {
        return Ok(None);
    }
    let Some((_, call_id)) = key.split_once(':') else {
        return Ok(None);
    };
    let call_id = call_id.to_owned();
    Ok(complete_in(variables, event).then_some(call_id))
}

fn bindings(variables: &Map<String, Value>) -> Map<String, Value> {
    variables
        .get(BINDINGS)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.is_object())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn is_claimed(variables: &Map<String, Value>, task: &str) -> bool {
    variables
        .get(CLAIMED)
        .and_then(Value::as_object)
        .is_some_and(|claims| claims.contains_key(task))
}

fn selection_at(variables: &Map<String, Value>, timestamp: OffsetDateTime) -> Option<&str> {
    let history = variables.get(SELECTIONS)?.as_array()?;
    history
        .iter()
        .rev()
        .find_map(|entry| {
            let epoch = entry.get("epoch")?.as_str()?;
            let at = DateTime::parse_from_rfc3339(epoch)
                .map(|date| date.timestamp_micros())
                .or_else(|_| {
                    NaiveDateTime::parse_from_str(epoch, "%Y-%m-%dT%H:%M:%S%.f")
                        .map(|date| date.and_utc().timestamp_micros())
                })
                .ok()?;
            (i128::from(at) * 1_000 <= timestamp.unix_timestamp_nanos())
                .then(|| entry.get("task_id").and_then(Value::as_str))
        })
        .flatten()
}

fn fences_switch(event: &HookEvent) -> bool {
    let name = event
        .data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(name, "Bash" | "Shell" | "Task" | "Agent") || DIRECT_EXEC_NAMES.contains(&name) {
        return true;
    }
    if FUNCTIONS_EXEC_NAMES.contains(&name) {
        let arguments = event
            .data
            .get("arguments")
            .or_else(|| event.data.get("tool_input"))
            .unwrap_or(&Value::Null);
        return extract_functions_exec_command(arguments).is_some();
    }
    event
        .data
        .get("canonical_tool_kind")
        .and_then(Value::as_str)
        == Some("shell")
}

fn code_mode_call(event: &HookEvent) -> bool {
    let name = event
        .data
        .get("_original_tool_name")
        .filter(|name| truthy(name))
        .or_else(|| {
            event
                .metadata
                .get("original_tool_name")
                .filter(|name| truthy(name))
        })
        .or_else(|| event.data.get("tool_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    FUNCTIONS_EXEC_NAMES.contains(&name) || WAIT_NAMES.contains(&name)
}

fn returned_output(event: &HookEvent) -> &Value {
    event
        .data
        .get("tool_output")
        .or_else(|| event.data.get("tool_response"))
        .unwrap_or(&Value::Null)
}

fn exec_results(output: &Value, code_mode: bool) -> Vec<Map<String, Value>> {
    if code_mode {
        decoded_exec_results(output, false)
    } else {
        structured_exec_results(output)
    }
}

fn returned_aliases(event: &HookEvent, shell_call: bool) -> BTreeSet<String> {
    let mut aliases = BTreeSet::new();
    let source = event.source.as_str();
    let output = returned_output(event);
    let code_mode = code_mode_call(event);
    if code_mode && let Some(cell) = extract_yielded_cell_id(&event.data) {
        aliases.insert(format!("{source}:cell:{cell}"));
    }
    let native_exit = !code_mode
        && event
            .data
            .get("tool_result")
            .and_then(Value::as_object)
            .and_then(definitive_exit_code)
            .is_some();
    if shell_call && !native_exit {
        if let Some(session) = extract_direct_exec_running_session_id(output) {
            aliases.insert(format!("{source}:session:{session}"));
        }
        for result in exec_results(output, code_mode) {
            if result.get("exit_code").is_none_or(Value::is_null)
                && let Some(session) = exec_session_id(&result)
            {
                aliases.insert(format!("{source}:session:{session}"));
            }
        }
    }
    if event.source == SessionSource::Claude
        && let Some((job, _)) = output.as_str().and_then(background_job_receipt)
    {
        aliases.insert(format!("{source}:job:{job}"));
    }
    aliases
}

fn terminal_background_receipt(event: &HookEvent) -> bool {
    let output = returned_output(event);
    let name = event
        .data
        .get("_original_tool_name")
        .or_else(|| event.data.get("tool_name"))
        .and_then(Value::as_str);
    if name == Some("TaskStop") && event.metadata.get("is_failure") != Some(&Value::Bool(true)) {
        return !output.is_null();
    }
    extract_direct_exec_terminal_result(output).is_some()
        || [event.data.get("tool_result"), output.get("task")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .any(|result| definitive_exit_code(result).is_some())
        || exec_results(output, code_mode_call(event))
            .iter()
            .any(|result| definitive_exit_code(result).is_some())
}

async fn checkout_facts(
    txn: &Transaction<'_>,
    project_id: Uuid,
    machine_id: Uuid,
    selected: Option<&str>,
) -> Result<Result<CheckoutFacts, BindingStart>, SessionVariableError> {
    let mut facts = CheckoutFacts::default();
    if let Some(selected) = selected {
        let Ok(task_id) = Uuid::parse_str(selected) else {
            return Ok(Err(BindingStart::MissingSelectedTask(selected.into())));
        };
        let rows = txn
            .query(
                "WITH RECURSIVE lineage(id) AS (
                SELECT id FROM tasks WHERE id = $1
                UNION
                SELECT t.parent_task_id FROM tasks t JOIN lineage ON t.id = lineage.id
                WHERE t.parent_task_id IS NOT NULL
            ) SELECT id FROM lineage",
                &[&task_id],
            )
            .await?;
        if rows.is_empty() {
            return Ok(Err(BindingStart::MissingSelectedTask(selected.into())));
        }
        facts.selected_lineage = rows
            .iter()
            .map(|row| row.get::<_, Uuid>(0).to_string())
            .collect();
    }
    let rows = txn
        .query(
            "SELECT worktree_path, task_id FROM worktrees
         WHERE project_id = $1 AND machine_id = $2 AND status <> 'deleting'
         UNION ALL
         SELECT clone_path, task_id FROM clones
         WHERE project_id = $1 AND machine_id = $2 AND status <> 'cleanup'",
            &[&project_id, &machine_id],
        )
        .await?;
    if !rows.is_empty() {
        let roots = tokio::task::spawn_blocking(move || {
            let mut roots = Map::new();
            for row in rows {
                let path: &str = row.get(0);
                let Some(root) = normalize_task_checkout_root(path) else {
                    continue;
                };
                let owner = if roots.contains_key(&root) {
                    None
                } else {
                    row.get::<_, Option<Uuid>>(1)
                };
                roots.insert(root, json!(owner));
            }
            roots
        })
        .await;
        let Ok(roots) = roots else {
            return Ok(Err(BindingStart::CheckoutSnapshotUnavailable));
        };
        facts.roots = roots;
    }
    Ok(Ok(facts))
}
