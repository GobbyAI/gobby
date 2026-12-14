//! The hub's run row read.

use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use tokio_postgres::Row;
use tokio_postgres::types::FromSql;
use uuid::Uuid;

use super::{AgentRunRow, RunReadError, RunRowRead};
use crate::retry::pending_action;
use crate::termination::status_from_stored;

/// Every stored column, cast to the row's types. NULL counters read as zero, as Python's
/// model defaults them.
const RUN_ROW: &str = "SELECT id, parent_session_id, machine_id, provider, prompt, status,
        created_at, updated_at, child_session_id, claimed_session_id, workflow_name,
        agent_name, model, requested_reasoning_effort, effective_reasoning_effort,
        reasoning_required, reasoning_status, reasoning_message, result, error,
        COALESCE(tool_calls_count, 0)::bigint AS tool_calls_count,
        COALESCE(turns_used, 0)::bigint AS turns_used, started_at, completed_at,
        sdk_session_id, continuation_prompt, task_id, pid::bigint AS pid,
        terminal_id::text AS terminal_id, worktree_id, clone_id,
        timeout_seconds::float8 AS timeout_seconds, terminal_reason, resume_metadata_json,
        capture_id, capture_revision, pending_terminal_action, pending_terminal_reason,
        termination_requested_at
    FROM agent_runs WHERE id = $1";

/// Reads one `agent_runs` row from its stored columns, in the caller's transaction.
///
/// `child_status`, `wait_kind`, `blocked_on_parent` and `last_progress_at` are always
/// `None` from this reader, and `tool_calls_count` and `turns_used` are the stored counts
/// with no live session overlay. A caller that needs a run's liveness takes a separate
/// derived read.
#[derive(Debug, Clone, Copy, Default)]
pub struct HubRunRows;

impl RunRowRead for HubRunRows {
    fn run_row<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>> {
        Box::pin(async move {
            tx.query_opt(RUN_ROW, &[&run_id])
                .await?
                .as_ref()
                .map(stored_row)
                .transpose()
        })
    }
}

fn stored_row(row: &Row) -> Result<AgentRunRow, RunReadError> {
    let pending_terminal_action = column::<Option<&str>>(row, "pending_terminal_action")?
        .map(|text| {
            pending_action(text).ok_or(RunReadError::Decode {
                column: "pending_terminal_action",
            })
        })
        .transpose()?;
    Ok(AgentRunRow {
        id: column(row, "id")?,
        parent_session_id: column(row, "parent_session_id")?,
        machine_id: column(row, "machine_id")?,
        provider: column(row, "provider")?,
        prompt: column(row, "prompt")?,
        status: status_from_stored(column(row, "status")?)?,
        created_at: column(row, "created_at")?,
        updated_at: column(row, "updated_at")?,
        child_session_id: column(row, "child_session_id")?,
        claimed_session_id: column(row, "claimed_session_id")?,
        workflow_name: column(row, "workflow_name")?,
        agent_name: column(row, "agent_name")?,
        model: column(row, "model")?,
        requested_reasoning_effort: column(row, "requested_reasoning_effort")?,
        effective_reasoning_effort: column(row, "effective_reasoning_effort")?,
        reasoning_required: column(row, "reasoning_required")?,
        reasoning_status: column(row, "reasoning_status")?,
        reasoning_message: column(row, "reasoning_message")?,
        result: column(row, "result")?,
        error: column(row, "error")?,
        tool_calls_count: column(row, "tool_calls_count")?,
        turns_used: column(row, "turns_used")?,
        started_at: column(row, "started_at")?,
        completed_at: column(row, "completed_at")?,
        sdk_session_id: column(row, "sdk_session_id")?,
        continuation_prompt: column(row, "continuation_prompt")?,
        task_id: column(row, "task_id")?,
        pid: column(row, "pid")?,
        terminal_id: column(row, "terminal_id")?,
        worktree_id: column(row, "worktree_id")?,
        clone_id: column(row, "clone_id")?,
        timeout_seconds: column(row, "timeout_seconds")?,
        terminal_reason: column(row, "terminal_reason")?,
        resume_metadata_json: column(row, "resume_metadata_json")?,
        capture_id: column(row, "capture_id")?,
        capture_revision: column(row, "capture_revision")?,
        pending_terminal_action,
        pending_terminal_reason: column(row, "pending_terminal_reason")?,
        termination_requested_at: column(row, "termination_requested_at")?,
        child_status: None,
        wait_kind: None,
        blocked_on_parent: None,
        last_progress_at: None,
    })
}

/// One column in the row's type; a value that does not decode names only its column.
fn column<'r, T: FromSql<'r>>(row: &'r Row, name: &'static str) -> Result<T, RunReadError> {
    row.try_get(name)
        .map_err(|_| RunReadError::Decode { column: name })
}
