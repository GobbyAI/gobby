//! Restart recovery and stall scans over pipeline executions.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use uuid::Uuid;

use super::{
    ExecutionStatus, ExecutionStore, PipelineExecution, StepStatus, TxnError, check_limit, column,
    executions,
};

const RESTART_ERROR: &str = "Daemon restarted before or during pipeline execution";
const RESTART_OUTPUTS: &str =
    r#"{"error": "Daemon restarted before or during pipeline execution"}"#;

impl ExecutionStore {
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
