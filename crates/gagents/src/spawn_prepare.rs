//! Durable preparation of a fresh agent spawn before an external launch.

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::{
    checkout_admission::{self, Error as CheckoutError, Kind as CheckoutKind},
    domain_error::DomainError,
    postgres_pool::{Pool, Transaction, TransactionError},
    session_variables::SessionVariableMutation,
};
use gobby_sessions::{
    fresh_child::{FreshChild, create_fresh_child_in},
    model::SessionRow,
};
use gobby_tasks::write::{
    WriteError,
    dispatch_mutex::{DispatchLease, acquire_dispatch_lease_in},
};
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
    pub owns_workspace: bool,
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
    LeaseWrite(WriteError),
    Checkout(CheckoutError),
    Transaction(TransactionError),
}

impl std::fmt::Display for SpawnPrepareError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Child(_) => "could not prepare the child session",
            Self::RunConflict => "agent run conflicts with existing state",
            Self::LeaseConflict => "task dispatch is already in progress",
            Self::LeaseWrite(_) => "could not reserve the task dispatch lease",
            Self::Checkout(error) => return std::fmt::Display::fmt(error, formatter),
            Self::Transaction(_) => "could not prepare the agent run transaction",
        })
    }
}

impl std::error::Error for SpawnPrepareError {}

impl From<TransactionError> for SpawnPrepareError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

const SPAWN_LEASE_RUN_ID: &str = "spawn_lease_run_id";
pub(crate) const DISPATCH_LEASE_TTL: TimeDelta = TimeDelta::seconds(600);

/// On success the new child, pending run and optional direct lease have committed together.
/// Prepare only admitted launch facts. The caller is responsible for any external launch.
pub async fn prepare_fresh_spawn(
    pool: &Pool,
    spawn: &FreshSpawn<'_>,
) -> Result<PreparedFreshSpawn, SpawnPrepareError> {
    pool.transaction(None, async |tx| prepare_fresh_spawn_in(tx, spawn).await)
        .await
}

/// Compose preparation with the caller's fenced admission transaction.
pub async fn prepare_fresh_spawn_in(
    tx: &Transaction<'_>,
    spawn: &FreshSpawn<'_>,
) -> Result<PreparedFreshSpawn, SpawnPrepareError> {
    admit_workspace(tx, spawn).await?;
    let observed_effort = [
        spawn.reasoning.effective_effort,
        spawn.reasoning.requested_effort,
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|effort| !effort.is_empty());

    {
        // The new child and run refer to each other. The run's child FK can be checked on insert.
        tx.execute("SET CONSTRAINTS sessions_agent_run_id_fkey DEFERRED", &[])
            .await?;
        let child = create_fresh_child_in(
            tx,
            &FreshChild {
                id: spawn.child_id,
                external_id: spawn.external_id,
                machine_id: spawn.machine_id,
                source: spawn.provider,
                project_id: spawn.project_id,
                parent_session_id: spawn.parent_session_id,
                agent_run_id: Some(spawn.run_id),
                git_branch: spawn.git_branch,
                spawned_by_agent_id: spawn.spawned_by_agent_id,
                workflow_name: spawn.workflow_name,
                is_local: spawn.is_local,
                sandbox_enabled: Some(spawn.sandbox_enabled),
                sandbox_policy_hash: spawn.sandbox_policy_hash,
                workspace_path: spawn.workspace_path,
                reasoning_effort: observed_effort,
            },
        )
        .await
        .map_err(SpawnPrepareError::Child)?;
        child
            .seed_variables(spawn.initial_variables)
            .await
            .map_err(SpawnPrepareError::Child)?;
        let child = child.into_row();
        insert_pending_run(tx, spawn).await?;
        Ok(PreparedFreshSpawn {
            child,
            run_id: spawn.run_id,
        })
    }
}

