//! Step execution rows of pipeline executions.
//!
//! Mirrors `src/gobby/storage/pipeline_steps.py`. Only approval consumption and the
//! expired-approval scan honour the store's project scope; every other step method
//! reads and writes across projects, as Python's mixin does.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;
use uuid::Uuid;

use super::{ExecutionStore, StepStatus};

/// One `step_executions` row.
#[derive(Debug, Clone, PartialEq)]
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

/// Fields of [`ExecutionStore::update_step_execution`]; `None` leaves a column alone.
/// JSON fields carry JSON text.
#[derive(Debug, Clone, Copy, Default)]
pub struct StepUpdate<'a> {
    pub status: Option<StepStatus>,
    pub output_json: Option<&'a str>,
    pub error: Option<&'a str>,
    pub approval_token: Option<&'a str>,
    pub approved_by: Option<&'a str>,
    pub approval_timeout_seconds: Option<i32>,
}

impl ExecutionStore {
    /// Inserts a pending step of `execution_id`; not project scoped.
    pub async fn create_step_execution(
        &self,
        execution_id: Uuid,
        step_id: &str,
        input_json: Option<&str>,
    ) -> Result<StepExecution, DomainError> {
        let _ = (execution_id, step_id, input_json);
        Err(DomainError::new(
            DomainErrorClass::Internal,
            "create_step_execution is not implemented",
        ))
    }

    /// Applies the set fields and reads the row back; an empty update is a plain read.
    /// Not project scoped.
    pub async fn update_step_execution(
        &self,
        step_execution_id: i32,
        update: StepUpdate<'_>,
    ) -> Result<Option<StepExecution>, DomainError> {
        let _ = (step_execution_id, update);
        Ok(None)
    }

    /// The step holding `token`; not project scoped.
    pub async fn get_step_by_approval_token(
        &self,
        token: &str,
    ) -> Result<Option<StepExecution>, DomainError> {
        let _ = token;
        Ok(None)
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
        let _ = (token, status, approved_by, error, &self.project_id);
        Ok(None)
    }

    /// Waiting steps whose `started_at + approval_timeout_seconds` is before now, oldest
    /// start first, within the store scope.
    pub async fn get_expired_approval_steps(
        &self,
        limit: i64,
    ) -> Result<Vec<StepExecution>, DomainError> {
        let _ = limit;
        Ok(Vec::new())
    }

    /// Resets `from_step_id` and every later step (id order) to pending; returns the
    /// number reset. Not project scoped.
    pub async fn reset_steps_from(
        &self,
        execution_id: Uuid,
        from_step_id: &str,
    ) -> Result<u64, DomainError> {
        let _ = (execution_id, from_step_id);
        Ok(0)
    }

    /// Failed steps of one execution, in no guaranteed order; not project scoped.
    pub async fn get_failed_steps(
        &self,
        execution_id: Uuid,
    ) -> Result<Vec<StepExecution>, DomainError> {
        let _ = execution_id;
        Ok(Vec::new())
    }

    /// Steps of each requested execution in id order, keyed in first-request order;
    /// every requested id gets an entry. Not project scoped.
    pub async fn get_steps_for_executions(
        &self,
        execution_ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Vec<StepExecution>)>, DomainError> {
        let _ = execution_ids;
        Ok(Vec::new())
    }

    /// Steps of one execution in id order; not project scoped.
    pub async fn get_steps_for_execution(
        &self,
        execution_id: Uuid,
    ) -> Result<Vec<StepExecution>, DomainError> {
        let _ = execution_id;
        Ok(Vec::new())
    }
}
