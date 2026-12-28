//! Pipeline execution rows and storage operations.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::{CANONICAL, Json};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::{FenceCapture, Pool, RowError, Transaction, TransactionError};
use gobby_runtime::{json as python_json, pystr};
use serde_json::Value;
use tokio::time::Instant;
use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, ToSql};
use uuid::Uuid;

use crate::runs::LaunchLink;

mod history;
pub(crate) mod launch_scope;
mod recovery;
mod search;
mod steps;
mod subscribers;

pub use history::{HistoryBlocker, HistoryStatus, HistorySummary};
pub use steps::{StepExecution, StepUpdate};
pub use subscribers::CompletionSubscriberStore;

/// Status of a pipeline execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionStatus {
    Pending,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl ExecutionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub(crate) fn from_stored(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "waiting_approval" => Self::WaitingApproval,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            _ => return None,
        })
    }

    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Status of one step execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepStatus {
    Pending,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Skipped,
    Cancelled,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One execution row. `Debug` shows whether the inputs, outputs, resume token,
/// continuation prompt, `definition_json`, `review_json` and `failure_error` are present, never
/// their values.
#[derive(Clone, PartialEq)]
pub struct PipelineExecution {
    pub id: Uuid,
    pub pipeline_name: String,
    pub project_id: Uuid,
    pub status: ExecutionStatus,
    pub inputs_json: Option<Value>,
    pub outputs_json: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub resume_token: Option<String>,
    pub session_id: Option<Uuid>,
    pub parent_execution_id: Option<Uuid>,
    pub continuation_prompt: Option<String>,
    pub definition_json: Option<Value>,
    pub review_json: Option<Value>,
    /// The failure text a native writer stored when it marked the run failed. Python rows
    /// leave it NULL.
    pub failure_error: Option<String>,
}

impl std::fmt::Debug for PipelineExecution {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn present<T>(value: &Option<T>) -> &'static str {
            if value.is_some() {
                "<redacted>"
            } else {
                "None"
            }
        }
        formatter
            .debug_struct("PipelineExecution")
            .field("id", &self.id)
            .field("pipeline_name", &self.pipeline_name)
            .field("project_id", &self.project_id)
            .field("status", &self.status)
            .field(
                "inputs_json",
                &format_args!("{}", present(&self.inputs_json)),
            )
            .field(
                "outputs_json",
                &format_args!("{}", present(&self.outputs_json)),
            )
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("completed_at", &self.completed_at)
            .field(
                "resume_token",
                &format_args!("{}", present(&self.resume_token)),
            )
            .field("session_id", &self.session_id)
            .field("parent_execution_id", &self.parent_execution_id)
            .field(
                "continuation_prompt",
                &format_args!("{}", present(&self.continuation_prompt)),
            )
            .field(
                "definition_json",
                &format_args!("{}", present(&self.definition_json)),
            )
            .field(
                "review_json",
                &format_args!("{}", present(&self.review_json)),
            )
            .field(
                "failure_error",
                &format_args!("{}", present(&self.failure_error)),
            )
            .finish()
    }
}

impl PipelineExecution {
    fn from_row(row: &Row) -> Result<Self, DomainError> {
        let status: &str = column(row, "status")?;
        let status = ExecutionStatus::from_stored(status).ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Internal,
                "Invalid stored pipeline execution status",
            )
        })?;
        Ok(Self {
            id: column(row, "id")?,
            pipeline_name: column(row, "pipeline_name")?,
            project_id: column(row, "project_id")?,
            status,
            inputs_json: column(row, "inputs_json")?,
            outputs_json: column(row, "outputs_json")?,
            created_at: column(row, "created_at")?,
            updated_at: column(row, "updated_at")?,
            completed_at: column(row, "completed_at")?,
            resume_token: column(row, "resume_token")?,
            session_id: column(row, "session_id")?,
            parent_execution_id: column(row, "parent_execution_id")?,
            continuation_prompt: column(row, "continuation_prompt")?,
            definition_json: column(row, "definition_json")?,
            review_json: column(row, "review_json")?,
            failure_error: column(row, "failure_error")?,
        })
    }
}

