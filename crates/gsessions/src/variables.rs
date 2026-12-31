//! Session-owned variable writers, ported from Python's `mcp_proxy/tools/workflows/_variables.py`
//! and the authority gate in `workflows/engine/idle_declaration.py`.

use std::fmt::Display;

use chrono::Utc;
use gobby_core::admission::py_strip;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableMutation, decode_default_value, load_defaults, mutate_in,
};
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::ports::DefinitionCapabilities;
use crate::step_instances::{snapshot_workflow, step_policy};
use crate::store::session_row;

const AGENT_TYPE: &str = "_agent_type";
const SRT_RUN_SOCKET_ROOT: &str = "_agent_srt_socket_root";
const PENDING_REVIEWS: &str = "_memory_pending_task_reviews";
const REVIEW_RECORDS: &str = "_memory_task_review_records";
const REVIEW_DELIVERED: &str = "_memory_review_stop_delivered";
/// Review records kept besides those a pending review still needs.
const REVIEW_HISTORY: usize = 50;

/// The claim gate treats any nonempty checkout object as pending.
/// In the surrounding query, alias the session variable row as `sv`.
pub(crate) const HAS_UNCLAIMED_EDITS: &str = "EXISTS (
    SELECT 1 FROM jsonb_each(
        CASE WHEN jsonb_typeof(sv.variables -> 'session_unclaimed_edits') = 'object'
             THEN sv.variables -> 'session_unclaimed_edits' ELSE '{}'::jsonb END
    ) AS checkout(root, files)
    WHERE (CASE WHEN jsonb_typeof(files) = 'object' THEN files ELSE '{}'::jsonb END) <> '{}'::jsonb
)";

/// Python's `WORKSPACE_VARIABLE_NAMES`.
const WORKSPACE: [&str; 4] = [
    "_agent_workspace_dir",
    "_agent_workspace_epic_dir",
    "_agent_workspace_persistent",
    "_agent_workspace_definition",
];
/// Python's `SKILL_LIST_VARIABLE_NAMES`.
const SKILL_LISTS: [&str; 3] = [
    "required_skills",
    "claimed_task_extra_skills",
    "additional_skills",
];
/// The runtime's records of who edited what. Activating a definition neither writes nor
/// withdraws them.
pub const EDIT_LEDGERS: [&str; 12] = [
    "session_dirty_file_checkouts",
    "session_dirty_files",
    "session_unclaimed_edits",
    "task_edited_file_checkouts",
    "task_edited_checkout_hashes",
    "task_edited_checkout_times",
    "task_live_edit_starts",
    "task_edited_file_times",
    "task_edited_file_checkouts_history",
    "task_edited_file_checkouts_history_started_at",
    "session_edited_files",
    "task_edited_files",
];
/// The records of operator authority: approved dirty paths, held claims and the installed project
/// policy. Activating a definition neither writes nor withdraws them.
pub const OPERATOR_RECORDS: [&str; 3] = [
    "operator_dirty_path_approvals",
    "operator_claim_hold",
    "project_policy",
];
/// Python's `RESERVED_WORKFLOW_VARIABLES`: only trusted runtime code writes these.
///
/// Difference from Python: the last eleven names (the recorded turn prompt, the found-work
/// state and eight of the [`EDIT_LEDGERS`]) are reserved here only. Every caller of this list
/// refuses them, so a user's rule effect, step handler, inline success variable or registry
/// variable that sets one is refused where Python accepts it. The runtime's own writers write
/// them directly.
pub const RESERVED: [&str; 52] = [
    AGENT_TYPE,
    "project_policy",
    "_authored_merge_commits",
    "_block_reasons_shown",
    "_handoff_turn_end_pending",
    crate::chat_rows::WEB_CHAT_CLEARED,
    SRT_RUN_SOCKET_ROOT,
    "consecutive_tool_blocks",
    "contested_terminal_expiry",
    "handoff_compact_continue_pending",
    "handoff_pull_pending",
    "native_terminal_hosted",
    "operator_claim_hold",
    "operator_dirty_path_approvals",
    "session_dirty_file_checkouts",
    "session_dirty_files",
    "session_unclaimed_edits",
    "git_operation_ownership",
    REVIEW_RECORDS,
    PENDING_REVIEWS,
    REVIEW_DELIVERED,
    "task_edited_file_checkouts",
    "grok_pending_briefing",
    "grok_pending_delivery",
    "grok_pending_turn_context",
    "listed_servers",
    "open_tool_errors",
    "_pending_step_transition_notice",
    "servers_listed",
    "step_workflow_complete",
    "_agent_early_exit_step",
    "tool_block_pending",
    "turn_interrupt_initiated",
    "unlocked_tools",
    "_agent_blocked_tools",
    "_agent_blocked_mcp_tools",
    "is_subagent",
    "subagent_count",
    "is_spawned_agent",
    "_enforcement_denial_counts",
    "_current_user_prompt",
    "_codex_thread_wake",
    "_found_work_deferred_tasks",
    "_found_work_gate_armed_at",
    "task_edited_checkout_hashes",
    "task_edited_checkout_times",
    "task_live_edit_starts",
    "task_edited_file_times",
    "task_edited_file_checkouts_history",
    "task_edited_file_checkouts_history_started_at",
    "session_edited_files",
    "task_edited_files",
];
/// Python's `RESERVED_WORKFLOW_VARIABLE_PREFIXES`.
pub const RESERVED_PREFIXES: [&str; 4] = [
    "_agent_workspace_",
    "_last_blocked_",
    "edit_write_",
    "enforce_",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VariableScope {
    Session,
    Step,
}

pub struct VariableWrite<'a> {
    pub name: &'a str,
    pub value: Value,
    pub target: Uuid,
    pub scope: VariableScope,
}

