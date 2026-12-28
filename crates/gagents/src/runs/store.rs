//! Hub implementation of the agent-run read ports.

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use tokio_postgres::{Row, types::FromSql};
use uuid::Uuid;

use crate::run_reads::RunSummary;
use crate::run_store::{RunCandidateRead, RunCandidates};

use super::{AgentRunRow, RunReadError, RunRowRead, RunStatus, TerminalAction};

/// Record `pid` and `terminal_id` on an unfinished run in the caller's transaction, as
/// `update_runtime` does in `src/gobby/storage/agents/_runtime.py`. Returns `true` if the run
/// row changed.
pub async fn record_runtime_in(
    tx: &Transaction<'_>,
    run_id: Uuid,
    pid: i32,
    terminal_id: Uuid,
) -> Result<bool, TransactionError> {
    Ok(tx
        .execute(
            "UPDATE agent_runs SET pid = $2, terminal_id = $3, updated_at = now()
             WHERE id = $1 AND status IN ('queued', 'pending', 'running')",
            &[&run_id, &pid, &terminal_id],
        )
        .await?
        == 1)
}

/// Reads run rows through the caller's transaction.
pub struct HubRuns;

/// The pending or running children a session can still cancel, with their machine owners.
pub async fn active_children(
    tx: &Transaction<'_>,
    parent: Uuid,
) -> Result<Vec<(Uuid, Uuid)>, TransactionError> {
    let rows = tx
        .query(
            "SELECT id, machine_id FROM agent_runs
             WHERE parent_session_id = $1 AND status IN ('pending', 'running')
             ORDER BY created_at, id",
            &[&parent],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("id").map_err(RowError::from)?,
                row.try_get("machine_id").map_err(RowError::from)?,
            ))
        })
        .collect()
}

impl RunRowRead for HubRuns {
    fn run_row<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>> {
        Box::pin(async move {
            let row = tx
                .query_opt(
                    "SELECT id, parent_session_id, machine_id, provider, prompt, status,
                            created_at, updated_at, child_session_id, claimed_session_id,
                            workflow_name, agent_name, model, requested_reasoning_effort,
                            effective_reasoning_effort, reasoning_required, reasoning_status,
                            reasoning_message, result, error, tool_calls_count, turns_used,
                            started_at, completed_at, sdk_session_id, continuation_prompt,
                            task_id, pid, terminal_id, worktree_id, clone_id,
                            timeout_seconds::text::float8 AS timeout_seconds, terminal_reason,
                            resume_metadata_json, capture_id, capture_revision,
                            pending_terminal_action, pending_terminal_reason, termination_requested_at
                     FROM agent_runs WHERE id = $1",
                    &[&run_id],
                )
                .await?;
            row.as_ref().map(run_row).transpose()
        })
    }
}

impl RunCandidateRead for HubRuns {
    fn run_candidates<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        selector: &'a RunCandidates,
    ) -> BoxFut<'a, Result<Vec<RunSummary>, RunReadError>> {
        Box::pin(async move {
            let status = selector.status.map(RunStatus::as_str);
            let after_time = selector.after.map(|cursor| cursor.created_at);
            let after_id = selector.after.map(|cursor| cursor.id);
            let limit = i64::try_from(selector.batch.get()).unwrap_or(i64::MAX);
            let rows = tx
                .query(
                    "SELECT id, parent_session_id, child_session_id, status, created_at
                     FROM agent_runs
                     WHERE ($1::text IS NULL OR status = $1)
                       AND ($2::timestamptz IS NULL OR (created_at, id) < ($2, $3::uuid))
                       AND ($5::uuid IS NULL OR EXISTS (
                           SELECT 1 FROM sessions parent
                           WHERE parent.id = agent_runs.parent_session_id
                             AND parent.project_id = $5))
                     ORDER BY created_at DESC, id DESC LIMIT $4",
                    &[&status, &after_time, &after_id, &limit, &selector.project],
                )
                .await?;
            rows.iter().map(run_summary).collect()
        })
    }
}

fn run_row(row: &Row) -> Result<AgentRunRow, RunReadError> {
    let action = column::<Option<&str>>(row, "pending_terminal_action")?
        .map(|text| {
            TerminalAction::parse(text).ok_or(RunReadError::Decode {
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
        status: run_status(row)?,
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
        tool_calls_count: i64::from(
            column::<Option<i32>>(row, "tool_calls_count")?.unwrap_or_default(),
        ),
        turns_used: i64::from(column::<Option<i32>>(row, "turns_used")?.unwrap_or_default()),
        started_at: column(row, "started_at")?,
        completed_at: column(row, "completed_at")?,
        sdk_session_id: column(row, "sdk_session_id")?,
        continuation_prompt: column(row, "continuation_prompt")?,
        task_id: column(row, "task_id")?,
        pid: column::<Option<i32>>(row, "pid")?.map(i64::from),
        terminal_id: column::<Option<Uuid>>(row, "terminal_id")?.map(|id| id.to_string()),
        worktree_id: column(row, "worktree_id")?,
        clone_id: column(row, "clone_id")?,
        timeout_seconds: column(row, "timeout_seconds")?,
        terminal_reason: column(row, "terminal_reason")?,
        resume_metadata_json: column(row, "resume_metadata_json")?,
        capture_id: column(row, "capture_id")?,
        capture_revision: column(row, "capture_revision")?,
        pending_terminal_action: action,
        pending_terminal_reason: column(row, "pending_terminal_reason")?,
        termination_requested_at: column(row, "termination_requested_at")?,
    })
}

fn run_summary(row: &Row) -> Result<RunSummary, RunReadError> {
    Ok(RunSummary {
        id: column(row, "id")?,
        parent_session_id: column(row, "parent_session_id")?,
        child_session_id: column(row, "child_session_id")?,
        status: run_status(row)?,
        created_at: column(row, "created_at")?,
    })
}

fn run_status(row: &Row) -> Result<RunStatus, RunReadError> {
    RunStatus::parse(column(row, "status")?).ok_or(RunReadError::Decode { column: "status" })
}

fn column<'a, T: FromSql<'a>>(row: &'a Row, column: &'static str) -> Result<T, RunReadError> {
    row.try_get(column)
        .map_err(|_| RunReadError::Decode { column })
}