/// Input for [`ExecutionStore::create_execution`]; JSON fields carry JSON text.
#[derive(Debug, Clone, Default)]
pub struct CreateExecution {
    pub pipeline_name: String,
    pub inputs_json: Option<String>,
    pub session_id: Option<Uuid>,
    pub parent_execution_id: Option<Uuid>,
    pub continuation_prompt: Option<String>,
    pub definition_json: Option<String>,
    /// Per-execution project override of the store scope.
    pub project_id: Option<Uuid>,
}

/// Filters shared by list, count, metrics and status summary.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecutionFilter<'a> {
    pub pipeline_name: Option<&'a str>,
    pub session_id: Option<Uuid>,
    pub parent_execution_id: Option<Uuid>,
}

/// Text search across pipeline names and, optionally, step errors and outputs.
#[derive(Debug, Clone, Copy)]
pub struct ExecutionSearch<'a> {
    pub query: &'a str,
    pub search_errors: bool,
    pub search_outputs: bool,
    pub status: Option<ExecutionStatus>,
}

impl<'a> ExecutionSearch<'a> {
    pub fn new(query: &'a str) -> Self {
        Self {
            query,
            search_errors: true,
            search_outputs: false,
            status: None,
        }
    }
}

/// Filtered total plus the status summary of the same scope without the status filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecutionMetrics {
    pub total: i64,
    pub summary: BTreeMap<String, i64>,
}

/// `$1` project scope, `$2` status, `$3` pipeline name, `$4` session, `$5` parent execution.
const FILTER: &str = "($1::uuid IS NULL OR project_id = $1)
    AND ($2::text IS NULL OR status = $2)
    AND ($3::text IS NULL OR pipeline_name = $3)
    AND ($4::uuid IS NULL OR session_id = $4)
    AND ($5::uuid IS NULL OR parent_execution_id = $5)";

const STALL_TRANSITION: &str = "Stalled executions can only remain running or transition to failed";
const STALL_MARKER: &str = "A stalled execution can only fail with a nonempty failure_error";

/// Distinct session IDs with a pending, running, or approval-gated execution.
///
/// The caller supplies the session IDs already selected for its scope.
pub async fn active_execution_sessions(
    pool: &Pool,
    session_ids: &[Uuid],
) -> Result<Vec<Uuid>, DomainError> {
    if session_ids.is_empty() {
        return Ok(Vec::new());
    }
    pool.transaction(None, async |tx| {
        tx.query(
            "SELECT DISTINCT session_id FROM pipeline_executions
             WHERE status IN ('pending', 'running', 'waiting_approval')
             AND session_id IS NOT NULL AND session_id = ANY($1)",
            &[&session_ids],
        )
        .await?
        .iter()
        .map(|row| Ok(row.try_get(0)?))
        .collect::<Result<_, RowError>>()
        .map_err(TransactionError::from)
    })
    .await
    .map_err(DomainError::internal)
}

/// Definition snapshot of exactly one execution, across every project.
///
/// Objects and arrays come back as compact JSON text with sorted keys, scalars as
/// their Python `str`, and a SQL or JSON null as `None`.
pub async fn pipeline_execution_definition_json(
    pool: &Pool,
    execution_id: Uuid,
) -> Result<Option<String>, DomainError> {
    let client = pool.get().await.map_err(DomainError::internal)?;
    let row = client
        .query_opt(
            "SELECT definition_json::text FROM pipeline_executions WHERE id = $1",
            &[&execution_id],
        )
        .await
        .map_err(DomainError::internal)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let text: Option<String> = row.try_get(0).map_err(DomainError::internal)?;
    let Some(text) = text else {
        return Ok(None);
    };
    let value = python_json::parse(text.as_bytes()).map_err(DomainError::internal)?;
    Ok(match &value {
        Json::Null => None,
        Json::Array(_) | Json::Object(_) => {
            Some(gobby_core::json::dumps(&value, CANONICAL).map_err(|_| {
                DomainError::new(
                    DomainErrorClass::Internal,
                    "Stored pipeline definition snapshot is not encodable",
                )
            })?)
        }
        scalar => Some(pystr::str_of(scalar)),
    })
}

