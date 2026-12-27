//! Step execution rows of pipeline executions.
//!
//! Mirrors `src/gobby/storage/pipeline_steps.py`. Only approval consumption and the
//! expired-approval scan honour the store's project scope; every other step method
//! reads and writes across projects, as Python's mixin does.

use std::fmt;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;

use super::{ExecutionStatus, ExecutionStore, StepStatus, TxnError, column, validation};

const DECISION_ONLY: &str = "Approval decisions must reset or fail the step";
const APPROVAL_TIMED_OUT: &str = "Approval timed out";

/// One `step_executions` row.
///
/// `Debug` shows only whether the approval token, payloads and error hold a value.
#[derive(Clone, PartialEq)]
pub struct StepExecution {
    pub id: i32,
    pub execution_id: Uuid,
    pub step_id: String,
    pub status: StepStatus,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub input_json: Option<Value>,
    pub output_json: Option<Value>,
    pub error: Option<String>,
    pub approval_token: Option<String>,
    pub approved_by: Option<String>,
    pub approved_at: Option<DateTime<Utc>>,
    pub approval_timeout_seconds: Option<i32>,
}

impl fmt::Debug for StepExecution {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StepExecution")
            .field("id", &self.id)
            .field("execution_id", &self.execution_id)
            .field("step_id", &self.step_id)
            .field("status", &self.status)
            .field("started_at", &self.started_at)
            .field("completed_at", &self.completed_at)
            .field("input_json", &Redacted(self.input_json.is_some()))
            .field("output_json", &Redacted(self.output_json.is_some()))
            .field("error", &Redacted(self.error.is_some()))
            .field("approval_token", &Redacted(self.approval_token.is_some()))
            .field("approved_by", &self.approved_by)
            .field("approved_at", &self.approved_at)
            .field("approval_timeout_seconds", &self.approval_timeout_seconds)
            .finish()
    }
}

impl StepExecution {
    fn from_row(row: &Row) -> Result<Self, DomainError> {
        let status: &str = column(row, "status")?;
        let status = parse_step_status(status).ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Internal,
                "Invalid stored step execution status",
            )
        })?;
        Ok(Self {
            id: column(row, "id")?,
            execution_id: column(row, "execution_id")?,
            step_id: column(row, "step_id")?,
            status,
            started_at: column(row, "started_at")?,
            completed_at: column(row, "completed_at")?,
            input_json: column(row, "input_json")?,
            output_json: column(row, "output_json")?,
            error: column(row, "error")?,
            approval_token: column(row, "approval_token")?,
            approved_by: column(row, "approved_by")?,
            approved_at: column(row, "approved_at")?,
            approval_timeout_seconds: column(row, "approval_timeout_seconds")?,
        })
    }
}

/// Fields of [`ExecutionStore::update_step_execution`]; `None` leaves a column alone.
/// JSON fields carry JSON text.
///
/// `Debug` shows only whether the approval token, output and error hold a value.
#[derive(Clone, Copy, Default)]
pub struct StepUpdate<'a> {
    pub status: Option<StepStatus>,
    pub output_json: Option<&'a str>,
    pub error: Option<&'a str>,
    pub approval_token: Option<&'a str>,
    pub approved_by: Option<&'a str>,
    pub approval_timeout_seconds: Option<i32>,
}

impl fmt::Debug for StepUpdate<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StepUpdate")
            .field("status", &self.status)
            .field("output_json", &Redacted(self.output_json.is_some()))
            .field("error", &Redacted(self.error.is_some()))
            .field("approval_token", &Redacted(self.approval_token.is_some()))
            .field("approved_by", &self.approved_by)
            .field("approval_timeout_seconds", &self.approval_timeout_seconds)
            .finish()
    }
}

impl StepUpdate<'_> {
    fn is_empty(&self) -> bool {
        self.status.is_none()
            && self.output_json.is_none()
            && self.error.is_none()
            && self.approval_token.is_none()
            && self.approved_by.is_none()
            && self.approval_timeout_seconds.is_none()
    }
}

