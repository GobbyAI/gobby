//! Step instance persistence for session activation.

use std::fmt;

use gobby_core::postgres_pool::Transaction;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum StepInstanceState {
    Absent,
    Corrupt,
    Present {
        agent_name: String,
        current_step: Option<String>,
    },
}

#[derive(Debug)]
pub enum StepInstanceError {
    Database,
    Json,
    MissingSteps,
}

impl fmt::Display for StepInstanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Database => "step instance query failed",
            Self::Json => "step instance JSON could not be decoded",
            Self::MissingSteps => "agent definition has no steps",
        })
    }
}

impl std::error::Error for StepInstanceError {}

pub async fn step_instance_state(
    _txn: &Transaction<'_>,
    _session_id: Uuid,
) -> Result<StepInstanceState, StepInstanceError> {
    Ok(StepInstanceState::Absent)
}

/// The body must be normalized and resolved. The caller holds the session's
/// step instance lock and has observed an absent instance.
pub async fn insert_step_instance(
    _txn: &Transaction<'_>,
    _session_id: Uuid,
    _body: &Value,
    _step_workflow_id: Option<Uuid>,
) -> Result<(), StepInstanceError> {
    Ok(())
}
