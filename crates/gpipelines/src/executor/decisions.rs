//! Deciding a waiting run through the executor: approve and resume, or reject.
//!
//! Mirrors `PipelineExecutor.approve` and `reject`
//! (`src/gobby/workflows/pipeline_executor_steps.py:178-262`).

use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::FenceCapture;
use serde_json::{Map, Value};

use super::approvals::approve_with_launcher;
use super::context::truthy;
use super::{ExecError, ExecuteRequest, Executor, pipeline_name, reject_step};
use crate::executions::{ExecutionStatus, ExecutionStore, PipelineExecution};
use crate::model;

/// What consuming an approval leaves to do.
pub(crate) enum Approved {
    /// The run goes on with this request.
    Continue(Box<ExecuteRequest>),
    /// Without a definition or a loader the row stays as it is.
    Settled(Box<PipelineExecution>),
}

impl Executor {
    /// Approve the step holding `token` and resume its run from the definition captured at
    /// launch, or from the loader when the row has none.
    ///
    /// A second gate returns the waiting row. A failed step, refused step, or lease refusal
    /// is an error. Other failures while resuming return the run's current row. The run goes
    /// on under `launcher`, the approver's caller scope.
    pub async fn approve(
        &self,
        token: &str,
        approved_by: Option<&str>,
        launcher: LauncherScope,
    ) -> Result<PipelineExecution, ExecError> {
        match self
            .admit_approval(&self.store, token, approved_by, launcher)
            .await?
        {
            Approved::Continue(request) => self.continue_approved(*request).await,
            Approved::Settled(execution) => Ok(*execution),
        }
    }

    /// The first half of [`Self::approve`]: consumes the token and prepares the run's request.
    pub(crate) async fn admit_approval(
        &self,
        store: &ExecutionStore,
        token: &str,
        approved_by: Option<&str>,
        launcher: LauncherScope,
    ) -> Result<Approved, ExecError> {
        let (execution, original) = approve_with_launcher(store, token, approved_by).await?;
        let snapshot = execution
            .definition_json
            .as_ref()
            .filter(|definition| !definition.is_null());
        // These refusals come before the run resumes: the step stays approved and, unless
        // the definition is disabled, the execution still waits.
        let pipeline = match (snapshot, self.loader.as_deref()) {
            (Some(snapshot), _) => model::normalize(snapshot.clone())
                .map_err(|error| ExecError::Invalid(error.to_string()))?,
            (None, Some(loader)) => loader
                .load_pipeline(&execution.pipeline_name, execution.project_id)
                .await
                .map_err(ExecError::Host)?
                .ok_or_else(|| {
                    ExecError::Invalid(format!(
                        "Pipeline '{}' not found for resume",
                        execution.pipeline_name
                    ))
                })?,
            (None, None) => return Ok(Approved::Settled(Box::new(execution))),
        };
        if pipeline
            .get("enabled")
            .is_some_and(|enabled| !truthy(enabled))
        {
            store
                .update_execution_status(execution.id, ExecutionStatus::Cancelled, None, None)
                .await?;
            return Err(ExecError::Invalid(format!(
                "Pipeline '{}' is disabled",
                pipeline_name(&pipeline)
            )));
        }
        let inputs = match execution.inputs_json {
            Some(Value::Object(inputs)) => inputs,
            _ => Map::new(),
        };
        let mut request = ExecuteRequest::new(
            pipeline,
            inputs,
            execution.project_id,
            original.unwrap_or(launcher),
        );
        request.execution_id = Some(execution.id);
        Ok(Approved::Continue(Box::new(request)))
    }

    /// The second half of [`Self::approve`]: runs the steps that are left.
    pub(crate) async fn continue_approved(
        &self,
        request: ExecuteRequest,
    ) -> Result<PipelineExecution, ExecError> {
        let resumed = request.execution_id;
        let error = match self.execute(request).await {
            Err(ExecError::Store(error))
                if crate::executions::launch_scope::is_unavailable(&error) =>
            {
                return Err(ExecError::Store(error));
            }
            Err(error)
                if !matches!(error, ExecError::StepFailed(_) | ExecError::StepRefusal(_)) =>
            {
                error
            }
            decided => return decided,
        };
        // The persisted row is readable after losing the lease, but returning it would
        // report the refused continuation as a success.
        if FenceCapture::current_refused() {
            return Err(error);
        }
        let Some(id) = resumed else {
            return Err(error);
        };
        match self.store.get_execution(id).await? {
            Some(current) => Ok(current),
            None if matches!(error, ExecError::ApprovalRequired(_)) => Err(ExecError::Invalid(
                format!("Execution {id} not found after resume"),
            )),
            None => Err(error),
        }
    }

    /// Reject the step holding `token` ([`super::reject_step`]).
    pub async fn reject(
        &self,
        token: &str,
        rejected_by: Option<&str>,
    ) -> Result<PipelineExecution, ExecError> {
        self.reject_in(&self.store, token, rejected_by).await
    }

    pub(crate) async fn reject_in(
        &self,
        store: &ExecutionStore,
        token: &str,
        rejected_by: Option<&str>,
    ) -> Result<PipelineExecution, ExecError> {
        reject_step(store, self.sessions.as_deref(), token, rejected_by).await
    }
}
