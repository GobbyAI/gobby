//! The audit row a step check leaves (`src/gobby/workflows/engine/enforcement_audit.py:40-58`).

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::step_tools::{ActiveStep, CLAIM_TASK, StepOutcome};

/// One row of `workflow_audit_log`.
#[derive(Clone, Debug, PartialEq)]
pub struct StepAuditRow {
    pub step: String,
    /// `tool_call`, or `set_variable` for a handler's write.
    pub event_type: &'static str,
    /// The `server:tool` the call names, or else the tool name as the call spells it. A variable
    /// write has none.
    pub tool_name: Option<String>,
    pub result: &'static str,
    pub reason: String,
    pub context: Value,
}

/// The rows an answer leaves, in order: one for each variable a handler wrote, then one for a
/// refusal or for the run's claim of its own task. A counted refusal's reason is read after the
/// denial is counted.
pub fn audit_rows(step: &ActiveStep, tool_name: &str, outcome: &StepOutcome) -> Vec<StepAuditRow> {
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
        StepOutcome::Admit { .. } | StepOutcome::EarlyExit(_) | StepOutcome::Handled { .. } => {
            return Vec::new();
        }
    };
    let mut context = json!({"workflow": step.agent_name, "step": step.rules.name});
    if let Some(key) = mcp_key {
        context["mcp_key"] = key.into();
    }
    vec![StepAuditRow {
        step: step.rules.name.clone(),
        event_type: "tool_call",
        tool_name: Some(mcp_key.unwrap_or(tool_name).to_owned()),
        result,
        reason: reason.to_owned(),
        context,
    }]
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