/// Execution storage scoped to one project, or to every project when unscoped.
pub struct ExecutionStore {
    pool: Arc<Pool>,
    project_id: Option<Uuid>,
    machine_id: Option<Uuid>,
}

impl ExecutionStore {
    pub fn new(pool: Arc<Pool>, project_id: Option<Uuid>) -> Self {
        Self {
            pool,
            project_id,
            machine_id: None,
        }
    }

    pub(crate) fn for_project(&self, project_id: Option<Uuid>) -> Self {
        Self {
            pool: Arc::clone(&self.pool),
            project_id,
            machine_id: self.machine_id,
        }
    }

    pub(crate) fn on_machine(mut self, machine_id: Uuid) -> Self {
        self.machine_id = Some(machine_id);
        self
    }

    pub(crate) fn check_run_lease(&self) -> Result<(), DomainError> {
        check_ambient_lease(&self.pool)
    }

    pub async fn create_execution(
        &self,
        input: CreateExecution,
    ) -> Result<PipelineExecution, DomainError> {
        self.insert_execution(input, None, None).await
    }

    pub(crate) async fn launch_execution(
        &self,
        input: CreateExecution,
        launcher: &LauncherScope,
        link: Option<LaunchLink>,
    ) -> Result<PipelineExecution, DomainError> {
        self.insert_execution(input, Some(launcher), link).await
    }

