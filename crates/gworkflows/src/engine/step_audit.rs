//! The audit row a step check leaves (`src/gobby/workflows/engine/enforcement_audit.py:40-58`).

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::step_tools::{ActiveStep, CLAIM_TASK, StepOutcome};

/// One `tool_call` row of `workflow_audit_log`.
#[derive(Clone, Debug, PartialEq)]
pub struct StepAuditRow {
    pub step: String,
    /// The `server:tool` the call names, or else the tool name as the call spells it.
    pub tool_name: String,
    pub result: &'static str,
    pub reason: String,
    pub context: Value,
}

/// The row of a refusal, whose reason is read after the denial is counted, or of the run's claim
/// of its own task. No other answer is recorded.
pub fn audit_row(
    step: &ActiveStep,
    tool_name: &str,
    outcome: &StepOutcome,
) -> Option<StepAuditRow> {
    let (result, reason, mcp_key) = match outcome {
        StepOutcome::Deny(denial) => (
            "block",
            denial.reason.as_str(),
            denial.record.mcp_key.as_deref(),
        ),
        StepOutcome::OwnClaim { .. } => (
            "allow",
            "claim_task targets this run's own task",
            Some(CLAIM_TASK),
        ),
        StepOutcome::Admit { .. } | StepOutcome::EarlyExit(_) => return None,
    };
    let mut context = json!({"workflow": step.agent_name, "step": step.rules.name});
    if let Some(key) = mcp_key {
        context["mcp_key"] = key.into();
    }
    Some(StepAuditRow {
        step: step.rules.name.clone(),
        tool_name: mcp_key.unwrap_or(tool_name).to_owned(),
        result,
        reason: reason.to_owned(),
        context,
    })
}

/// Write the row in the caller's transaction. A session that is gone leaves no row and no error
/// (`src/gobby/storage/workflow_audit.py:109-112`). On any other error the caller refuses the call.
pub async fn write(
    txn: &Transaction<'_>,
    session_id: Uuid,
    row: &StepAuditRow,
) -> Result<(), TransactionError> {
    txn.execute(
        INSERT_TOOL_CALL,
        &[
            &session_id.to_string(),
            &row.step,
            &row.tool_name,
            &row.result,
            &row.reason,
            &row.context.to_string(),
        ],
    )
    .await
    .map(drop)
}

/// The lock keeps the session until the row that names it is stored.
const INSERT_TOOL_CALL: &str = "INSERT INTO workflow_audit_log (session_id, \"timestamp\", step, \
     event_type, tool_name, result, reason, context) \
     SELECT id, clock_timestamp(), $2::text, 'tool_call', $3::text, $4::text, $5::text, \
     $6::text::jsonb FROM sessions WHERE id = $1::text::uuid FOR KEY SHARE";
