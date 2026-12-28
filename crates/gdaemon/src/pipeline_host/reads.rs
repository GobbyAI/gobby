//! What durable rows say about a completion that a pipeline may wait on.

use std::sync::Arc;

use gobby_agents::completion_wait::{CompletionRead, CompletionUnread, DurableCompletion};
use gobby_agents::run_outcome::RunOutcomes;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_pipelines::executions::{ExecutionStatus, ExecutionStore, PipelineExecution};
use serde_json::{Map, Value};
use uuid::Uuid;

/// The error of an interrupted run, as Python's recovery sends it.
pub(super) const INTERRUPTED: &str = "Daemon restarted while execution was in progress";
/// The error of a failed run that stored none and has no failed step.
const FAILED: &str = "Pipeline execution failed";

/// Reads agent runs, then pipeline executions, then expansion runs, in every project.
///
/// The first reader that knows the id answers. The id is missing only when all three say so: a
/// failed read leaves the question open, so that a database fault never ends a wait.
pub struct CompletionReads {
    pool: Arc<Pool>,
    executions: ExecutionStore,
    expansions: Arc<dyn CompletionRead>,
}

impl CompletionReads {
    /// Construct the dormant host with its native expansion slot.
    pub fn native(pool: Arc<Pool>) -> Self {
        let expansions = super::expansion::ExpansionReads(Arc::clone(&pool));
        Self::new(pool, Arc::new(expansions))
    }

    /// `expansions` reads expansion runs. It is required, because without it a wait on one
    /// would fail at once as unknown.
    pub fn new(pool: Arc<Pool>, expansions: Arc<dyn CompletionRead>) -> Self {
        Self {
            executions: ExecutionStore::new(Arc::clone(&pool), None),
            pool,
            expansions,
        }
    }

    async fn execution(&self, completion_id: Uuid) -> Result<DurableCompletion, DomainError> {
        let Some(run) = self.executions.get_execution(completion_id).await? else {
            return Ok(DurableCompletion::Missing);
        };
        let PipelineExecution {
            pipeline_name,
            status,
            outputs_json,
            continuation_prompt,
            failure_error,
            ..
        } = run;
        let prompt = continuation_prompt.as_deref();
        let result = match status {
            ExecutionStatus::Pending
            | ExecutionStatus::Running
            | ExecutionStatus::WaitingApproval => {
                return Ok(DurableCompletion::Pending);
            }
            ExecutionStatus::Completed => {
                execution_result(status.as_str(), &pipeline_name, outputs_json, None, prompt)
            }
            ExecutionStatus::Failed => {
                let error = match failure_error
                    .or_else(|| stored_error(outputs_json.as_ref()).map(str::to_owned))
                {
                    Some(error) => error,
                    None => self.failed_steps_error(completion_id).await?,
                };
                execution_result(status.as_str(), &pipeline_name, None, Some(&error), prompt)
            }
            ExecutionStatus::Cancelled => {
                execution_result(status.as_str(), &pipeline_name, None, None, prompt)
            }
            ExecutionStatus::Interrupted => execution_result(
                status.as_str(),
                &pipeline_name,
                None,
                Some(INTERRUPTED),
                prompt,
            ),
        };
        Ok(DurableCompletion::Settled(Value::Object(result)))
    }

    /// The error the executor raised for a run whose steps all ran but some failed. Its
    /// failure handler could not store it, because the row was already failed.
    async fn failed_steps_error(&self, completion_id: Uuid) -> Result<String, DomainError> {
        let failed = self.executions.get_failed_steps(completion_id).await?;
        if failed.is_empty() {
            return Ok(FAILED.to_owned());
        }
        // The same order as the executor's own text, which reads these rows the same way.
        let ids: Vec<&str> = failed.iter().map(|step| step.step_id.as_str()).collect();
        Ok(format!("Pipeline has failed steps: {}", ids.join(", ")))
    }
}

impl CompletionRead for CompletionReads {
    fn read(&self, completion_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async move {
            let mut failed = false;
            match RunOutcomes(&self.pool).read(completion_id).await {
                Ok(DurableCompletion::Missing) => {}
                Ok(answer) => return Ok(answer),
                Err(CompletionUnread) => failed = true,
            }
            match self.execution(completion_id).await {
                Ok(DurableCompletion::Missing) => {}
                Ok(answer) => return Ok(answer),
                Err(_) => failed = true,
            }
            match self.expansions.read(completion_id).await {
                Ok(DurableCompletion::Missing) => {}
                Ok(answer) => return Ok(answer),
                Err(CompletionUnread) => failed = true,
            }
            if failed {
                Err(CompletionUnread)
            } else {
                Ok(DurableCompletion::Missing)
            }
        })
    }
}

/// The result of a run's ending, as its waiters and subscribers get it. The durable read and
/// the delivery both build it here, so that the two cannot differ.
pub(super) fn execution_result(
    status: &str,
    pipeline_name: &str,
    outputs: Option<Value>,
    error: Option<&str>,
    continuation_prompt: Option<&str>,
) -> Map<String, Value> {
    let mut result = Map::new();
    result.insert("status".to_owned(), Value::String(status.to_owned()));
    result.insert(
        "pipeline_name".to_owned(),
        Value::String(pipeline_name.to_owned()),
    );
    if let Some(outputs) = outputs {
        result.insert("outputs".to_owned(), outputs);
    }
    if let Some(error) = error {
        result.insert("error".to_owned(), Value::String(error.to_owned()));
    }
    if let Some(prompt) = continuation_prompt.filter(|prompt| !prompt.is_empty()) {
        result.insert(
            "continuation_prompt".to_owned(),
            Value::String(prompt.to_owned()),
        );
    }
    result
}

/// The error a failed run stored as its only output, read only when the row carries no
/// failure marker (a Python-written row).
///
/// Known divergence for those rows: a run whose failed steps leave one string output named
/// `error` stores the same shape, so this read reports that output while the live
/// notification reports the failed steps. Native rows carry the marker, which is read first.
fn stored_error(outputs: Option<&Value>) -> Option<&str> {
    let outputs = outputs?.as_object()?;
    if outputs.len() != 1 {
        return None;
    }
    outputs.get("error")?.as_str()
}
