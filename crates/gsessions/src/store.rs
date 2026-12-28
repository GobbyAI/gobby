//! Transaction-scoped access to stored Sessions rows.

use gobby_core::postgres_pool::{FromRow, RowError, Transaction, TransactionError};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::model::SessionRow;

/// Every persisted column plus the joined project name, as Python's
/// `SELECT * FROM sessions LEFT JOIN (... project_name ...)` reads them. The join
/// is aliased so that `FOR UPDATE OF s` locks only session rows.
pub(crate) const SELECT_SESSIONS: &str = "SELECT s.id, s.external_id, s.machine_id, s.source,
    s.project_id, s.status, s.transcript_path, s.summary_path, s.summary_markdown,
    s.handoff_markdown, s.summary_source_context_hash, s.summary_generation_mode,
    s.summary_generated_at, s.git_branch, s.parent_session_id, s.transcript_processed,
    s.transcript_processing_failure_count, s.transcript_processing_last_error_code,
    s.transcript_processing_last_error, s.transcript_processing_last_failed_at,
    s.reasoning_effort, s.agent_depth, s.spawned_by_agent_id, s.workflow_name,
    s.agent_run_id, s.context_injected, s.original_prompt, s.usage_input_tokens,
    s.usage_output_tokens, s.usage_cache_creation_tokens, s.usage_cache_read_tokens,
    s.context_window, s.context_used_tokens, s.context_usage_ratio, s.context_usage_source,
    s.context_usage_confidence, s.context_usage_updated_at, s.last_prompt_input_tokens,
    s.last_prompt_uncached_input_tokens, s.last_prompt_cache_read_tokens,
    s.last_prompt_cache_creation_tokens, s.last_completion_output_tokens,
    s.terminal_context, s.seq_num, s.model, s.is_local, s.had_edits, s.chat_mode,
    s.message_count, s.turn_count, s.tool_call_count, s.last_assistant_content,
    s.approved_tools_json, s.session_type, s.sandbox_enabled, s.sandbox_policy_hash,
    s.created_at, s.updated_at, s.last_activity, s.workspace_path, s.workspace_generation,
    s.startup_claim_generation, s.startup_claim_owner, s.startup_claim_state, s.status_line,
    p.name AS project_name
    FROM sessions s LEFT JOIN projects p ON p.id = s.project_id";