/// Debug stand-in that shows only whether a sensitive field holds a value.
struct Redacted(bool);

impl fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(if self.0 { "Some(<redacted>)" } else { "None" })
    }
}

impl ExecutionStore {
    /// Appends `entry` to the memory writes the step row names, in `input_json` under
    /// `_memory_writes`. A reset keeps them, so a resumed step adds to the list.
    pub(crate) async fn open_memory_write(
        &self,
        step_execution_id: i32,
        entry: &Value,
    ) -> Result<(), DomainError> {
        let named = self
            .write_opt(
                "UPDATE step_executions
                 SET input_json = jsonb_set(
                     COALESCE(input_json, '{}'), '{_memory_writes}',
                     COALESCE(input_json->'_memory_writes', '[]')
                         || jsonb_build_array($2::text::jsonb))
                 WHERE id = $1
                 RETURNING id",
                &[&step_execution_id, &entry.to_string()],
            )
            .await?;
        named.map(|_| ()).ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Internal,
                "Step execution not found for its memory write",
            )
        })
    }

    /// Merges `outcome` into the step row's latest memory write.
    pub(crate) async fn settle_memory_write(
        &self,
        step_execution_id: i32,
        outcome: &Value,
    ) -> Result<(), DomainError> {
        self.write_opt(
            "UPDATE step_executions
             SET input_json = jsonb_set(
                 input_json, '{_memory_writes,-1}',
                 (input_json #> '{_memory_writes,-1}') || $2::text::jsonb)
             WHERE id = $1
             RETURNING id",
            &[&step_execution_id, &outcome.to_string()],
        )
        .await
        .map(|_| ())
    }

    /// Inserts a pending step of `execution_id`; not project scoped.
    pub async fn create_step_execution(
        &self,
        execution_id: Uuid,
        step_id: &str,
        input_json: Option<&str>,
    ) -> Result<StepExecution, DomainError> {
        let pending = StepStatus::Pending.as_str();
        let row = self
            .write_opt(
                "INSERT INTO step_executions (execution_id, step_id, status, input_json)
                 VALUES ($1, $2, $3, $4::text::jsonb)
                 RETURNING *",
                &[&execution_id, &step_id, &pending, &input_json],
            )
            .await?;
        let row = row.ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Internal,
                "Step execution not found after creation",
            )
        })?;
        StepExecution::from_row(&row)
    }

    /// Applies the set fields and reads the row back; an empty update is a plain read.
    /// Not project scoped.
    pub async fn update_step_execution(
        &self,
        step_execution_id: i32,
        update: StepUpdate<'_>,
    ) -> Result<Option<StepExecution>, DomainError> {
        let row = if update.is_empty() {
            self.read_opt(
                "SELECT * FROM step_executions WHERE id = $1",
                &[&step_execution_id],
            )
            .await?
        } else {
            let status = update.status.map(StepStatus::as_str);
            // `started_at` and `completed_at` keep an existing stamp; `approved_at`
            // follows every `approved_by` write.
            self.write_opt(
                "UPDATE step_executions
                 SET status = COALESCE($1::text, status),
                     started_at = CASE WHEN $1::text = 'running'
                                       THEN COALESCE(started_at, statement_timestamp())
                                       ELSE started_at END,
                     completed_at = CASE WHEN $1::text IN ('completed', 'failed', 'skipped')
                                         THEN COALESCE(completed_at, statement_timestamp())
                                         ELSE completed_at END,
                     output_json = COALESCE($2::text::jsonb, output_json),
                     error = COALESCE($3::text, error),
                     approval_token = COALESCE($4::text, approval_token),
                     approved_by = COALESCE($5::text, approved_by),
                     approved_at = CASE WHEN $5::text IS NOT NULL THEN statement_timestamp()
                                        ELSE approved_at END,
                     approval_timeout_seconds = COALESCE($6::integer, approval_timeout_seconds)
                 WHERE id = $7
                 RETURNING *",
                &[
                    &status,
                    &update.output_json,
                    &update.error,
                    &update.approval_token,
                    &update.approved_by,
                    &update.approval_timeout_seconds,
                    &step_execution_id,
                ],
            )
            .await?
        };
        row.as_ref().map(StepExecution::from_row).transpose()
    }

    /// The step holding `token`; not project scoped.
    pub async fn get_step_by_approval_token(
        &self,
        token: &str,
    ) -> Result<Option<StepExecution>, DomainError> {
        let row = self
            .read_opt(
                "SELECT * FROM step_executions WHERE approval_token = $1",
                &[&token],
            )
            .await?;
        row.as_ref().map(StepExecution::from_row).transpose()
    }

    /// Single-use transition of a waiting step's approval token to `Pending` (approved)
    /// or `Failed` (rejected). An unscoped store never matches, as Python's
    /// `project_id IS NULL` clause cannot.
    pub async fn consume_step_approval(
        &self,
        token: &str,
        status: StepStatus,
        approved_by: Option<&str>,
        error: Option<&str>,
    ) -> Result<Option<StepExecution>, DomainError> {
        Ok(self
            .decide_step_approval(token, status, approved_by, error)
            .await?
            .map(|(step, _)| step))
    }

    pub(crate) async fn decide_step_approval(
        &self,
        token: &str,
        status: StepStatus,
        approved_by: Option<&str>,
        error: Option<&str>,
    ) -> Result<Option<(StepExecution, Option<gobby_core::mcp::LauncherScope>)>, DomainError> {
        let approves = match status {
            StepStatus::Pending => true,
            StepStatus::Failed => false,
            _ => return Err(validation(DECISION_ONLY)),
        };
        let status_text = status.as_str();
        let waiting = StepStatus::WaitingApproval.as_str();
        // Lock the matching row before consulting the database clock. A decision
        // that waited on another transaction must still be live when it gets the lock.
        // Clearing the scoped token in the same statement allows only one consumer.
        self.pool.transaction(None, async |tx| {
            self.check_run_lease().map_err(super::TxnError)?;
            let Some(locked) = tx.query_opt(
                "SELECT step.id, step.execution_id, execution.project_id
                 FROM step_executions AS step
                 JOIN pipeline_executions AS execution ON execution.id = step.execution_id
                 WHERE step.approval_token = $1 AND step.status = $2
                   AND execution.project_id IS NOT DISTINCT FROM $3::uuid
                 FOR UPDATE OF step FOR SHARE OF execution",
                &[&token, &waiting, &self.project_id],
            ).await? else { return Ok(None); };
            let id: i32 = column(&locked, "id").map_err(super::TxnError)?;
            let launcher = if let Some(machine) = self.machine_id.filter(|_| approves) {
                let execution = column(&locked, "execution_id").map_err(super::TxnError)?;
                let project = column(&locked, "project_id").map_err(super::TxnError)?;
                super::launch_scope::read_verified(tx, execution, project, machine, true)
                    .await.map(|record| Some(record.launcher()))
            } else {
                Ok(None)
            };
            let eligible: bool = column(&tx.query_one(
                "SELECT started_at IS NULL OR approval_timeout_seconds IS NULL
                     OR started_at + approval_timeout_seconds * INTERVAL '1 second' > clock_timestamp()
                     AS eligible
                 FROM step_executions WHERE id = $1",
                &[&id],
            ).await?, "eligible").map_err(super::TxnError)?;
            if !eligible {
                return Ok(None);
            }
            let launcher = launcher?;
            self.check_run_lease().map_err(super::TxnError)?;
            let row = tx.query_opt(
                "UPDATE step_executions
                 SET status = $1, approval_token = NULL, approved_by = $2::text,
                     approved_at = CASE WHEN $3::boolean THEN statement_timestamp() END,
                     error = $4::text,
                     completed_at = CASE WHEN $3::boolean THEN NULL ELSE statement_timestamp() END
                 WHERE id = $5 AND (started_at IS NULL OR approval_timeout_seconds IS NULL
                     OR started_at + approval_timeout_seconds * INTERVAL '1 second' > clock_timestamp())
                 RETURNING *",
                &[&status_text, &approved_by, &approves, &error, &id],
            ).await?;
            row.as_ref().map(StepExecution::from_row).transpose()
                .map(|step| step.map(|step| (step, launcher))).map_err(super::TxnError)
        }).await.map_err(|error: super::TxnError| error.0)
    }

    /// Waiting steps whose `started_at + approval_timeout_seconds` is before now, oldest
    /// start first, within the store scope. Steps of a terminal execution are left out:
    /// expiring one is always refused, so it would come back on every pass.
    pub async fn get_expired_approval_steps(
        &self,
        limit: i64,
    ) -> Result<Vec<StepExecution>, DomainError> {
        self.expired_approval_steps(limit, None).await
    }

    /// Fails an overdue waiting step with `Approval timed out` and cancels its execution in
    /// one transaction. A step that is no longer waiting is refused as not found. An
    /// execution that is missing, terminal, outside the store scope or not the step's own is
    /// refused as not found and rolls the step back.
    pub async fn expire_approval_timeout(
        &self,
        step_execution_id: i32,
        execution_id: Uuid,
    ) -> Result<(), DomainError> {
        let waiting = StepStatus::WaitingApproval.as_str();
        let failed = StepStatus::Failed.as_str();
        let cancelled = ExecutionStatus::Cancelled.as_str();
        self.pool
            .transaction(None, async |txn| {
                // The status guard keeps a decision made after the step was listed.
                let expired = txn
                    .execute(
                        "UPDATE step_executions
                         SET status = $2, error = $3,
                             completed_at = COALESCE(completed_at, statement_timestamp())
                         WHERE id = $1 AND status = $4",
                        &[&step_execution_id, &failed, &APPROVAL_TIMED_OUT, &waiting],
                    )
                    .await?;
                if expired == 0 {
                    return Err(TxnError(validation(format!(
                        "Step execution {step_execution_id} not found"
                    ))));
                }
                let ended = txn
                    .execute(
                        "UPDATE pipeline_executions
                         SET status = $2, completed_at = statement_timestamp(),
                             updated_at = statement_timestamp()
                         WHERE id = $1
                           AND ($3::uuid IS NULL OR project_id = $3)
                           AND status NOT IN ('completed', 'failed', 'cancelled')
                           AND EXISTS (SELECT 1 FROM step_executions
                                       WHERE id = $4 AND execution_id = $1)",
                        &[
                            &execution_id,
                            &cancelled,
                            &self.project_id,
                            &step_execution_id,
                        ],
                    )
                    .await?;
                if ended == 0 {
                    return Err(TxnError(validation(format!(
                        "Pipeline execution {execution_id} not found"
                    ))));
                }
                Ok(())
            })
            .await
            .map_err(|error: TxnError| error.0)
    }

    /// Resets `from_step_id` and every later step (id order) to pending; returns the
    /// number reset. Not project scoped.
    pub async fn reset_steps_from(
        &self,
        execution_id: Uuid,
        from_step_id: &str,
    ) -> Result<u64, DomainError> {
        let pending = StepStatus::Pending.as_str();
        self.pool
            .transaction(None, async |txn| {
                self.check_run_lease().map_err(TxnError)?;
                let count = txn
                    .execute(
                        "UPDATE step_executions
                         SET status = $3, output_json = NULL, error = NULL,
                             started_at = NULL, completed_at = NULL,
                             approval_token = NULL, approved_by = NULL, approved_at = NULL
                         WHERE execution_id = $1
                           AND id >= (
                               SELECT min(id) FROM step_executions
                               WHERE execution_id = $1 AND step_id = $2
                           )",
                        &[&execution_id, &from_step_id, &pending],
                    )
                    .await?;
                // The named step always matches itself, so no row means it is absent.
                if count == 0 {
                    return Err(TxnError(validation(format!(
                        "Step '{from_step_id}' not found in execution '{execution_id}'"
                    ))));
                }
                Ok(count)
            })
            .await
            .map_err(|error: TxnError| error.0)
    }

    /// Failed steps of one execution, in no guaranteed order; not project scoped.
    pub async fn get_failed_steps(
        &self,
        execution_id: Uuid,
    ) -> Result<Vec<StepExecution>, DomainError> {
        let failed = StepStatus::Failed.as_str();
        let rows = self
            .read(
                "SELECT * FROM step_executions WHERE execution_id = $1 AND status = $2",
                &[&execution_id, &failed],
            )
            .await?;
        steps(&rows)
    }

    /// Steps of each requested execution in id order, keyed in first-request order;
    /// every requested id gets an entry. Not project scoped.
    pub async fn get_steps_for_executions(
        &self,
        execution_ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Vec<StepExecution>)>, DomainError> {
        let mut grouped: Vec<(Uuid, Vec<StepExecution>)> = Vec::new();
        for id in execution_ids {
            if !grouped.iter().any(|(seen, _)| seen == id) {
                grouped.push((*id, Vec::new()));
            }
        }
        if grouped.is_empty() {
            return Ok(grouped);
        }
        let ids: Vec<Uuid> = grouped.iter().map(|(id, _)| *id).collect();
        let rows = self
            .read(
                "SELECT * FROM step_executions WHERE execution_id = ANY($1::uuid[]) ORDER BY id",
                &[&ids],
            )
            .await?;
        for step in steps(&rows)? {
            if let Some((_, group)) = grouped.iter_mut().find(|(id, _)| *id == step.execution_id) {
                group.push(step);
            }
        }
        Ok(grouped)
    }

    /// Steps of one execution in id order; not project scoped.
    pub async fn get_steps_for_execution(
        &self,
        execution_id: Uuid,
    ) -> Result<Vec<StepExecution>, DomainError> {
        let rows = self
            .read(
                "SELECT * FROM step_executions WHERE execution_id = $1 ORDER BY id",
                &[&execution_id],
            )
            .await?;
        steps(&rows)
    }

    /// Scan using the periodic attempt's UTC anchor for every approval.
    pub async fn get_expired_approval_steps_at(
        &self,
        limit: i64,
        at: DateTime<Utc>,
    ) -> Result<Vec<StepExecution>, DomainError> {
        self.expired_approval_steps(limit, Some(at)).await
    }

    async fn expired_approval_steps(
        &self,
        limit: i64,
        at: Option<DateTime<Utc>>,
    ) -> Result<Vec<StepExecution>, DomainError> {
        let waiting = StepStatus::WaitingApproval.as_str();
        let rows = self
            .read(
                "SELECT se.* FROM step_executions se
                 JOIN pipeline_executions pe ON se.execution_id = pe.id
                 WHERE se.status = $1
                   AND se.approval_timeout_seconds IS NOT NULL
                   AND se.started_at IS NOT NULL
                   AND se.started_at + (se.approval_timeout_seconds * INTERVAL '1 second')
                       < COALESCE($4::timestamptz, NOW())
                   AND ($2::uuid IS NULL OR pe.project_id = $2)
                   AND pe.status NOT IN ('completed', 'failed', 'cancelled')
                 ORDER BY se.started_at ASC
                 LIMIT $3",
                &[&waiting, &self.project_id, &limit, &at],
            )
            .await?;
        steps(&rows)
    }
}

fn steps(rows: &[Row]) -> Result<Vec<StepExecution>, DomainError> {
    rows.iter().map(StepExecution::from_row).collect()
}

/// A stored step status; `None` for a value this port does not know.
fn parse_step_status(value: &str) -> Option<StepStatus> {
    Some(match value {
        "pending" => StepStatus::Pending,
        "running" => StepStatus::Running,
        "waiting_approval" => StepStatus::WaitingApproval,
        "completed" => StepStatus::Completed,
        "failed" => StepStatus::Failed,
        "skipped" => StepStatus::Skipped,
        "cancelled" => StepStatus::Cancelled,
        _ => return None,
    })
}