/// Append a new run to a session that was admitted for resume in this transaction.
pub async fn prepare_resume_spawn_in(
    tx: &Transaction<'_>,
    spawn: &FreshSpawn<'_>,
    prior_run: Option<Uuid>,
) -> Result<(), SpawnPrepareError> {
    admit_workspace(tx, spawn).await?;
    let target = spawn.child_id;
    tx.acquire_lock(&SessionVariableMutation { session_id: target })
        .await?;
    tx.execute("SET CONSTRAINTS sessions_agent_run_id_fkey DEFERRED", &[])
        .await?;
    let attached = tx
        .execute(
            "UPDATE sessions SET agent_run_id = $2, updated_at = now(),
                workspace_generation = workspace_generation + CASE
                    WHEN $6::text IS NOT NULL AND workspace_path IS DISTINCT FROM $6 THEN 1
                    ELSE 0 END,
                workspace_path = COALESCE($6, workspace_path)
         WHERE id = $1 AND project_id = $3 AND machine_id = $4
           AND agent_run_id IS NOT DISTINCT FROM $5
           AND status IN ('expired', 'idle', 'paused', 'waiting')",
            &[
                &target,
                &spawn.run_id,
                &spawn.project_id,
                &spawn.machine_id,
                &prior_run,
                &spawn.workspace_path,
            ],
        )
        .await?;
    if attached != 1 {
        return Err(SpawnPrepareError::RunConflict);
    }
    let variables = Value::Object(spawn.initial_variables.clone());
    tx.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)
         ON CONFLICT (session_id) DO UPDATE SET
         variables = COALESCE(session_variables.variables, '{}'::jsonb) || EXCLUDED.variables,
         updated_at = now()",
        &[&target, &variables],
    )
    .await?;
    insert_pending_run(tx, spawn).await
}

async fn admit_workspace(
    tx: &Transaction<'_>,
    spawn: &FreshSpawn<'_>,
) -> Result<(), SpawnPrepareError> {
    let Some(path) = spawn.workspace_path.filter(|_| spawn.owns_workspace) else {
        return Ok(());
    };
    let selected = spawn
        .worktree_id
        .map(|id| (CheckoutKind::Worktree, id))
        .or_else(|| spawn.clone_id.map(|id| (CheckoutKind::Clone, id)));
    let admitted = checkout_admission::admit_path(tx, spawn.machine_id, spawn.project_id, path)
        .await
        .map_err(SpawnPrepareError::Checkout)?;
    if selected.is_some() && selected != admitted {
        return Err(SpawnPrepareError::Checkout(CheckoutError::Stale));
    }
    Ok(())
}

async fn insert_pending_run(
    tx: &Transaction<'_>,
    spawn: &FreshSpawn<'_>,
) -> Result<(), SpawnPrepareError> {
    let task_id = spawn.task_lease.as_ref().map(|lease| lease.task_id);
    let mut metadata = spawn.resume_metadata.cloned();
    if task_id.is_some() {
        metadata.get_or_insert_with(Map::new).insert(
            SPAWN_LEASE_RUN_ID.to_owned(),
            Value::String(spawn.run_id.to_string()),
        );
    } else if let Some(metadata) = &mut metadata {
        metadata.remove(SPAWN_LEASE_RUN_ID);
    }
    let metadata = metadata.map(Value::Object);
    {
        let inserted = tx
            .execute(
                "INSERT INTO agent_runs (
                 id, machine_id, parent_session_id, child_session_id, claimed_session_id,
                 workflow_name, agent_name, provider, model, is_local,
                 requested_reasoning_effort, effective_reasoning_effort, reasoning_required,
                 reasoning_status, reasoning_message, status, prompt, task_id, timeout_seconds,
                 resume_metadata_json, worktree_id, clone_id
             ) VALUES (
                 $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                 'pending', $16, $17, $18, $19, $20, $21
             ) ON CONFLICT (id) DO NOTHING",
                &[
                    &spawn.run_id,
                    &spawn.machine_id,
                    &spawn.parent_session_id,
                    &spawn.child_id,
                    &spawn.claimed_session_id,
                    &spawn.workflow_name,
                    &spawn.agent_name,
                    &spawn.provider,
                    &spawn.model,
                    &spawn.is_local,
                    &spawn.reasoning.requested_effort,
                    &spawn.reasoning.effective_effort,
                    &spawn.reasoning.required,
                    &spawn.reasoning.status,
                    &spawn.reasoning_message,
                    &spawn.prompt,
                    &task_id,
                    &spawn.timeout_seconds,
                    &metadata,
                    &spawn.worktree_id,
                    &spawn.clone_id,
                ],
            )
            .await?;
        if inserted == 0 {
            return Err(SpawnPrepareError::RunConflict);
        }
        if let Some(lease) = &spawn.task_lease {
            acquire_dispatch_lease_in(
                tx,
                &DispatchLease {
                    task_id: lease.task_id,
                    holder: lease.holder,
                    action_kind: "spawn_agent",
                    run_id: spawn.run_id,
                    now: lease.now,
                    ttl: DISPATCH_LEASE_TTL,
                },
            )
            .await
            .map_err(SpawnPrepareError::LeaseWrite)?
            .map_err(|_| SpawnPrepareError::LeaseConflict)?;
        }
        Ok(())
    }
}
