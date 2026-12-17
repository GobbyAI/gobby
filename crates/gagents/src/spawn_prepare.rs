//! Durable preparation of a fresh agent spawn before an external launch.

use chrono::{DateTime, Utc};
use gobby_core::{domain_error::DomainError, postgres_pool::Pool};
use gobby_sessions::model::SessionRow;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::spawn_initial_variables::SpawnVariableReasoning;

/// A direct task dispatch lease for this attempt. The holder is unique to the attempt.
pub struct SpawnTaskLease<'a> {
    pub task_id: Uuid,
    pub holder: &'a str,
    pub now: DateTime<Utc>,
}

/// Resolved launch facts. The caller has already checked admission and child depth.
pub struct FreshSpawn<'a> {
    pub child_id: Uuid,
    pub run_id: Uuid,
    pub external_id: Option<&'a str>,
    pub parent_session_id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
    pub provider: &'a str,
    pub agent_name: Option<&'a str>,
    pub spawned_by_agent_id: Option<&'a str>,
    pub workflow_name: Option<&'a str>,
    pub git_branch: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub is_local: bool,
    pub sandbox_enabled: bool,
    pub sandbox_policy_hash: Option<&'a str>,
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub reasoning: SpawnVariableReasoning<'a>,
    pub reasoning_message: Option<&'a str>,
    pub timeout_seconds: Option<f32>,
    pub worktree_id: Option<Uuid>,
    pub clone_id: Option<Uuid>,
    pub claimed_session_id: Option<Uuid>,
    pub task_lease: Option<SpawnTaskLease<'a>>,
    pub initial_variables: &'a Map<String, Value>,
    pub resume_metadata: Option<&'a Map<String, Value>>,
}

pub struct PreparedFreshSpawn {
    pub child: SessionRow,
    pub run_id: Uuid,
}

#[derive(Debug)]
pub enum SpawnPrepareError {
    Child(DomainError),
    RunConflict,
    LeaseConflict,
    Unavailable,
}

/// Return the canonical child and run only after the preparation transaction commits.
pub async fn prepare_fresh_spawn(
    _pool: &Pool,
    _spawn: &FreshSpawn<'_>,
) -> Result<PreparedFreshSpawn, SpawnPrepareError> {
    Err(SpawnPrepareError::Unavailable)
}