pub(crate) struct OperatorSessionVariableWrite<'a> {
    pub(crate) name: &'a str,
    pub(crate) value: Value,
    pub(crate) target: Uuid,
}

/// Python's `AgentStepInstanceMutation` lock target.
pub struct StepInstanceMutation(Uuid);

impl StepInstanceMutation {
    pub fn new(session_id: Uuid) -> Self {
        Self(session_id)
    }
}

impl LockTarget for StepInstanceMutation {
    fn priority(&self) -> i32 {
        875
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("agent_step_instance:{}", self.0)]
    }
}

/// The session's variables as Python's `get_variables` layers them: stored over defaults.
pub(crate) async fn layered(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Map<String, Value>, SessionVariableError> {
    let mut variables = load_defaults(txn, session_id).await?;
    variables.extend(stored_variables(txn, session_id).await?);
    Ok(variables)
}

/// The session's stored variables, empty when none are stored or the stored value is
/// not an object.
pub async fn stored_variables(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Map<String, Value>, SessionVariableError> {
    let row = txn
        .query_opt(
            "SELECT variables::text FROM session_variables
             WHERE session_id = $1 AND jsonb_typeof(variables) = 'object'",
            &[&session_id],
        )
        .await?;
    match row {
        Some(row) => Ok(serde_json::from_str(&row.get::<_, String>(0))?),
        None => Ok(Map::new()),
    }
}

/// Complete session variable map with defaults and stored overrides.
pub async fn full_layered_variables(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Map<String, Value>, SessionVariableError> {
    layered(txn, session_id).await
}

/// One session variable as Python reads it: the stored value, or its default.
pub async fn stored_or_default(
    txn: &Transaction<'_>,
    session_id: Uuid,
    name: &str,
) -> Result<Option<Value>, SessionVariableError> {
    Ok(layered(txn, session_id).await?.remove(name))
}

const SELECT_EFFECTIVE_ROLE: &str = "SELECT stored.variables -> $3::text IS NULL AS from_default,
            COALESCE(stored.variables -> $3::text, role_default.default_value) AS role
     FROM sessions AS session_row
     LEFT JOIN session_variables AS stored ON stored.session_id = session_row.id
     LEFT JOIN LATERAL (
         SELECT default_value FROM session_variable_defaults
         WHERE name = $3 AND enabled AND deleted_at IS NULL
           AND (project_id = session_row.project_id OR project_id IS NULL)
         ORDER BY project_id IS NULL LIMIT 1
     ) AS role_default ON stored.variables -> $3::text IS NULL
     WHERE session_row.id = $1 AND ($2::uuid IS NULL OR session_row.project_id = $2)";

/// Read the effective agent role and check session ownership in one snapshot.
/// `None` means that no such session is in scope, `Some(None)` that it has no role.
pub async fn effective_agent_role(
    pool: &Pool,
    session_id: Uuid,
    project_id: Option<Uuid>,
) -> Result<Option<Option<Value>>, DomainError> {
    let client = pool.get().await.map_err(DomainError::internal)?;
    client
        .query_opt(
            SELECT_EFFECTIVE_ROLE,
            &[&session_id, &project_id, &AGENT_TYPE],
        )
        .await
        .and_then(|row| row.as_ref().map(effective_role).transpose())
        .map_err(DomainError::internal)
}

/// [`effective_agent_role`] inside the caller's transaction.
pub async fn effective_agent_role_in(
    txn: &Transaction<'_>,
    session_id: Uuid,
    project_id: Option<Uuid>,
) -> Result<Option<Option<Value>>, TransactionError> {
    let row = txn
        .query_opt(
            SELECT_EFFECTIVE_ROLE,
            &[&session_id, &project_id, &AGENT_TYPE],
        )
        .await?;
    Ok(row.as_ref().map(effective_role).transpose()?)
}

fn effective_role(row: &tokio_postgres::Row) -> Result<Option<Value>, tokio_postgres::Error> {
    let from_default: bool = row.try_get("from_default")?;
    let role: Option<Value> = row.try_get("role")?;
    Ok(role
        .map(|value| {
            if from_default {
                decode_default_value(value)
            } else {
                value
            }
        })
        .filter(|value| !value.is_null()))
}

/// The session's step variables over the defaults of its definition's current step workflow,
/// or none without a step instance or with a refused snapshot. A refused definition gives no
/// defaults, and a disabled instance reads its stored variables only.
pub async fn step_variables(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<Map<String, Value>>, TransactionError> {
    let Some(policy) = step_policy(txn, session_id, true).await? else {
        return Ok(None);
    };
    let Some((_, installed)) = policy.validated_workflows(session_id) else {
        return Ok(None);
    };
    let mut variables = match installed.map(|mut workflow| workflow["variables"].take()) {
        Some(Value::Object(defaults)) => defaults,
        _ => Map::new(),
    };
    variables.extend(policy.variables);
    Ok(Some(variables))
}

/// Why a step variable write was rolled back.
#[derive(Debug, thiserror::Error)]
enum StepWriteError {
    #[error(transparent)]
    Storage(#[from] TransactionError),
    #[error("the stored step snapshot does not validate")]
    RefusedSnapshot,
}

/// Writes one variable for `caller`. The answer is Python's tool result, refusals included.
/// A step write under a refused snapshot stores nothing and answers an `Internal` error, where
/// Python's tool raises.
pub async fn set_variable(
    pool: &Pool,
    definitions: &dyn DefinitionCapabilities,
    caller: Option<Uuid>,
    write: VariableWrite<'_>,
) -> Result<Value, DomainError> {
    if let Some(refusal) = write_refusal(pool, definitions, caller, &write).await? {
        return Ok(failure(authority_message(&refusal)));
    }
    persist_variable(pool, write).await
}

/// Native HTTP entry for an admitted operator with proof of the machine bearer.
pub(crate) async fn set_operator_session_variable(
    pool: &Pool,
    write: OperatorSessionVariableWrite<'_>,
) -> Result<Value, DomainError> {
    if let Some(refusal) = protected_name_refusal(write.name) {
        return Ok(json!({
            "success": false,
            "error": authority_message(&refusal),
            "code": "protected_session_variable",
        }));
    }
    persist_variable(
        pool,
        VariableWrite {
            name: write.name,
            value: write.value,
            target: write.target,
            scope: VariableScope::Session,
        },
    )
    .await
}

fn authority_message(refusal: &str) -> String {
    format!("Rule enforced by Gobby: [native-variable-authority]\n{refusal}")
}

async fn persist_variable(pool: &Pool, write: VariableWrite<'_>) -> Result<Value, DomainError> {
    let VariableWrite {
        name,
        value,
        target,
        scope,
    } = write;
    if SKILL_LISTS.contains(&name) && !is_skill_list(&value) {
        return Ok(failure(format!(
            "Variable '{name}' requires a JSON array of non-empty skill names."
        )));
    }
    let mut value = coerce(value)?;
    if name == "session_task"
        && let Some(reference) = value.as_str()
        && let Some(task) = session_task(pool, target, reference).await
    {
        value = Value::String(task);
    }
    match scope {
        VariableScope::Step => {
            let mut updates = Map::new();
            updates.insert(name.to_owned(), value.clone());
            let updated = pool
                .transaction(
                    Some(&StepInstanceMutation(target)),
                    async |txn| -> Result<_, StepWriteError> {
                        let row = txn
                            .query_opt(
                                "UPDATE agent_step_instances
                                 SET variables = COALESCE(variables, '{}'::jsonb) || $1,
                                     updated_at = $2
                                 WHERE session_id = $3
                                 RETURNING snapshot_json",
                                &[&Value::Object(updates), &Utc::now(), &target],
                            )
                            .await?;
                        let Some(row) = row else {
                            return Ok(false);
                        };
                        if snapshot_workflow(&row.get(0)).is_none() {
                            tracing::warn!(
                                session_id = %target,
                                "Refusing a step variable write under an invalid step instance snapshot"
                            );
                            return Err(StepWriteError::RefusedSnapshot);
                        }
                        Ok(true)
                    },
                )
                .await
                .map_err(DomainError::internal)?;
            if !updated {
                return Ok(failure("No agent-step instance found for session"));
            }
            Ok(json!({"success": true, "value": value, "scope": "step"}))
        }
        VariableScope::Session => {
            mutate(pool, target, &[name], |variables| {
                variables.insert(name.to_owned(), value.clone());
                true
            })
            .await?;
            Ok(json!({"success": true, "value": value, "scope": "session"}))
        }
    }
}

fn failure(error: impl Display) -> Value {
    json!({"success": false, "error": error.to_string()})
}

/// `mutate_in` in its own transaction, without defaults. The mutator returns whether to write.
async fn mutate(
    pool: &Pool,
    session_id: Uuid,
    keys: &[&str],
    mutator: impl FnOnce(&mut Map<String, Value>) -> bool,
) -> Result<(), DomainError> {
    pool.transaction(None, async |txn| {
        mutate_in(txn, session_id, keys, false, |variables| {
            ((), mutator(variables))
        })
        .await
    })
    .await
    .map_err(DomainError::internal)
}

/// Whether a queued, pending or running agent run names the session as its child, or the session's
/// step instance is enabled. A corrupt stored snapshot still counts as a seat, so it refuses.
pub async fn holds_seat(txn: &Transaction<'_>, session_id: Uuid) -> Result<bool, TransactionError> {
    let row = txn
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM agent_runs WHERE child_session_id = $1
                            AND status IN ('queued', 'pending', 'running'))
                 OR EXISTS (SELECT 1 FROM agent_step_instances
                            WHERE session_id = $1 AND enabled)",
            &[&session_id],
        )
        .await?;
    Ok(row.get(0))
}

/// Python's `native_variable_write_error` without its prefix. `None` admits the write.
async fn write_refusal(
    pool: &Pool,
    definitions: &dyn DefinitionCapabilities,
    caller: Option<Uuid>,
    write: &VariableWrite<'_>,
) -> Result<Option<String>, DomainError> {
    let (role, row, seated) = match caller {
        None => (None, None, false),
        Some(caller) => pool
            .transaction(None, async |txn| -> Result<_, SessionVariableError> {
                let role = layered(txn, caller).await?.remove(AGENT_TYPE);
                let row = session_row(txn, caller).await?;
                Ok((role, row, holds_seat(txn, caller).await?))
            })
            .await
            .map_err(DomainError::internal)?,
    };
    if let Some(role) = &role
        && role.as_str().is_none_or(str::is_empty)
    {
        return Ok(Some(format!(
            "Native set_variable is blocked for agent definition {}.",
            python_repr(role)
        )));
    }
    let name = write.name;
    if let Some(refusal) = protected_name_refusal(name) {
        return Ok(Some(refusal));
    }
    let Some(row) = row else {
        return Ok(Some(
            "Native set_variable requires a resolved calling session.".to_owned(),
        ));
    };
    if role.is_none() && seated {
        return Ok(Some(
            "The calling seat has no protected active agent definition.".to_owned(),
        ));
    }
    let caller = row.id;
    let operator = row.agent_run_id.is_none()
        && row.agent_depth.unwrap_or_default() == 0
        && role.is_none_or(|role| role == "default");
    if operator || definitions.holds(caller, "write_session_variables").await? {
        return Ok(None);
    }
    if definitions.holds(caller, "write_own_step_phase").await? {
        if name == "phase" && write.scope == VariableScope::Step && write.target == caller {
            return Ok(None);
        }
        return Ok(Some(format!(
            "The calling definition for session {caller} may write only its own step variable \
             'phase', at scope 'step'."
        )));
    }
    Ok(Some(format!(
        "The calling definition for session {caller} does not grant write_session_variables."
    )))
}

fn protected_name_refusal(name: &str) -> Option<String> {
    if WORKSPACE.contains(&name) {
        return Some(format!(
            "Native set_variable may not rebind the agent workspace {}.",
            string_repr(name)
        ));
    }
    if RESERVED.contains(&name)
        || RESERVED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    {
        return Some(format!(
            "Native set_variable may not change the reserved variable {}. \
             set_variable remains available for other permitted variables.",
            string_repr(name)
        ));
    }
    None
}

fn is_skill_list(value: &Value) -> bool {
    value.as_array().is_some_and(|items| {
        items
            .iter()
            .all(|item| item.as_str().is_some_and(|text| !py_strip(text).is_empty()))
    })
}

/// Python's `_coerce_value`: a string spelling a boolean, null or number becomes that value.
/// A number in other than ASCII digits stays text, where Python reads it.
fn coerce(value: Value) -> Result<Value, DomainError> {
    let Value::String(text) = &value else {
        return Ok(value);
    };
    let stripped = py_strip(text);
    match stripped.to_lowercase().as_str() {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        "null" | "none" => return Ok(Value::Null),
        _ => {}
    }
    let Some(number) = without_digit_separators(stripped) else {
        return Ok(value);
    };
    let unsigned = number.strip_prefix(['+', '-']).unwrap_or(&number);
    if !unsigned.is_empty() && unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(integer) = number.parse::<i64>() {
            return Ok(Value::from(integer));
        }
        if let Ok(integer) = number.parse::<u64>() {
            return Ok(Value::from(integer));
        }
        // Python stores an integer of any size. This JSON value cannot hold it, and a float
        // would change it.
        return Err(DomainError::new(
            DomainErrorClass::Internal,
            "the integer does not fit 64 bits",
        ));
    }
    match number.parse::<f64>() {
        // Python writes `NaN` and `Infinity`, which jsonb refuses.
        Ok(float) => serde_json::Number::from_f64(float)
            .map(Value::Number)
            .ok_or_else(|| {
                DomainError::new(DomainErrorClass::Internal, "the number is not finite")
            }),
        Err(_) => Ok(value),
    }
}

/// The text without Python's `_` separators, or none when one is not between two digits.
fn without_digit_separators(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digit = |index: Option<usize>| {
        index
            .and_then(|index| bytes.get(index))
            .is_some_and(u8::is_ascii_digit)
    };
    let placed = bytes.iter().enumerate().all(|(index, byte)| {
        *byte != b'_' || (digit(index.checked_sub(1)) && digit(Some(index + 1)))
    });
    placed.then(|| text.replace('_', ""))
}

/// Python's `resolve_session_task_value`: a `#N` or `N` becomes the task's ID in the target
/// session's project. Any failure leaves the text as given.
async fn session_task(pool: &Pool, target: Uuid, reference: &str) -> Option<String> {
    let numeric = !reference.is_empty() && reference.chars().all(char::is_numeric);
    if !reference.starts_with('#') && !numeric {
        return None;
    }
    let client = pool.get().await.ok()?;
    let project: String = client
        .query_opt(
            "SELECT project_id::text FROM sessions WHERE id = $1",
            &[&target],
        )
        .await
        .ok()??
        .try_get(0)
        .ok()?;
    match resolve_task_reference(&client, reference, &project).await {
        Ok(ScopedRefResolution::Found(task)) => Some(task),
        _ => None,
    }
}

/// Python's `str` of a decoded JSON value.
pub(crate) fn python_str(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        other => python_repr(other),
    }
}

/// Python's `repr` of a decoded JSON value.
fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => string_repr(text),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(python_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<_> = fields
                .iter()
                .map(|(key, item)| format!("{}: {}", string_repr(key), python_repr(item)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

pub(crate) fn string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::from(quote);
    for character in text.chars() {
        match character {
            '\\' => repr.push_str("\\\\"),
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            _ if character == quote => repr.extend(['\\', quote]),
            _ if character.is_control() => {
                repr.push_str(&format!("\\x{:02x}", u32::from(character)));
            }
            _ => repr.push(character),
        }
    }
    repr.push(quote);
    repr
}

/// Sets the protected marker for a pipeline session owned by this machine.
pub async fn mark_pipeline_agent_type(
    pool: &Pool,
    session_id: Uuid,
    machine_id: Uuid,
) -> Result<(), DomainError> {
    let marked = pool
        .transaction(None, async |txn| {
            txn.acquire_lock(&SessionVariableMutation { session_id })
                .await?;
            let session = txn
                .query_opt(
                    "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2
                     AND source = 'pipeline' FOR UPDATE",
                    &[&session_id, &machine_id],
                )
                .await?;
            if session.is_none() {
                return Ok::<_, SessionVariableError>(false);
            }
            mutate_in(txn, session_id, &[AGENT_TYPE], false, |variables| {
                variables.insert(AGENT_TYPE.to_owned(), Value::from("pipeline"));
                (true, true)
            })
            .await
        })
        .await
        .map_err(DomainError::internal)?;
    if !marked {
        return Err(DomainError::new(
            DomainErrorClass::Missing,
            "Pipeline session is unavailable",
        ));
    }
    Ok(())
}

/// Records the sandbox runtime's socket root for the session's run. `None` or an empty root
/// withdraws it.
pub async fn set_srt_run_socket_root(
    pool: &Pool,
    session_id: Uuid,
    root: Option<&str>,
) -> Result<(), DomainError> {
    mutate(
        pool,
        session_id,
        &[SRT_RUN_SOCKET_ROOT],
        |variables| match root.filter(|root| !root.is_empty()) {
            Some(root) => {
                variables.insert(SRT_RUN_SOCKET_ROOT.to_owned(), Value::from(root));
                true
            }
            None => variables.remove(SRT_RUN_SOCKET_ROOT).is_some(),
        },
    )
    .await
}

/// Records a closure's memory review for the caller, then for every other session whose queue
/// still holds that closure. Returns the caller's pending reviews and records.
pub async fn record_memory_review(
    pool: &Pool,
    session_id: Uuid,
    record: Value,
) -> Result<Value, DomainError> {
    acknowledge(pool, session_id, &record, false).await?;
    // The caller is committed before the scan, and each recipient is read again under its
    // own lock, so a queue withdrawn in between is left alone.
    let queued = json!([{"closure_id": record.get("closure_id")}]);
    let recipients = pool
        .transaction(None, async |txn| -> Result<_, TransactionError> {
            txn.query(
                "SELECT session_id FROM session_variables
                 WHERE variables -> $1::text @> $2 AND session_id <> $3",
                &[&PENDING_REVIEWS, &queued, &session_id],
            )
            .await
        })
        .await
        .map_err(DomainError::internal)?;
    for recipient in recipients {
        acknowledge(pool, recipient.get(0), &record, true).await?;
    }
    let mut variables = pool
        .transaction(None, async |txn| layered(txn, session_id).await)
        .await
        .map_err(DomainError::internal)?;
    variables.retain(|key, _| [PENDING_REVIEWS, REVIEW_RECORDS].contains(&key.as_str()));
    Ok(Value::Object(variables))
}

async fn acknowledge(
    pool: &Pool,
    session_id: Uuid,
    record: &Value,
    queued_only: bool,
) -> Result<(), DomainError> {
    fn closure(item: &Value) -> Option<&Value> {
        item.get("closure_id")
    }
    let keys = [PENDING_REVIEWS, REVIEW_RECORDS, REVIEW_DELIVERED];
    mutate(pool, session_id, &keys, |variables| {
        let list = |key: &str| match variables.get(key) {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        let pending = list(PENDING_REVIEWS);
        let is_pending = |item: &Value| {
            closure(item).is_some_and(|id| pending.iter().any(|p| closure(p) == Some(id)))
        };
        if queued_only && !is_pending(record) {
            return false;
        }
        let mut records = list(REVIEW_RECORDS);
        records.retain(|item| item.is_object() && closure(item) != closure(record));
        records.push(record.clone());
        let (required, mut kept): (Vec<_>, Vec<_>) = records.into_iter().partition(is_pending);
        kept.drain(..kept.len().saturating_sub(REVIEW_HISTORY));
        kept.extend(required);
        let complete = !pending.is_empty()
            && pending.iter().all(|item| {
                closure(item).is_some_and(|id| kept.iter().any(|r| closure(r) == Some(id)))
            });
        variables.insert(REVIEW_RECORDS.to_owned(), Value::Array(kept));
        if complete {
            variables.insert(REVIEW_DELIVERED.to_owned(), Value::Bool(true));
        }
        true
    })
    .await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::coerce;

    #[test]
    fn only_ascii_digits_become_a_number() {
        for (given, stored) in [
            ("12", json!(12)),
            ("\u{661}\u{662}", json!("\u{661}\u{662}")),
            ("\u{661}.\u{662}", json!("\u{661}.\u{662}")),
        ] {
            assert_eq!(coerce(json!(given)).expect("coerced"), stored, "{given}");
        }
    }
}
