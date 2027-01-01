//! Maintenance of persisted workflow and pipeline execution state.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::executions::{ExecutionStatus, ExecutionStore, PipelineExecution, TxnError, validation};

const STALL_TRANSITION: &str = "Stalled executions can only remain running or transition to failed";
const STALL_MARKER: &str = "A stalled execution can only fail with a nonempty failure_error";

/// Prune expired compact workflow instances older than the supplied cutoff.
///
/// With no cutoff, use the database clock and the 24-hour session revival horizon.
pub async fn prune_stale_compact_workflow_instances(
    pool: &Pool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<u64, DomainError> {
    pool.transaction(None, async |txn| {
        txn.execute(
            "DELETE FROM agent_step_instances wi
             USING sessions s, session_variables sv
             WHERE wi.session_id = s.id
               AND sv.session_id = s.id
               AND s.status = 'expired'
               AND s.source <> 'system'
               AND sv.variables ? 'handoff_source'
               AND s.updated_at < COALESCE($1::timestamptz, NOW() - INTERVAL '24 hours')",
            &[&cutoff],
        )
        .await
    })
    .await
    .map_err(DomainError::internal)
}

/// The owner facts used to decide whether to refresh or fail a stalled execution.
pub struct StalledExecutionOwner {
    session_id: Uuid,
    pub status: Option<String>,
    pub agent_depth: Option<i32>,
    pub active_children: bool,
}

struct StalledUpdate<'a> {
    execution_id: Uuid,
    status: ExecutionStatus,
    observed_status: ExecutionStatus,
    observed_updated_at: DateTime<Utc>,
    outputs_json: Option<&'a str>,
    failure_error: Option<&'a str>,
    owner: Option<&'a StalledExecutionOwner>,
}

impl ExecutionStore {
    /// Read the owner facts that the guarded stall write must still observe.
    pub async fn stalled_execution_owner(
        &self,
        session_id: Uuid,
    ) -> Result<StalledExecutionOwner, DomainError> {
        let client = self.pool.get().await.map_err(DomainError::internal)?;
        let row = client
            .query_one(
                "SELECT s.status, s.agent_depth, EXISTS (
                     SELECT 1 FROM agent_runs
                     WHERE parent_session_id = owner.id AND status IN ('pending', 'running')
                 )
                 FROM (SELECT $1::uuid AS id) owner LEFT JOIN sessions s ON s.id = owner.id",
                &[&session_id],
            )
            .await
            .map_err(DomainError::internal)?;
        Ok(StalledExecutionOwner {
            session_id,
            status: row.try_get(0).map_err(DomainError::internal)?,
            agent_depth: row.try_get(1).map_err(DomainError::internal)?,
            active_children: row.try_get(2).map_err(DomainError::internal)?,
        })
    }

    /// Apply heartbeat's decision only while the observed execution and owner agree.
    pub async fn update_observed_stalled_execution(
        &self,
        execution: &PipelineExecution,
        status: ExecutionStatus,
        outputs_json: Option<&str>,
        failure_error: Option<&str>,
        owner: Option<&StalledExecutionOwner>,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        self.write_stalled_update(StalledUpdate {
            execution_id: execution.id,
            status,
            observed_status: execution.status,
            observed_updated_at: execution.updated_at,
            outputs_json,
            failure_error,
            owner,
        })
        .await
    }

    pub async fn update_stalled_execution_status(
        &self,
        execution_id: Uuid,
        status: ExecutionStatus,
        observed_status: ExecutionStatus,
        observed_updated_at: DateTime<Utc>,
        outputs_json: Option<&str>,
        failure_error: Option<&str>,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        self.write_stalled_update(StalledUpdate {
            execution_id,
            status,
            observed_status,
            observed_updated_at,
            outputs_json,
            failure_error,
            owner: None,
        })
        .await
    }

    async fn write_stalled_update(
        &self,
        update: StalledUpdate<'_>,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        let StalledUpdate {
            execution_id,
            status,
            observed_status,
            observed_updated_at,
            outputs_json,
            failure_error,
            owner,
        } = update;
        let valid_transition = (observed_status == ExecutionStatus::Running
            && matches!(status, ExecutionStatus::Running | ExecutionStatus::Failed))
            || (observed_status == ExecutionStatus::Pending && status == ExecutionStatus::Failed);
        if !valid_transition {
            return Err(validation(STALL_TRANSITION));
        }
        if status == ExecutionStatus::Failed && failure_error.is_none_or(str::is_empty) {
            return Err(validation(STALL_MARKER));
        }
        let status_text = status.as_str();
        let observed_text = observed_status.as_str();
        let completes = status == ExecutionStatus::Failed;
        let clears_mutex = observed_status == ExecutionStatus::Pending;
        let owner_session = owner.map(|owner| owner.session_id);
        let owner_status = owner.and_then(|owner| owner.status.as_deref());
        let owner_depth = owner.and_then(|owner| owner.agent_depth);
        let owner_children = owner.map(|owner| owner.active_children);
        let row = self
            .pool
            .transaction(None, async |txn| {
                // Start the UPDATE snapshot after the execution lock is acquired.
                // The owner can become live while this transaction waits for the lock.
                if owner.is_some()
                    && txn
                        .query_opt(
                            "SELECT id FROM pipeline_executions
                             WHERE id = $1 AND ($2::uuid IS NULL OR project_id = $2)
                               AND status = $3 AND updated_at = $4 AND session_id = $5
                             FOR NO KEY UPDATE",
                            &[
                                &execution_id,
                                &self.project_id,
                                &observed_text,
                                &observed_updated_at,
                                &owner_session,
                            ],
                        )
                        .await?
                        .is_none()
                {
                    return Ok(None);
                }
                let row = txn
                    .query_opt(
                        "UPDATE pipeline_executions
                         SET status = $1,
                             outputs_json = COALESCE($2::text::jsonb, outputs_json),
                             failure_error = CASE WHEN $3::boolean THEN $8::text
                                                  ELSE failure_error END,
                             completed_at = CASE WHEN $3::boolean THEN statement_timestamp()
                                                 ELSE completed_at END,
                             updated_at = statement_timestamp()
                         WHERE id = $4
                           AND ($5::uuid IS NULL OR project_id = $5)
                           AND status = $6
                           AND updated_at = $7
                           AND ($9::uuid IS NULL OR (
                               session_id = $9
                               AND EXISTS (
                                   SELECT 1
                                   FROM (SELECT $9::uuid AS id) owner
                                   LEFT JOIN sessions s ON s.id = owner.id
                                   WHERE s.status IS NOT DISTINCT FROM $10
                                     AND s.agent_depth IS NOT DISTINCT FROM $11
                                     AND EXISTS (
                                         SELECT 1 FROM agent_runs
                                         WHERE parent_session_id = owner.id
                                           AND status IN ('pending', 'running')
                                     ) = $12
                               )
                           ))
                         RETURNING *",
                        &[
                            &status_text,
                            &outputs_json,
                            &completes,
                            &execution_id,
                            &self.project_id,
                            &observed_text,
                            &observed_updated_at,
                            &failure_error,
                            &owner_session,
                            &owner_status,
                            &owner_depth,
                            &owner_children,
                        ],
                    )
                    .await?;
                if row.is_some() && clears_mutex {
                    txn.execute(
                        "DELETE FROM task_dispatch_mutex WHERE run_id = $1",
                        &[&execution_id],
                    )
                    .await?;
                }
                Ok::<_, TxnError>(row)
            })
            .await
            .map_err(|error: TxnError| error.0)?;
        row.as_ref().map(PipelineExecution::from_row).transpose()
    }
}
