//! Restart recovery and stall scans over pipeline executions.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::mcp::LauncherScope;
use uuid::Uuid;

use super::{
    ExecutionStatus, ExecutionStore, PipelineExecution, StepStatus, TxnError, check_limit, column,
    executions, launch_scope, validation,
};

const RESTART_ERROR: &str = "Daemon restarted before or during pipeline execution";
const RESTART_OUTPUTS: &str =
    r#"{"error": "Daemon restarted before or during pipeline execution"}"#;
const SNAPSHOT_UNUSABLE: &str = "definition_snapshot_unusable";
const SNAPSHOT_UNUSABLE_OUTPUTS: &str = r#"{"error":"definition_snapshot_unusable"}"#;
const LOCAL_RUN: &str = "(
    execution.launch_scope->>'machine_id' = $2::uuid::text
    OR (execution.launch_scope IS NULL AND (
        execution.session_id IS NULL OR EXISTS (
            SELECT 1 FROM sessions owner WHERE owner.id = execution.session_id
              AND owner.project_id = execution.project_id AND owner.machine_id = $2
        )
    ))
)";
const UNDISPATCHED_APPROVAL: &str = "EXISTS (
    SELECT 1 FROM step_executions step WHERE step.execution_id = execution.id
      AND step.status = 'pending' AND step.approved_at IS NOT NULL AND step.approval_token IS NULL
)";
const STALE_RUN: &str = "execution.created_at < $1 AND execution.updated_at < $1
    AND (execution.status = 'running' OR (
        execution.status = 'pending' AND execution.updated_at < $1 - interval '120 seconds'
    ))";

