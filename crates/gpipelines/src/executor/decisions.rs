//! Deciding a waiting run through the executor: approve and resume, or reject.
//!
//! Mirrors `PipelineExecutor.approve` and `reject`
//! (`src/gobby/workflows/pipeline_executor_steps.py:178-262`).

use gobby_core::mcp::LauncherScope;
use serde_json::{Map, Value};

use super::context::truthy;
use super::{ExecError, ExecuteRequest, Executor, approve_step, pipeline_name, reject_step};
use crate::executions::{ExecutionStatus, PipelineExecution};
use crate::model;

impl Executor {
    /// Approve the step holding `token` and resume its run from the definition captured at
    /// launch, or from the loader when the row has none.
    ///
    /// A second gate returns the waiting row. A failed or refused step is an error; any
    /// other failure while resuming returns the run's current row. The run goes on under
    /// `launcher`, the approver's caller scope.
    pub async fn approve(
        &self,
        token: &str,
        approved_by: Option<&str>,
        launcher: LauncherScope,
    ) -> Result<PipelineExecution, ExecError> {
        let execution = approve_step(&self.store, token, approved_by).await?;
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
            (None, None) => return Ok(execution),
        };
        if pipeline
            .get("enabled")
            .is_some_and(|enabled| !truthy(enabled))
        {
            self.store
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
        let mut request = ExecuteRequest::new(pipeline, inputs, execution.project_id);
        request.execution_id = Some(execution.id);
        request.launcher = launcher;
        match self.execute(request).await {
            Ok(finished) => Ok(finished),
            Err(error @ (ExecError::StepFailed(_) | ExecError::StepRefusal(_))) => Err(error),
            Err(error) => match self.store.get_execution(execution.id).await? {
                Some(current) => Ok(current),
                None if matches!(error, ExecError::ApprovalRequired(_)) => Err(ExecError::Invalid(
                    format!("Execution {} not found after resume", execution.id),
                )),
                None => Err(error),
            },
        }
    }

    /// Reject the step holding `token` ([`super::reject_step`]).
    pub async fn reject(
        &self,
        token: &str,
        rejected_by: Option<&str>,
    ) -> Result<PipelineExecution, ExecError> {
        reject_step(&self.store, self.sessions.as_deref(), token, rejected_by).await
    }
}