impl FromRow for SessionRow {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            id: row.try_get("id")?,
            external_id: row.try_get("external_id")?,
            machine_id: row.try_get("machine_id")?,
            source: row.try_get("source")?,
            project_id: row.try_get("project_id")?,
            status: row.try_get("status")?,
            transcript_path: row.try_get("transcript_path")?,
            summary_path: row.try_get("summary_path")?,
            summary_markdown: row.try_get("summary_markdown")?,
            handoff_markdown: row.try_get("handoff_markdown")?,
            summary_source_context_hash: row.try_get("summary_source_context_hash")?,
            summary_generation_mode: row.try_get("summary_generation_mode")?,
            summary_generated_at: row.try_get("summary_generated_at")?,
            git_branch: row.try_get("git_branch")?,
            parent_session_id: row.try_get("parent_session_id")?,
            transcript_processed: row.try_get("transcript_processed")?,
            transcript_processing_failure_count: row
                .try_get("transcript_processing_failure_count")?,
            transcript_processing_last_error_code: row
                .try_get("transcript_processing_last_error_code")?,
            transcript_processing_last_error: row.try_get("transcript_processing_last_error")?,
            transcript_processing_last_failed_at: row
                .try_get("transcript_processing_last_failed_at")?,
            reasoning_effort: row.try_get("reasoning_effort")?,
            agent_depth: row.try_get("agent_depth")?,
            spawned_by_agent_id: row.try_get("spawned_by_agent_id")?,
            workflow_name: row.try_get("workflow_name")?,
            agent_run_id: row.try_get("agent_run_id")?,
            context_injected: row.try_get("context_injected")?,
            original_prompt: row.try_get("original_prompt")?,
            usage_input_tokens: row.try_get("usage_input_tokens")?,
            usage_output_tokens: row.try_get("usage_output_tokens")?,
            usage_cache_creation_tokens: row.try_get("usage_cache_creation_tokens")?,
            usage_cache_read_tokens: row.try_get("usage_cache_read_tokens")?,
            context_window: row.try_get("context_window")?,
            context_used_tokens: row.try_get("context_used_tokens")?,
            context_usage_ratio: row.try_get("context_usage_ratio")?,
            context_usage_source: row.try_get("context_usage_source")?,
            context_usage_confidence: row.try_get("context_usage_confidence")?,
            context_usage_updated_at: row.try_get("context_usage_updated_at")?,
            last_prompt_input_tokens: row.try_get("last_prompt_input_tokens")?,
            last_prompt_uncached_input_tokens: row.try_get("last_prompt_uncached_input_tokens")?,
            last_prompt_cache_read_tokens: row.try_get("last_prompt_cache_read_tokens")?,
            last_prompt_cache_creation_tokens: row.try_get("last_prompt_cache_creation_tokens")?,
            last_completion_output_tokens: row.try_get("last_completion_output_tokens")?,
            terminal_context: row.try_get("terminal_context")?,
            seq_num: row.try_get("seq_num")?,
            model: row.try_get("model")?,
            is_local: row.try_get("is_local")?,
            had_edits: row.try_get("had_edits")?,
            chat_mode: row.try_get("chat_mode")?,
            message_count: row.try_get("message_count")?,
            turn_count: row.try_get("turn_count")?,
            tool_call_count: row.try_get("tool_call_count")?,
            last_assistant_content: row.try_get("last_assistant_content")?,
            approved_tools_json: row.try_get("approved_tools_json")?,
            session_type: row.try_get("session_type")?,
            sandbox_enabled: row.try_get("sandbox_enabled")?,
            sandbox_policy_hash: row.try_get("sandbox_policy_hash")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            last_activity: row.try_get("last_activity")?,
            workspace_path: row.try_get("workspace_path")?,
            workspace_generation: row.try_get("workspace_generation")?,
            startup_claim_generation: row.try_get("startup_claim_generation")?,
            startup_claim_owner: row.try_get("startup_claim_owner")?,
            startup_claim_state: row.try_get("startup_claim_state")?,
            status_line: row.try_get("status_line")?,
            project_name: row.try_get("project_name")?,
        })
    }
}

pub enum SessionSelector<'a> {
    SessionIds(&'a [Uuid]),
    AgentRunIds(&'a [Uuid]),
}

#[derive(Clone, Copy)]
pub enum RowLock {
    None,
    ForUpdate,
    /// Holds the rows like `ForUpdate`, but admits the foreign key check of an insert that
    /// refers to them. For rows that are not deleted.
    ForNoKeyUpdate,
}

/// Read rows selected by ID or agent run ID in the caller's transaction, oldest first. A
/// locking read holds them until the transaction ends. It takes and returns them in ID order,
/// as the task and handoff writers lock several sessions.
pub async fn session_rows(
    tx: &Transaction<'_>,
    selector: SessionSelector<'_>,
    lock: RowLock,
) -> Result<Vec<SessionRow>, TransactionError> {
    let (column, ids) = match selector {
        SessionSelector::SessionIds(ids) => ("s.id", ids),
        SessionSelector::AgentRunIds(ids) => ("s.agent_run_id", ids),
    };
    let order = match lock {
        RowLock::None => "s.created_at, s.id",
        RowLock::ForUpdate => "s.id FOR UPDATE OF s",
        RowLock::ForNoKeyUpdate => "s.id FOR NO KEY UPDATE OF s",
    };
    let statement = format!("{SELECT_SESSIONS} WHERE {column} = ANY($1) ORDER BY {order}");
    tx.query_as(&statement, &[&ids]).await
}

/// The row with primary key `id`, as Python's `SessionManager.get` reads it.
/// Read the exact session in the caller's transaction.
pub async fn session_row(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    let statement = format!("{SELECT_SESSIONS} WHERE s.id = $1");
    tx.query_opt_as(&statement, &[&id]).await
}