    async fn insert_execution(
        &self,
        input: CreateExecution,
        launcher: Option<&LauncherScope>,
        link: Option<LaunchLink>,
    ) -> Result<PipelineExecution, DomainError> {
        let project_id = input
            .project_id
            .or(self.project_id)
            .ok_or_else(|| validation("project_id is required"))?;
        let scheduled = link.is_some();
        let status = if scheduled {
            ExecutionStatus::Running
        } else {
            ExecutionStatus::Pending
        }
        .as_str();
        let insert = async |txn: &Transaction<'_>| {
            self.check_run_lease().map_err(TxnError)?;
            let scope = match (self.machine_id, launcher) {
                (Some(machine), Some(launcher)) => Some(
                    launch_scope::for_insert(txn, &input, project_id, machine, launcher).await?,
                ),
                _ => None,
            };
            self.check_run_lease().map_err(TxnError)?;
            let row = txn
                .query_one(
                    "INSERT INTO pipeline_executions (
                            id, pipeline_name, project_id, status, inputs_json,
                            session_id, parent_execution_id, continuation_prompt,
                            definition_json, launch_scope, started_at
                         )
                         VALUES (gen_random_uuid(), $1, $2, $3, $4::text::jsonb,
                                 $5, $6, $7, $8::text::jsonb, $9,
                                 CASE WHEN $3 = 'running' THEN statement_timestamp() END)
                         RETURNING *",
                    &[
                        &input.pipeline_name,
                        &project_id,
                        &status,
                        &input.inputs_json,
                        &input.session_id,
                        &input.parent_execution_id,
                        &input.continuation_prompt,
                        &input.definition_json,
                        &scope,
                    ],
                )
                .await?;
            if let Some(link) = link {
                self.check_run_lease().map_err(TxnError)?;
                link(txn, column(&row, "id").map_err(TxnError)?)
                    .await
                    .map_err(TxnError)?;
            }
            Ok::<_, TxnError>(row)
        };
        let row = if scheduled {
            let deadline = Instant::now() + Duration::from_secs(2);
            Box::pin(self.pool.fenced_transaction_bounded(deadline, None, insert)).await
        } else {
            self.pool.transaction(None, insert).await
        }
        .map_err(|error: TxnError| error.0)?;
        PipelineExecution::from_row(&row)
    }

    pub async fn get_execution(
        &self,
        execution_id: Uuid,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        let row = self
            .read_opt(
                "SELECT * FROM pipeline_executions
                 WHERE id = $1 AND ($2::uuid IS NULL OR project_id = $2)",
                &[&execution_id, &self.project_id],
            )
            .await?;
        row.as_ref().map(PipelineExecution::from_row).transpose()
    }

    pub async fn update_execution_status(
        &self,
        execution_id: Uuid,
        status: ExecutionStatus,
        resume_token: Option<&str>,
        outputs_json: Option<&str>,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        self.write_status(execution_id, status, resume_token, outputs_json, None)
            .await
    }

    /// Mark a non-terminal run failed, storing `failure_error` as its failure marker in the
    /// same UPDATE.
    pub async fn fail_execution(
        &self,
        execution_id: Uuid,
        outputs_json: Option<&str>,
        failure_error: &str,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        self.write_status(
            execution_id,
            ExecutionStatus::Failed,
            None,
            outputs_json,
            Some(failure_error),
        )
        .await
    }

    async fn write_status(
        &self,
        execution_id: Uuid,
        status: ExecutionStatus,
        resume_token: Option<&str>,
        outputs_json: Option<&str>,
        failure_error: Option<&str>,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        let status_text = status.as_str();
        let terminal = status.is_terminal();
        let row = self
            .write_opt(
                "UPDATE pipeline_executions
                 SET status = $1,
                     resume_token = COALESCE($2, resume_token),
                     outputs_json = COALESCE($3::text::jsonb, outputs_json),
                     failure_error = COALESCE($7::text, failure_error),
                     completed_at = CASE WHEN $4::boolean THEN statement_timestamp()
                                         ELSE completed_at END,
                     updated_at = statement_timestamp()
                 WHERE id = $5
                   AND ($6::uuid IS NULL OR project_id = $6)
                   AND status NOT IN ('completed', 'failed', 'cancelled')
                 RETURNING *",
                &[
                    &status_text,
                    &resume_token,
                    &outputs_json,
                    &terminal,
                    &execution_id,
                    &self.project_id,
                    &failure_error,
                ],
            )
            .await?;
        row.as_ref().map(PipelineExecution::from_row).transpose()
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
        let row = self
            .pool
            .transaction(None, async |txn| {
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

    pub async fn claim_failed_execution_for_resume(
        &self,
        execution_id: Uuid,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        Ok(self
            .claim_failed_with_launcher(execution_id)
            .await?
            .map(|(run, _)| run))
    }

    pub(crate) async fn claim_failed_with_launcher(
        &self,
        execution_id: Uuid,
    ) -> Result<Option<(PipelineExecution, Option<LauncherScope>)>, DomainError> {
        let running = ExecutionStatus::Running.as_str();
        let failed = ExecutionStatus::Failed.as_str();
        self.pool
            .transaction(None, async |tx| {
                self.check_run_lease().map_err(TxnError)?;
                let launcher = if let Some(machine) = self.machine_id {
                    let Some(row) = tx
                        .query_opt(
                            "SELECT project_id FROM pipeline_executions
                     WHERE id = $1 AND status = $2 AND ($3::uuid IS NULL OR project_id = $3)
                     FOR UPDATE",
                            &[&execution_id, &failed, &self.project_id],
                        )
                        .await?
                    else {
                        return Ok(None);
                    };
                    let project = column(&row, "project_id").map_err(TxnError)?;
                    Some(
                        launch_scope::read_verified(tx, execution_id, project, machine, true)
                            .await?
                            .launcher(),
                    )
                } else {
                    None
                };
                self.check_run_lease().map_err(TxnError)?;
                let row = tx
                    .query_opt(
                        "UPDATE pipeline_executions
                 SET status = $1, completed_at = NULL, failure_error = NULL,
                     updated_at = statement_timestamp()
                 WHERE id = $2
                   AND status = $3
                   AND ($4::uuid IS NULL OR project_id = $4)
                 RETURNING *",
                        &[&running, &execution_id, &failed, &self.project_id],
                    )
                    .await?;
                row.as_ref()
                    .map(PipelineExecution::from_row)
                    .transpose()
                    .map(|run| run.map(|run| (run, launcher)))
                    .map_err(TxnError)
            })
            .await
            .map_err(|error: TxnError| error.0)
    }

    pub async fn update_execution_session(
        &self,
        execution_id: Uuid,
        session_id: Uuid,
    ) -> Result<(), DomainError> {
        let count = self
            .write_execute(
                "UPDATE pipeline_executions
                 SET session_id = $1, updated_at = statement_timestamp()
                 WHERE id = $2 AND ($3::uuid IS NULL OR project_id = $3)",
                &[&session_id, &execution_id, &self.project_id],
            )
            .await?;
        if count == 0 {
            return Err(DomainError::new(
                DomainErrorClass::Missing,
                format!("Pipeline execution {execution_id} was not found in current project scope"),
            ));
        }
        Ok(())
    }

    pub async fn list_executions(
        &self,
        status: Option<ExecutionStatus>,
        filter: ExecutionFilter<'_>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        check_page(limit, offset)?;
        let status = status.map(ExecutionStatus::as_str);
        let rows = self
            .read(
                &format!(
                    "SELECT * FROM pipeline_executions WHERE {FILTER}
                     ORDER BY created_at DESC LIMIT $6 OFFSET $7"
                ),
                &[
                    &self.project_id,
                    &status,
                    &filter.pipeline_name,
                    &filter.session_id,
                    &filter.parent_execution_id,
                    &limit,
                    &offset,
                ],
            )
            .await?;
        executions(&rows)
    }

    pub async fn count_executions(
        &self,
        status: Option<ExecutionStatus>,
        filter: ExecutionFilter<'_>,
    ) -> Result<i64, DomainError> {
        let status = status.map(ExecutionStatus::as_str);
        let rows = self
            .read(
                &format!("SELECT COUNT(*) AS cnt FROM pipeline_executions WHERE {FILTER}"),
                &[
                    &self.project_id,
                    &status,
                    &filter.pipeline_name,
                    &filter.session_id,
                    &filter.parent_execution_id,
                ],
            )
            .await?;
        first_count(&rows)
    }

    pub async fn execution_metrics(
        &self,
        status: Option<ExecutionStatus>,
        filter: ExecutionFilter<'_>,
    ) -> Result<ExecutionMetrics, DomainError> {
        // The shared filter's status slot stays NULL; only the total honours `status`.
        let no_status: Option<&str> = None;
        let status = status.map(ExecutionStatus::as_str);
        let rows = self
            .read(
                &format!(
                    "WITH filtered AS (
                         SELECT status FROM pipeline_executions WHERE {FILTER}
                     ),
                     total AS (
                         SELECT COUNT(*) AS cnt
                         FROM filtered
                         WHERE ($6::text IS NULL OR status = $6)
                     ),
                     summary AS (
                         SELECT status, COUNT(*) AS cnt
                         FROM filtered
                         GROUP BY status
                     )
                     SELECT '__total__'::text AS status, cnt FROM total
                     UNION ALL
                     SELECT status, cnt FROM summary"
                ),
                &[
                    &self.project_id,
                    &no_status,
                    &filter.pipeline_name,
                    &filter.session_id,
                    &filter.parent_execution_id,
                    &status,
                ],
            )
            .await?;
        let mut metrics = ExecutionMetrics::default();
        for row in &rows {
            let row_status: String = column(row, "status")?;
            let count: i64 = column(row, "cnt")?;
            if row_status == "__total__" {
                metrics.total = count;
            } else {
                metrics.summary.insert(row_status, count);
            }
        }
        Ok(metrics)
    }

    pub async fn status_summary_for_executions(
        &self,
        filter: ExecutionFilter<'_>,
    ) -> Result<BTreeMap<String, i64>, DomainError> {
        let no_status: Option<&str> = None;
        let rows = self
            .read(
                &format!(
                    "SELECT status, COUNT(*) AS cnt FROM pipeline_executions WHERE {FILTER}
                     GROUP BY status"
                ),
                &[
                    &self.project_id,
                    &no_status,
                    &filter.pipeline_name,
                    &filter.session_id,
                    &filter.parent_execution_id,
                ],
            )
            .await?;
        status_counts(&rows)
    }

    pub async fn get_unreviewed_completions(
        &self,
        limit: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        let rows = self
            .read(
                "SELECT * FROM pipeline_executions
                 WHERE ($1::uuid IS NULL OR project_id = $1)
                   AND status IN ('completed', 'failed', 'cancelled')
                   AND review_json IS NULL
                 ORDER BY completed_at DESC
                 LIMIT $2",
                &[&self.project_id, &limit],
            )
            .await?;
        executions(&rows)
    }

    pub async fn store_review(
        &self,
        execution_id: Uuid,
        review_json: &str,
    ) -> Result<(), DomainError> {
        self.write_execute(
            "UPDATE pipeline_executions
             SET review_json = $1::text::jsonb, updated_at = statement_timestamp()
             WHERE id = $2 AND ($3::uuid IS NULL OR project_id = $3)",
            &[&review_json, &execution_id, &self.project_id],
        )
        .await?;
        Ok(())
    }

    pub async fn get_execution_by_resume_token(
        &self,
        token: &str,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        let row = self
            .read_opt(
                "SELECT * FROM pipeline_executions
                 WHERE resume_token = $1 AND ($2::uuid IS NULL OR project_id = $2)",
                &[&token, &self.project_id],
            )
            .await?;
        row.as_ref().map(PipelineExecution::from_row).transpose()
    }

    pub async fn count_by_status(&self) -> Result<BTreeMap<String, i64>, DomainError> {
        let rows = self
            .read(
                "SELECT status, COUNT(*) AS cnt FROM pipeline_executions
                 WHERE ($1::uuid IS NULL OR project_id = $1)
                 GROUP BY status",
                &[&self.project_id],
            )
            .await?;
        status_counts(&rows)
    }

    async fn read(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, DomainError> {
        let client = self.pool.get().await.map_err(DomainError::internal)?;
        client
            .query(statement, params)
            .await
            .map_err(DomainError::internal)
    }

    async fn read_opt(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, DomainError> {
        let client = self.pool.get().await.map_err(DomainError::internal)?;
        client
            .query_opt(statement, params)
            .await
            .map_err(DomainError::internal)
    }

    async fn write_opt(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                self.check_run_lease().map_err(TxnError)?;
                Ok::<_, TxnError>(txn.query_opt(statement, params).await?)
            })
            .await
            .map_err(|error: TxnError| error.0)
    }

    async fn write_execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                self.check_run_lease().map_err(TxnError)?;
                Ok::<_, TxnError>(txn.execute(statement, params).await?)
            })
            .await
            .map_err(|error: TxnError| error.0)
    }
}

