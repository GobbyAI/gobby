//! The audit row a step check leaves (`src/gobby/workflows/engine/enforcement_audit.py:40-58`).

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::lifecycle::EnforcementDenial;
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
    let refusal = |denial: &EnforcementDenial| {
        let mcp_key = denial.record.mcp_key.as_deref();
        tool_call(step, tool_name, "block", &denial.reason, mcp_key)
    };
    match outcome {
        StepOutcome::Admit { .. } | StepOutcome::EarlyExit(_) => Vec::new(),
        StepOutcome::Deny(denial) => vec![refusal(denial)],
        StepOutcome::OwnClaim { .. } => vec![tool_call(
            step,
            tool_name,
            "allow",
            "claim_task targets this run's own task",
            Some(CLAIM_TASK),
        )],
        StepOutcome::Handled {
            mcp_key,
            writes,
            end,
        } => writes
            .iter()
            .map(|(name, value)| variable_write(step, mcp_key, name, value))
            .chain(end.as_ref().err().map(refusal))
            .collect(),
    }
}

fn tool_call(
    step: &ActiveStep,
    tool_name: &str,
    result: &'static str,
    reason: &str,
    mcp_key: Option<&str>,
) -> StepAuditRow {
    let mut context = json!({"workflow": step.agent_name, "step": step.rules.name});
    if let Some(key) = mcp_key {
        context["mcp_key"] = key.into();
    }
    StepAuditRow {
        step: step.rules.name.clone(),
        event_type: "tool_call",
        tool_name: Some(mcp_key.unwrap_or(tool_name).to_owned()),
        result,
        reason: reason.to_owned(),
        context,
    }
}

/// The row of a handler's write (`enforcement_audit.py:60-82`). A null value is left out.
fn variable_write(step: &ActiveStep, mcp_key: &str, name: &str, value: &Value) -> StepAuditRow {
    let mut context = json!({
        "workflow": step.agent_name,
        "step": step.rules.name,
        "mcp_key": mcp_key,
        "variable": name,
    });
    if !value.is_null() {
        context["value"] = value.clone();
    }
    StepAuditRow {
        step: step.rules.name.clone(),
        event_type: "set_variable",
        tool_name: None,
        result: "set",
        reason: format!("Set workflow variable '{name}'"),
        context,
    }
}

/// Write the row in the caller's transaction. A session that is gone leaves no row and no error
/// (`src/gobby/storage/workflow_audit.py:109-112`). On any other error the caller refuses the call.
pub async fn write(
    txn: &Transaction<'_>,
    session_id: Uuid,
    row: &StepAuditRow,
) -> Result<(), TransactionError> {
    txn.execute(
        INSERT_ROW,
        &[
            &session_id.to_string(),
            &row.step,
            &row.event_type,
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
const INSERT_ROW: &str = "INSERT INTO workflow_audit_log (session_id, \"timestamp\", step, \
     event_type, tool_name, result, reason, context) \
     SELECT id, clock_timestamp(), $2::text, $3::text, $4::text, $5::text, $6::text, \
     $7::text::jsonb FROM sessions WHERE id = $1::text::uuid FOR KEY SHARE";