impl ExecutionStore {
    pub(crate) async fn stale_recovery_candidates(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<Uuid>, DomainError> {
        let machine = self
            .machine_id
            .ok_or_else(|| validation("Missing recovery machine"))?;
        let sql = format!(
            "SELECT execution.id FROM pipeline_executions execution
            WHERE {STALE_RUN} AND {LOCAL_RUN} AND NOT {UNDISPATCHED_APPROVAL}
            ORDER BY execution.created_at, execution.id"
        );
        let rows = self.read(&sql, &[&cutoff, &machine]).await?;
        rows.iter().map(|row| column(row, "id")).collect()
    }

    pub(crate) async fn settle_stale_run(
        &self,
        execution: &PipelineExecution,
        cutoff: DateTime<Utc>,
        unusable_snapshot: bool,
    ) -> Result<(), DomainError> {
        let machine = self
            .machine_id
            .ok_or_else(|| validation("Missing recovery machine"))?;
        let (status, outputs, failure) = if unusable_snapshot {
            ("failed", SNAPSHOT_UNUSABLE_OUTPUTS, Some(SNAPSHOT_UNUSABLE))
        } else {
            ("interrupted", RESTART_OUTPUTS, None)
        };
        self.pool
            .transaction(None, async |tx| {
                self.check_run_lease().map_err(TxnError)?;
                // Approval and expiry take step locks before the execution lock.
                tx.query(
                    "SELECT id FROM step_executions WHERE execution_id = $1 ORDER BY id FOR UPDATE",
                    &[&execution.id],
                )
                .await?;
                let sql = format!(
                    "UPDATE pipeline_executions execution
                SET status = $5, outputs_json = $6::text::jsonb,
                    failure_error = $7,
                    completed_at = CASE WHEN $7::text IS NOT NULL THEN clock_timestamp()
                                        ELSE completed_at END,
                    updated_at = clock_timestamp()
                WHERE {STALE_RUN} AND {LOCAL_RUN} AND NOT {UNDISPATCHED_APPROVAL}
                  AND execution.id = $3 AND execution.updated_at = $4"
                );
                if tx
                    .execute(
                        &sql,
                        &[
                            &cutoff,
                            &machine,
                            &execution.id,
                            &execution.updated_at,
                            &status,
                            &outputs,
                            &failure,
                        ],
                    )
                    .await?
                    != 0
                {
                    if !unusable_snapshot {
                        tx.execute(
                            "UPDATE step_executions SET status = 'failed', error = 'Daemon restarted',
                                completed_at = transaction_timestamp()
                                WHERE execution_id = $1 AND status = 'running'",
                            &[&execution.id],
                        ).await?;
                    }
                    tx.execute(
                        "DELETE FROM task_dispatch_mutex WHERE run_id = $1",
                        &[&execution.id],
                    )
                    .await?;
                }
                Ok::<_, TxnError>(())
            })
            .await
            .map_err(|error: TxnError| error.0)
    }

    pub(crate) async fn recovery_completion_candidates(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<Uuid>, DomainError> {
        let machine = self
            .machine_id
            .ok_or_else(|| validation("Missing recovery machine"))?;
        let sql = format!(
            "SELECT execution.id FROM pipeline_executions execution
            WHERE execution.created_at < $1 AND {LOCAL_RUN}
              AND execution.status IN ('interrupted', 'completed', 'failed', 'cancelled')
              AND EXISTS (SELECT 1 FROM completion_subscribers subscriber
                          WHERE subscriber.completion_id = execution.id)
            ORDER BY execution.created_at, execution.id"
        );
        let rows = self.read(&sql, &[&cutoff, &machine]).await?;
        rows.iter().map(|row| column(row, "id")).collect()
    }

    /// Candidates from the previous daemon lifetime. Claiming rechecks these predicates.
    pub(crate) async fn approval_recovery_candidates(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<Uuid>, DomainError> {
        let machine = self
            .machine_id
            .ok_or_else(|| validation("Missing recovery machine"))?;
        let sql = format!(
            "SELECT execution.id FROM pipeline_executions execution
             WHERE execution.created_at < $1 AND execution.updated_at < $1
               AND execution.status IN ('waiting_approval', 'running')
               AND CASE WHEN pg_input_is_valid(execution.launch_scope->>'machine_id', 'uuid')
                    THEN (execution.launch_scope->>'machine_id')::uuid = $2
                    ELSE EXISTS (
                        SELECT 1 FROM sessions owner WHERE owner.id = execution.session_id
                          AND owner.project_id = execution.project_id AND owner.machine_id = $2
                    )
               END
               AND {UNDISPATCHED_APPROVAL}
             ORDER BY execution.created_at, execution.id"
        );
        let rows = self.read(&sql, &[&cutoff, &machine]).await?;
        rows.iter().map(|row| column(row, "id")).collect()
    }

    pub(crate) async fn claim_recovery(
        &self,
        execution: &PipelineExecution,
        cutoff: DateTime<Utc>,
        approval: bool,
    ) -> Result<Option<LauncherScope>, DomainError> {
        let machine = self
            .machine_id
            .ok_or_else(|| validation("Missing recovery machine"))?;
        let id = execution.id;
        let project = execution.project_id;
        self.pool.transaction(None, async |tx| {
            self.check_run_lease().map_err(TxnError)?;
            // Approval decisions lock step before execution. Use the same order here.
            tx.query("SELECT id FROM step_executions WHERE execution_id = $1 ORDER BY id FOR SHARE",
                &[&id]).await?;
            let sql = format!("SELECT id FROM pipeline_executions execution
                 WHERE id = $1 AND project_id = $2 AND created_at < $3 AND updated_at < $3
                   AND updated_at = $4 AND (status = 'running' OR ($5 AND status = 'waiting_approval'))
                   AND ($5 = {UNDISPATCHED_APPROVAL})
                 FOR NO KEY UPDATE");
            if tx.query_opt(&sql, &[&id, &project, &cutoff, &execution.updated_at, &approval])
                .await?.is_none() {
                return Ok(None);
            }
            let launcher = launch_scope::read_verified(tx, id, project, machine, true)
                .await?.launcher();
            self.check_run_lease().map_err(TxnError)?;
            tx.execute(
                "UPDATE pipeline_executions SET status = 'running', updated_at = clock_timestamp()
                 WHERE id = $1",
                &[&id],
            ).await?;
            Ok::<_, TxnError>(Some(launcher))
        }).await.map_err(|error: TxnError| error.0)
    }

    /// Projects holding recoverable executions; deliberately ignores the store scope.
    pub async fn list_recovery_project_ids(
        &self,
        limit: i64,
        after_project_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, DomainError> {
        check_limit(limit)?;
        let rows = self
            .read(
                "SELECT DISTINCT project_id
                 FROM pipeline_executions
                 WHERE status IN ('pending', 'running', 'interrupted')
                   AND ($1::uuid IS NULL OR project_id > $1)
                 ORDER BY project_id
                 LIMIT $2",
                &[&after_project_id, &limit],
            )
            .await?;
        rows.iter().map(|row| column(row, "project_id")).collect()
    }

    pub async fn interrupt_stale_running_executions(
        &self,
        exclude_ids: &[Uuid],
        pending_stall_threshold_seconds: i64,
        created_before: Option<DateTime<Utc>>,
    ) -> Result<u64, DomainError> {
        self.mark_stale_running_executions(
            exclude_ids,
            ExecutionStatus::Interrupted,
            pending_stall_threshold_seconds,
            created_before,
        )
        .await
    }

    pub async fn fail_stale_running_executions(
        &self,
        exclude_ids: &[Uuid],
        pending_stall_threshold_seconds: i64,
    ) -> Result<u64, DomainError> {
        self.mark_stale_running_executions(
            exclude_ids,
            ExecutionStatus::Failed,
            pending_stall_threshold_seconds,
            None,
        )
        .await
    }

    pub async fn get_stalled_executions(
        &self,
        stall_threshold_seconds: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        self.stalled_executions(stall_threshold_seconds, None).await
    }

    /// Scan using the periodic attempt's UTC anchor for every execution.
    pub async fn get_stalled_executions_at(
        &self,
        stall_threshold_seconds: i64,
        at: DateTime<Utc>,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        self.stalled_executions(stall_threshold_seconds, Some(at))
            .await
    }

    async fn stalled_executions(
        &self,
        stall_threshold_seconds: i64,
        at: Option<DateTime<Utc>>,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        let rows = self
            .read(
                "SELECT * FROM pipeline_executions
                 WHERE status IN ('pending', 'running')
                   AND ($1::uuid IS NULL OR project_id = $1)
                   AND updated_at < COALESCE($3::timestamptz, statement_timestamp())
                       - make_interval(secs => $2::bigint)
                 ORDER BY updated_at ASC",
                &[&self.project_id, &stall_threshold_seconds, &at],
            )
            .await?;
        executions(&rows)
    }

    /// Move running and stale pending executions to `status`, failing the running
    /// steps of running executions and releasing the recovered runs' dispatch mutexes.
    /// Never sets `completed_at`.
    async fn mark_stale_running_executions(
        &self,
        exclude_ids: &[Uuid],
        status: ExecutionStatus,
        pending_stall_threshold_seconds: i64,
        created_before: Option<DateTime<Utc>>,
    ) -> Result<u64, DomainError> {
        let status_text = status.as_str();
        let step_failed = StepStatus::Failed.as_str();
        let step_running = StepStatus::Running.as_str();
        let running = ExecutionStatus::Running.as_str();
        let pending = ExecutionStatus::Pending.as_str();
        let marker = (status == ExecutionStatus::Failed).then_some(RESTART_ERROR);
        self.pool
            .transaction(None, async |txn| {
                txn.execute(
                    "UPDATE step_executions
                     SET status = $1, error = 'Daemon restarted',
                         completed_at = transaction_timestamp()
                     WHERE status = $2
                       AND execution_id IN (
                           SELECT id FROM pipeline_executions
                           WHERE status = $3
                             AND ($4::uuid IS NULL OR project_id = $4)
                             AND ($5::timestamptz IS NULL OR created_at < $5)
                       )
                       AND execution_id <> ALL($6::uuid[])",
                    &[
                        &step_failed,
                        &step_running,
                        &running,
                        &self.project_id,
                        &created_before,
                        &exclude_ids,
                    ],
                )
                .await?;
                let rows = txn
                    .query(
                        "UPDATE pipeline_executions
                         SET status = $1, outputs_json = $2::text::jsonb,
                             failure_error = $9::text,
                             updated_at = transaction_timestamp()
                         WHERE (
                             status = $3
                             OR (status = $4 AND updated_at < transaction_timestamp()
                                 - make_interval(secs => $5::bigint))
                         )
                           AND ($6::uuid IS NULL OR project_id = $6)
                           AND ($7::timestamptz IS NULL OR created_at < $7)
                           AND id <> ALL($8::uuid[])
                         RETURNING id",
                        &[
                            &status_text,
                            &RESTART_OUTPUTS,
                            &running,
                            &pending,
                            &pending_stall_threshold_seconds,
                            &self.project_id,
                            &created_before,
                            &exclude_ids,
                            &marker,
                        ],
                    )
                    .await?;
                let recovered = rows
                    .iter()
                    .map(|row| column::<Uuid>(row, "id"))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(TxnError)?;
                if !recovered.is_empty() {
                    txn.execute(
                        "DELETE FROM task_dispatch_mutex WHERE run_id = ANY($1::uuid[])",
                        &[&recovered],
                    )
                    .await?;
                }
                Ok::<_, TxnError>(recovered.len() as u64)
            })
            .await
            .map_err(|error: TxnError| error.0)
    }
}