pub(crate) fn check_lease(pool: &Pool, capture: &FenceCapture) -> Result<(), DomainError> {
    // This is a local admission check. A revoke after it may race the admitted operation.
    // The transaction's database fence still rejects a superseded epoch.
    if !capture.refused()
        && capture.is_current()
        && (!capture.is_armed_for(pool) || capture.is_current_for(pool))
    {
        return Ok(());
    }
    capture.note_refused();
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Pipeline runtime lease is no longer active",
    ))
}

fn check_ambient_lease(pool: &Pool) -> Result<(), DomainError> {
    if let Some(capture) = FenceCapture::current_for(pool) {
        check_lease(pool, &capture)?;
    }
    Ok(())
}

struct TxnError(DomainError);

impl From<TransactionError> for TxnError {
    fn from(error: TransactionError) -> Self {
        Self(DomainError::internal(error))
    }
}

fn column<'a, T: FromSql<'a>>(row: &'a Row, name: &str) -> Result<T, DomainError> {
    row.try_get(name).map_err(DomainError::internal)
}

fn executions(rows: &[Row]) -> Result<Vec<PipelineExecution>, DomainError> {
    rows.iter().map(PipelineExecution::from_row).collect()
}

fn first_count(rows: &[Row]) -> Result<i64, DomainError> {
    rows.first().map_or(Ok(0), |row| column(row, "cnt"))
}

fn status_counts(rows: &[Row]) -> Result<BTreeMap<String, i64>, DomainError> {
    rows.iter()
        .map(|row| -> Result<(String, i64), DomainError> {
            Ok((column(row, "status")?, column(row, "cnt")?))
        })
        .collect()
}

fn validation(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

fn check_limit(limit: i64) -> Result<(), DomainError> {
    if limit <= 0 {
        return Err(validation(format!("limit must be > 0, got {limit}")));
    }
    Ok(())
}

fn check_page(limit: i64, offset: i64) -> Result<(), DomainError> {
    check_limit(limit)?;
    if offset < 0 {
        return Err(validation(format!("offset must be >= 0, got {offset}")));
    }
    Ok(())
}
