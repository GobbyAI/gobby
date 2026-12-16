//! Step instance persistence for session activation.

use std::fmt;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_sessions::variables::StepInstanceMutation;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde_json::{Value, json};
use uuid::Uuid;

const DELETE_INSTANCES: &str = "DELETE FROM agent_step_instances WHERE session_id = $1";
const INSTANCE_STATE: &str = "SELECT agent_name, current_step, snapshot_json::text \
    FROM agent_step_instances WHERE session_id = $1";
const INSERT_INSTANCE: &str = "INSERT INTO agent_step_instances (\
    id, session_id, agent_step_workflow_id, agent_name, enabled, current_step, \
    step_entered_at, step_action_count, total_action_count, variables, context_injected, \
    snapshot_json) VALUES ($1, $2, $3, $4, TRUE, $5, NULL, 0, 0, $6, FALSE, $7)";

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
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<StepInstanceState, StepInstanceError> {
    let Some(row) = txn
        .query_opt(INSTANCE_STATE, &[&session_id])
        .await
        .map_err(|_| StepInstanceError::Database)?
    else {
        return Ok(StepInstanceState::Absent);
    };
    let text: &str = row.try_get(2).map_err(|_| StepInstanceError::Database)?;
    let snapshot: Value = serde_json::from_str(text).map_err(|_| StepInstanceError::Json)?;
    if !valid_snapshot(snapshot) {
        return Ok(StepInstanceState::Corrupt);
    }
    Ok(StepInstanceState::Present {
        agent_name: row.try_get(0).map_err(|_| StepInstanceError::Database)?,
        current_step: row.try_get(1).map_err(|_| StepInstanceError::Database)?,
    })
}

fn valid_snapshot(snapshot: Value) -> bool {
    snapshot.is_object()
        && AgentDefinitionBody::validate(
            json!({
                "name": "synthetic-step-snapshot",
                "prompts": {"agent": "Validate the stored step workflow."},
                "workflows": {"rule_selectors": {}},
                "step_workflow": snapshot,
            }),
            InputMode::IgnoreExtras,
        )
        .is_ok()
}

/// The body must be normalized and resolved. The caller holds the session's
/// step instance lock and has observed an absent instance.
pub async fn insert_step_instance(
    txn: &Transaction<'_>,
    session_id: Uuid,
    body: &Value,
    step_workflow_id: Option<Uuid>,
) -> Result<(), StepInstanceError> {
    let snapshot = body
        .get("step_workflow")
        .ok_or(StepInstanceError::MissingSteps)?;
    let current_step = snapshot
        .pointer("/steps/0/name")
        .and_then(Value::as_str)
        .ok_or(StepInstanceError::MissingSteps)?;
    let agent_name = body
        .get("name")
        .and_then(Value::as_str)
        .ok_or(StepInstanceError::Json)?;
    let variables = snapshot
        .get("variables")
        .filter(|value| value.is_object())
        .ok_or(StepInstanceError::Json)?;
    txn.execute(
        INSERT_INSTANCE,
        &[
            &Uuid::new_v4(),
            &session_id,
            &step_workflow_id,
            &agent_name,
            &current_step,
            &variables,
            &snapshot,
        ],
    )
    .await
    .map_err(|_| StepInstanceError::Database)?;
    Ok(())
}

/// Deletes the session's step instance under the session's step instance lock, and
/// reports how many rows went. A transaction that already holds the lock takes it again
/// as a no-op.
pub async fn delete_step_instances(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<u64, TransactionError> {
    txn.acquire_lock(&StepInstanceMutation::new(session_id))
        .await?;
    txn.execute(DELETE_INSTANCES, &[&session_id]).await
}
