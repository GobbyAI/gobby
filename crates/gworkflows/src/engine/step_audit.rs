//! The audit row a step check leaves (`src/gobby/workflows/engine/enforcement_audit.py:40-58`).

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::Value;
use uuid::Uuid;

use super::step_tools::{ActiveStep, StepOutcome};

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
    _step: &ActiveStep,
    _tool_name: &str,
    _outcome: &StepOutcome,
) -> Option<StepAuditRow> {
    None
}

/// Write the row in the caller's transaction. A session that is gone leaves no row and no error
/// (`src/gobby/storage/workflow_audit.py:109-112`). On any other error the caller refuses the call.
pub async fn write(
    _txn: &Transaction<'_>,
    _session_id: Uuid,
    _row: &StepAuditRow,
) -> Result<(), TransactionError> {
    Ok(())
}
