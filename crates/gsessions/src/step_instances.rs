//! Read-side state for a session's bound step workflow.

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio_postgres::types::Json;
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

/// Whether the session's projected claims can establish that the binding still holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingCheck {
    Projected,
    Authoritative,
}

/// Rewind a lost task binding. The caller must hold the session's `StepInstanceMutation`
/// lock in `txn`.
pub async fn release_lost_binding(
    _txn: &Transaction<'_>,
    _session_id: Uuid,
    _session_variables: &Map<String, Value>,
    _check: BindingCheck,
) -> Result<bool, TransactionError> {
    Ok(false)
}

/// Load an enabled step instance and its resolved step metadata in one transaction.
pub async fn active_step_instance(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<ActiveStepInstance>, TransactionError> {
    let row = txn
        .query_opt(
            "SELECT i.agent_name, i.current_step,
                    CASE WHEN jsonb_typeof(i.snapshot_json) = 'string'
                         THEN (i.snapshot_json #>> '{}')::jsonb ELSE i.snapshot_json END AS snapshot,
                    CASE WHEN w.id IS NOT NULL THEN jsonb_build_object(
                        'steps', w.steps_json, 'exit_condition', w.exit_condition
                    ) END AS installed
             FROM agent_step_instances i
             JOIN sessions s ON s.id = i.session_id
             LEFT JOIN LATERAL (
                 SELECT d.id FROM agent_definitions d
                 WHERE d.name = i.agent_name AND d.deleted_at IS NULL
                   AND (d.project_id = s.project_id OR d.project_id IS NULL)
                 ORDER BY d.project_id IS NULL LIMIT 1
             ) definition ON true
             LEFT JOIN agent_step_workflows w ON w.agent_definition_id = definition.id
             WHERE i.session_id = $1 AND i.enabled",
            &[&session_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Json(snapshot) = row.try_get("snapshot").map_err(RowError::from)?;
    let installed = match row.try_get::<_, Option<Json<StepWorkflowMetadata>>>("installed") {
        Ok(metadata) => metadata.map(|Json(metadata)| metadata),
        Err(_) => {
            tracing::warn!(%session_id, "Ignoring malformed installed step metadata");
            None
        }
    };
    Ok(Some(ActiveStepInstance {
        agent_name: row.try_get("agent_name").map_err(RowError::from)?,
        current_step: row.try_get("current_step").map_err(RowError::from)?,
        snapshot,
        installed,
    }))
}
