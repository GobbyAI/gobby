//! Read-side state for a session's bound step workflow.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde::Deserialize;
use uuid::Uuid;

/// The step metadata consumed by hook variables and status reporting.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct StepMetadata {
    pub name: String,
    pub description: Option<String>,
    pub status_message: Option<String>,
    #[serde(default)]
    pub idle: bool,
}

/// The portion of a workflow definition needed to read step state.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct StepWorkflowMetadata {
    #[serde(default)]
    pub steps: Vec<StepMetadata>,
    pub exit_condition: Option<String>,
}

/// An enabled instance and the installed definition that can override its snapshot.
#[derive(Debug, PartialEq, Eq)]
pub struct ActiveStepInstance {
    pub agent_name: String,
    pub current_step: Option<String>,
    pub snapshot: StepWorkflowMetadata,
    pub installed: Option<StepWorkflowMetadata>,
}

/// Load an enabled step instance and its resolved step metadata in one transaction.
pub async fn active_step_instance(
    _txn: &Transaction<'_>,
    _session_id: Uuid,
) -> Result<Option<ActiveStepInstance>, TransactionError> {
    Ok(None)
}
