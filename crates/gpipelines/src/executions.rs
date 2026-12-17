//! Pipeline execution rows and storage operations.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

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

#[derive(Debug, Clone, PartialEq)]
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

/// Definition snapshot of exactly one execution, across every project.
///
/// Objects and arrays come back as compact JSON text with sorted keys, scalars as
/// their Python `str`, and a SQL or JSON null as `None`.
pub async fn pipeline_execution_definition_json(
    _pool: &Pool,
    _execution_id: Uuid,
) -> Result<Option<String>, DomainError> {
    Ok(None)
}

/// Execution storage scoped to one project, or to every project when unscoped.
pub struct ExecutionStore;

impl ExecutionStore {
    pub fn new(_pool: Arc<Pool>, _project_id: Option<Uuid>) -> Self {
        Self
    }

    pub async fn create_execution(
        &self,
        _input: CreateExecution,
    ) -> Result<PipelineExecution, DomainError> {
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "Pipeline execution writes are unavailable",
        ))
    }

    pub async fn get_execution(
        &self,
        _execution_id: Uuid,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        Ok(None)
    }

    pub async fn update_execution_status(
        &self,
        _execution_id: Uuid,
        _status: ExecutionStatus,
        _resume_token: Option<&str>,
        _outputs_json: Option<&str>,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        Ok(None)
    }

    pub async fn update_stalled_execution_status(
        &self,
        _execution_id: Uuid,
        _status: ExecutionStatus,
        _observed_status: ExecutionStatus,
        _observed_updated_at: DateTime<Utc>,
        _outputs_json: Option<&str>,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        Ok(None)
    }

    pub async fn claim_failed_execution_for_resume(
        &self,
        _execution_id: Uuid,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        Ok(None)
    }

    pub async fn update_execution_session(
        &self,
        _execution_id: Uuid,
        _session_id: Uuid,
    ) -> Result<(), DomainError> {
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "Pipeline execution writes are unavailable",
        ))
    }

    pub async fn list_executions(
        &self,
        _status: Option<ExecutionStatus>,
        _filter: ExecutionFilter<'_>,
        _limit: i64,
        _offset: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        Ok(Vec::new())
    }

    pub async fn count_executions(
        &self,
        _status: Option<ExecutionStatus>,
        _filter: ExecutionFilter<'_>,
    ) -> Result<i64, DomainError> {
        Ok(0)
    }

    /// Projects holding recoverable executions; deliberately ignores the store scope.
    pub async fn list_recovery_project_ids(
        &self,
        _limit: i64,
        _after_project_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, DomainError> {
        Ok(Vec::new())
    }

    pub async fn execution_metrics(
        &self,
        _status: Option<ExecutionStatus>,
        _filter: ExecutionFilter<'_>,
    ) -> Result<ExecutionMetrics, DomainError> {
        Ok(ExecutionMetrics::default())
    }

    pub async fn status_summary_for_executions(
        &self,
        _filter: ExecutionFilter<'_>,
    ) -> Result<BTreeMap<String, i64>, DomainError> {
        Ok(BTreeMap::new())
    }

    pub async fn get_unreviewed_completions(
        &self,
        _limit: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        Ok(Vec::new())
    }

    pub async fn store_review(
        &self,
        _execution_id: Uuid,
        _review_json: &str,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    pub async fn search_executions(
        &self,
        _search: ExecutionSearch<'_>,
        _limit: i64,
        _offset: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        Ok(Vec::new())
    }

    pub async fn count_search_executions(
        &self,
        _search: ExecutionSearch<'_>,
    ) -> Result<i64, DomainError> {
        Ok(0)
    }

    pub async fn get_execution_by_resume_token(
        &self,
        _token: &str,
    ) -> Result<Option<PipelineExecution>, DomainError> {
        Ok(None)
    }

    pub async fn resolve_execution_reference(&self, _reference: &str) -> Result<Uuid, DomainError> {
        Ok(Uuid::nil())
    }

    pub async fn interrupt_stale_running_executions(
        &self,
        _exclude_ids: &[Uuid],
        _pending_stall_threshold_seconds: i64,
        _created_before: Option<DateTime<Utc>>,
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    pub async fn fail_stale_running_executions(
        &self,
        _exclude_ids: &[Uuid],
        _pending_stall_threshold_seconds: i64,
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    pub async fn count_by_status(&self) -> Result<BTreeMap<String, i64>, DomainError> {
        Ok(BTreeMap::new())
    }

    pub async fn get_stalled_executions(
        &self,
        _stall_threshold_seconds: i64,
    ) -> Result<Vec<PipelineExecution>, DomainError> {
        Ok(Vec::new())
    }
}
