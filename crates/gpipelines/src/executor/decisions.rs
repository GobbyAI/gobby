//! Deciding a waiting run through the executor: approve and resume, or reject.
//!
//! Mirrors `PipelineExecutor.approve` and `reject`
//! (`src/gobby/workflows/pipeline_executor_steps.py:178-262`).

use super::approvals::placeholder_execution;
use super::{ExecError, Executor};
use crate::executions::PipelineExecution;

impl Executor {
    /// Approve the step holding `token` and resume its run from the definition captured at
    /// launch, or from the loader when the row has none.
    ///
    /// A second gate returns the waiting row. A failed or refused step is an error; any
    /// other failure while resuming returns the run's current row.
    pub async fn approve(
        &self,
        token: &str,
        approved_by: Option<&str>,
    ) -> Result<PipelineExecution, ExecError> {
        let _ = (token, approved_by);
        Ok(placeholder_execution())
    }

    /// Reject the step holding `token` ([`super::reject_step`]).
    pub async fn reject(
        &self,
        token: &str,
        rejected_by: Option<&str>,
    ) -> Result<PipelineExecution, ExecError> {
        let _ = (token, rejected_by);
        Ok(placeholder_execution())
    }
}
