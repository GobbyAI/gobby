//! The launch prompt latch on a terminal row.

use serde_json::{Value, json};
use uuid::Uuid;

use super::super::{
    Origin, Refusal, Stage, Terminal, UNRESOLVED_MAX_ENTRIES, UNRESOLVED_MAX_SERIALIZED_BYTES,
    WriteFailure, ascii_json_len, fingerprint, repository,
};

const LAUNCH_RESERVED: &str = "reserved";

pub(in crate::write) fn is_launch_latch(entry: &Value) -> bool {
    entry["launch_prompt_target"].is_string()
}

pub fn has_pending_launch_prompt(terminal: &Terminal) -> bool {
    terminal
        .unresolved_writes
        .as_object()
        .is_some_and(|writes| writes.values().any(is_launch_latch))
}

pub(in crate::write) fn refuse_pending_launch(
    terminal: &Terminal,
    origin: Origin,
) -> Result<(), Refusal> {
    if origin != Origin::Operator && has_pending_launch_prompt(terminal) {
        return Err(Refusal::Write(WriteFailure {
            stage: Stage::None,
            code: "launch_prompt_pending".into(),
            detail: "launch_prompt_pending".into(),
        }));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LaunchPromptMarker {
    Reserved,
    Dispatched,
}

pub fn launch_prompt_marker(terminal: &Terminal, key: &str) -> Option<LaunchPromptMarker> {
    let entry = terminal.unresolved_writes.get(key)?;
    let target = entry.get("launch_prompt_target")?.as_str()?;
    if target == LAUNCH_RESERVED {
        return (entry.as_object()?.len() == 1).then_some(LaunchPromptMarker::Reserved);
    }
    let hash = |text: &str| text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    (hash(target) && hash(entry.get("payload_fingerprint")?.as_str()?))
        .then_some(LaunchPromptMarker::Dispatched)
}

/// Reserve input while the caller holds the exact terminal row lock.
pub async fn reserve_launch_prompt_in(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    terminal: &Terminal,
    key: &str,
) -> Result<(), Refusal> {
    let mut writes = terminal
        .unresolved_writes
        .as_object()
        .cloned()
        .unwrap_or_default();
    if writes.contains_key(key) || writes.values().any(is_launch_latch) {
        return Err(Refusal::IdempotencyConflict);
    }
    writes.insert(key.into(), json!({"launch_prompt_target": LAUNCH_RESERVED}));
    let writes = Value::Object(writes);
    if terminal
        .unresolved_writes
        .as_object()
        .is_some_and(|entries| entries.len() >= UNRESOLVED_MAX_ENTRIES)
        || ascii_json_len(&writes.to_string()) > UNRESOLVED_MAX_SERIALIZED_BYTES
    {
        return Err(Refusal::Capacity);
    }
    repository::set_unresolved_writes(tx, terminal.id, &writes).await?;
    Ok(())
}

/// The caller holds the terminal row lock and has verified its incarnation.
pub async fn clear_launch_reservation_in(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    terminal: &Terminal,
    key: &str,
) -> Result<bool, Refusal> {
    if launch_prompt_marker(terminal, key) != Some(LaunchPromptMarker::Reserved) {
        return Ok(false);
    }
    Ok(repository::resolve_unresolved_write(tx, terminal.id, key).await?)
}

pub(in crate::write) async fn resolve_ordinary_write(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    terminal_id: Uuid,
    action_key: &str,
) -> Result<bool, Refusal> {
    let Some(row) = repository::get_for_update(tx, terminal_id).await? else {
        return Ok(false);
    };
    if is_launch_latch(&row.unresolved_writes[action_key]) {
        return Err(Refusal::IdempotencyConflict);
    }
    Ok(repository::resolve_unresolved_write(tx, terminal_id, action_key).await?)
}

/// Remove controls that could escape bracketed paste, preserving multiline text.
pub fn sanitize_launch_prompt(text: &mut String) {
    text.retain(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'));
}

/// Hash the exact sanitized input or the exact prompt from an authenticated receipt.
pub fn launch_prompt_digest(text: &str) -> String {
    fingerprint(text)
}

pub(in crate::write) async fn lock_prompt_phase(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    id: Uuid,
) -> Result<Terminal, Refusal> {
    let terminal = repository::get(tx, id)
        .await?
        .ok_or(Refusal::TerminalNotFound(id))?;
    let pinned = tx.execute(
        "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
           || jsonb_build_object('native_spawn_phase', 'prompt', 'native_spawn_prompt_terminal_generation', $5::int)
         WHERE id = $1 AND child_session_id = $2 AND machine_id = $3 AND terminal_id = $4
           AND status = 'running' AND resume_metadata_json ->> 'native_spawn_phase' = 'prompt'
           AND resume_metadata_json -> 'native_spawn_prompt_terminal_generation' = to_jsonb($5::int)",
        &[&terminal.agent_run_id, &terminal.session_id, &terminal.machine_id, &terminal.id,
          &terminal.attempt_generation],
    ).await?;
    if pinned != 1 {
        return Err(Refusal::IdempotencyConflict);
    }
    let locked = repository::get_for_update(tx, id)
        .await?
        .ok_or(Refusal::TerminalNotFound(id))?;
    if locked.state != repository::State::Live
        || locked.attempt_generation != terminal.attempt_generation
        || locked.agent_run_id != terminal.agent_run_id
        || locked.session_id != terminal.session_id
        || locked.machine_id != terminal.machine_id
        || locked.project_id != terminal.project_id
    {
        return Err(Refusal::IdempotencyConflict);
    }
    Ok(locked)
}
