//! The `invoke_pipeline` handler: a child run under the parent's session and settings epoch.
//!
//! Mirrors `_execute_nested_pipeline` (`pipeline_executor_steps.py:264-345`).

use serde_json::{Map, Value, json};

use super::context::{python_str, python_type};
use super::host::PipelineLoader;
use super::{ExecError, ExecuteRequest, Executor, Run};
use crate::executions::ExecutionStatus;
use crate::render::Context;

impl Executor {
    /// Run the referenced pipeline as a child of `run`. A missing loader fails the step
    /// unwrapped; approvals and guard refusals pass through; every other failure becomes
    /// the step output `{"pipeline": name, "error": text}`.
    pub(super) async fn run_nested(
        &self,
        reference: &Value,
        context: &Context,
        run: &Run<'_>,
    ) -> Result<Value, ExecError> {
        let (name, arguments) = match reference {
            Value::Object(fields) => (
                fields.get("name").map_or_else(String::new, text),
                fields
                    .get("arguments")
                    .filter(|arguments| !arguments.is_null()),
            ),
            other => (text(other), None),
        };
        let Some(loader) = self.loader.as_deref() else {
            return Err(ExecError::Runtime(
                "No loader configured for nested pipeline execution".to_owned(),
            ));
        };
        match self
            .invoke_child(loader, &name, arguments, context, run)
            .await
        {
            Ok(output) => Ok(output),
            Err(error @ (ExecError::ApprovalRequired(_) | ExecError::StepRefusal(_))) => Err(error),
            Err(error) => Ok(json!({"pipeline": name, "error": error.to_string()})),
        }
    }

    async fn invoke_child(
        &self,
        loader: &dyn PipelineLoader,
        name: &str,
        arguments: Option<&Value>,
        context: &Context,
        run: &Run<'_>,
    ) -> Result<Value, ExecError> {
        let pipeline = loader
            .load_pipeline(name, run.project_id)
            .await
            .map_err(ExecError::Host)?
            .ok_or_else(|| ExecError::Runtime(format!("Pipeline '{name}' not found")))?;
        let inputs = match arguments {
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(other) => {
                return Err(ExecError::Host(format!(
                    "'{}' object is not a mapping",
                    python_type(other)
                )));
            }
            None => context
                .get("inputs")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(Map::new),
        };
        let request = ExecuteRequest {
            pipeline,
            inputs,
            project_id: run.project_id,
            execution_id: None,
            session_id: run.sessions.pipeline,
            depth: run.depth + 1,
            pipeline_stack: run.stack.clone(),
            parent_session_id: run.sessions.parent,
            parent_execution_id: Some(run.execution.id),
            launcher: run.launcher.clone(),
        };
        let child = self.run(request, run.epoch).await?;
        if child.status != ExecutionStatus::Completed {
            return Err(ExecError::Runtime(format!(
                "Nested pipeline '{name}' finished with status {}",
                child.status.as_str()
            )));
        }
        let mut output = json!({
            "pipeline": name,
            "execution_id": child.id.to_string(),
            "status": child.status.as_str(),
        });
        if let Some(outputs) = child.outputs_json {
            output["output"] = outputs;
        }
        Ok(output)
    }
}

/// A pipeline name as Python formats it into the lookup and its errors.
fn text(value: &Value) -> String {
    match value {
        Value::String(name) => name.clone(),
        other => python_str(other),
    }
}
