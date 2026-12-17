//! The step loop: replay, conditions, the approval gate, dispatch, output classification,
//! the failed-steps safety net and completion.
//!
//! Mirrors `pipeline_executor.py:421-802` and `_execute_step`
//! (`pipeline_executor_steps.py:45-176`).

use std::collections::HashMap;

use gobby_runtime::pystr;
use serde_json::{Map, Value, json};

use super::context::step_invocation_id;
use super::context::{ContextSeed, python_str, python_type, truthy};
use super::exec::run_exec_step;
use super::prompt::run_prompt_step;
use super::{ExecError, Executor, Run, fields, python_json};
use crate::executions::{ExecutionStatus, PipelineExecution, StepStatus, StepUpdate};
use crate::render::{Context, build_outputs};

impl Executor {
    /// Everything after the run is RUNNING: `pipeline_started`, the child session, the
    /// context, step replay and execution, and the completion path.
    pub(super) async fn drive(&self, run: &mut Run<'_>) -> Result<PipelineExecution, ExecError> {
        let execution_id = run.execution.id;
        let step_list: &[Value] = run
            .pipeline
            .get("steps")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let started = fields([
            ("pipeline_name", Value::String(run.name.clone())),
            ("inputs", Value::Object(run.inputs.clone())),
            ("step_count", json!(step_list.len())),
        ]);
        self.emit("pipeline_started", execution_id, started).await;
        run.sessions = self
            .setup_sessions(
                &run.execution,
                run.session_id,
                run.parent_session_id,
                run.depth,
                run.prior.is_some(),
                run.project_id,
            )
            .await;
        let mut context = self
            .build_context(ContextSeed {
                pipeline: run.pipeline,
                inputs: &run.inputs,
                project_id: run.project_id,
                sessions: &run.sessions,
            })
            .await;
        let mut existing = self.store.get_steps_for_execution(execution_id).await?;
        if run.prior == Some(ExecutionStatus::Failed)
            && let Some(first) = existing.first().map(|step| step.step_id.clone())
        {
            self.store.reset_steps_from(execution_id, &first).await?;
            existing = self.store.get_steps_for_execution(execution_id).await?;
        }
        let mut existing: HashMap<String, _> = existing
            .into_iter()
            .map(|step| (step.step_id.clone(), step))
            .collect();

        for step in step_list {
            let step_id = step_id(step);
            context.insert(
                "invocation_id".to_owned(),
                Value::String(step_invocation_id(execution_id, &step_id).to_string()),
            );
            if let Some(cancelled) = self.cancelled(execution_id).await? {
                self.close_pipeline_session(run.sessions.pipeline, run.sessions.caller)
                    .await;
                return Ok(cancelled);
            }
            let mut step_execution = match existing.remove(&step_id) {
                Some(row) if row.status == StepStatus::Completed => {
                    let output = row.output_json.unwrap_or(Value::Null);
                    record_output(&mut context, &step_id, output);
                    continue;
                }
                Some(row) if row.status == StepStatus::Skipped => {
                    record_output(&mut context, &step_id, Value::Null);
                    continue;
                }
                Some(row) => row,
                None => {
                    let input_json = python_json(&public_context(&context));
                    self.store
                        .create_step_execution(execution_id, &step_id, Some(&input_json))
                        .await?
                }
            };
            let runs = self
                .renderer
                .should_run_step(step, &context)
                .map_err(|failure| ExecError::Invalid(failure.to_string()))?;
            if !runs {
                self.set_step_status(step_execution.id, StepStatus::Skipped)
                    .await?;
                let skipped = fields([
                    ("step_id", Value::String(step_id.clone())),
                    ("step_name", Value::String(step_id.clone())),
                    ("reason", Value::String("condition not met".to_owned())),
                ]);
                self.emit("step_skipped", execution_id, skipped).await;
                record_output(&mut context, &step_id, Value::Null);
                run.running_step = None;
                continue;
            }
            self.set_step_status(step_execution.id, StepStatus::Running)
                .await?;
            step_execution.status = StepStatus::Running;
            run.running_step = Some(step_execution.id);
            let started = fields([
                ("step_id", Value::String(step_id.clone())),
                ("step_name", Value::String(step_id.clone())),
            ]);
            self.emit("step_started", execution_id, started).await;
            // The gate runs before anything the step does, render included.
            self.approvals
                .check(step, &run.execution, &step_execution, run.pipeline)
                .await?;
            let output = self.execute_step(step, &context, run).await?;
            if let Some(cancelled) = self.cancelled(execution_id).await? {
                run.running_step = None;
                self.close_pipeline_session(run.sessions.pipeline, run.sessions.caller)
                    .await;
                return Ok(cancelled);
            }
            let output = self
                .classify(&step_id, output, step_execution.id, &mut context)
                .await?;
            record_output(&mut context, &step_id, output.clone());
            let output_json = (!output.is_null()).then(|| python_json(&output));
            let update = StepUpdate {
                status: Some(StepStatus::Completed),
                output_json: output_json.as_deref(),
                ..StepUpdate::default()
            };
            self.store
                .update_step_execution(step_execution.id, update)
                .await?;
            run.running_step = None;
            let completed = fields([
                ("step_id", Value::String(step_id.clone())),
                ("step_name", Value::String(step_id)),
                ("output", output),
            ]);
            self.emit("step_completed", execution_id, completed).await;
        }

        if let Some(cancelled) = self.cancelled(execution_id).await? {
            self.close_pipeline_session(run.sessions.pipeline, run.sessions.caller)
                .await;
            return Ok(cancelled);
        }
        let failed = self.store.get_failed_steps(execution_id).await?;
        if !failed.is_empty() {
            let outputs = self.outputs(run, &context)?;
            self.store
                .update_execution_status(
                    execution_id,
                    ExecutionStatus::Failed,
                    None,
                    Some(&python_json(&Value::Object(outputs))),
                )
                .await?;
            let ids: Vec<&str> = failed.iter().map(|step| step.step_id.as_str()).collect();
            return Err(ExecError::StepFailed(format!(
                "Pipeline has failed steps: {}",
                ids.join(", ")
            )));
        }
        let outputs = self.outputs(run, &context)?;
        let outputs_json = python_json(&Value::Object(outputs.clone()));
        if let Some(completed) = self
            .store
            .update_execution_status(
                execution_id,
                ExecutionStatus::Completed,
                None,
                Some(&outputs_json),
            )
            .await?
        {
            run.execution = completed;
        }
        if let Some(delivery) = &self.delivery {
            delivery
                .webhook_completed(&run.execution, run.pipeline)
                .await;
        }
        let completed = fields([
            ("pipeline_name", Value::String(run.name.clone())),
            ("outputs", Value::Object(outputs.clone())),
        ]);
        self.emit("pipeline_completed", execution_id, completed)
            .await;
        if let Some(delivery) = &self.delivery {
            delivery
                .notify_completion(execution_id, "completed", &run.name, Some(&outputs), None)
                .await;
        }
        self.close_pipeline_session(run.sessions.pipeline, run.sessions.caller)
            .await;
        Ok(run.execution.clone())
    }

    async fn set_step_status(&self, step: i32, status: StepStatus) -> Result<(), ExecError> {
        let update = StepUpdate {
            status: Some(status),
            ..StepUpdate::default()
        };
        self.store.update_step_execution(step, update).await?;
        Ok(())
    }

    /// `_build_outputs`; a failure is Python's `ValueError` from the renderer.
    fn outputs(&self, run: &Run<'_>, context: &Context) -> Result<Map<String, Value>, ExecError> {
        build_outputs(&self.renderer, run.pipeline, context)
            .map_err(|failure| ExecError::Invalid(failure.to_string()))
    }

    /// Fail the step on a non-zero `exit_code` or a non-null `error`, then merge a JSON
    /// object printed on `stdout` into the output (`pipeline_executor.py:685-724`).
    async fn classify(
        &self,
        step_id: &str,
        mut output: Value,
        step_execution: i32,
        context: &mut Context,
    ) -> Result<Value, ExecError> {
        let Value::Object(fields) = &output else {
            return Ok(output);
        };
        if let Some(code) = fields
            .get("exit_code")
            .filter(|code| differs_from_zero(code))
        {
            let message = ["stderr", "stdout"]
                .iter()
                .filter_map(|key| fields.get(*key))
                .find(|value| truthy(value))
                .map_or_else(|| "Unknown error".to_owned(), python_str);
            let code = python_str(code);
            let error = format!("Exit code {code}: {message}");
            self.fail_step(step_id, &output, step_execution, &error, context)
                .await?;
            return Err(ExecError::StepFailed(format!(
                "Step '{step_id}' failed with exit code {code}: {message}"
            )));
        }
        if let Some(error) = fields.get("error").filter(|error| !error.is_null()) {
            let message = python_str(error);
            self.fail_step(step_id, &output, step_execution, &message, context)
                .await?;
            return Err(ExecError::StepFailed(format!(
                "Step '{step_id}' failed: {message}"
            )));
        }
        let parsed = match fields.get("stdout") {
            None => None,
            Some(Value::String(stdout)) => serde_json::from_str::<Value>(pystr::strip(stdout)).ok(),
            Some(other) => {
                return Err(ExecError::Host(format!(
                    "'{}' object has no attribute 'strip'",
                    python_type(other)
                )));
            }
        };
        if let (Some(Value::Object(parsed)), Value::Object(fields)) = (parsed, &mut output) {
            for (key, value) in parsed {
                fields.insert(key, value);
            }
        }
        Ok(output)
    }

    /// Record a failed step's output in the context and on its row.
    async fn fail_step(
        &self,
        step_id: &str,
        output: &Value,
        step_execution: i32,
        error: &str,
        context: &mut Context,
    ) -> Result<(), ExecError> {
        record_output(context, step_id, output.clone());
        let output_json = python_json(output);
        let update = StepUpdate {
            status: Some(StepStatus::Failed),
            output_json: Some(&output_json),
            error: Some(error),
            ..StepUpdate::default()
        };
        self.store
            .update_step_execution(step_execution, update)
            .await?;
        Ok(())
    }

    /// Render the step and run its handler, chosen by the unrendered step's truthy field in
    /// the order wait, exec, prompt, invoke_pipeline, mcp (`pipeline_executor_steps.py:45-124`).
    async fn execute_step(
        &self,
        step: &Value,
        context: &Context,
        run: &Run<'_>,
    ) -> Result<Value, ExecError> {
        let rendered = self
            .renderer
            .render_step(step, context)
            .map_err(|failure| ExecError::Invalid(failure.to_string()))?;
        let set = |field: &str| step.get(field).is_some_and(truthy);
        if set("wait") {
            return Err(wait_refusal(&rendered));
        }
        if set("exec") {
            let command = rendered.get("exec").and_then(Value::as_str).unwrap_or("");
            let timeout = rendered.get("timeout_seconds").and_then(Value::as_f64);
            return Ok(run_exec_step(self.runner.as_ref(), command, timeout).await);
        }
        if set("prompt") {
            let prompt = rendered.get("prompt").and_then(Value::as_str).unwrap_or("");
            let runner = self.prompts.as_ref().and_then(|source| source());
            return run_prompt_step(runner.as_deref(), prompt, &run.epoch.prompt_step).await;
        }
        if set("invoke_pipeline") {
            let reference = rendered.get("invoke_pipeline").unwrap_or(&Value::Null);
            return self.run_nested(reference, context, run).await;
        }
        if step.get("mcp").is_some_and(|mcp| !mcp.is_null()) {
            return Err(ExecError::Runtime(format!(
                "MCP step {} requires tool_proxy_getter but none configured",
                step_id(&rendered)
            )));
        }
        Ok(Value::Null)
    }
}

/// `_execute_wait_step` without a completion registry (`pipeline_executor_steps.py:126-155`):
/// a missing `completion_id` is refused first, then the missing registry. Python appends the
/// rendered wait object to the first text; here it stays fixed, so no rendered value is stored.
fn wait_refusal(rendered: &Value) -> ExecError {
    let wait = rendered.get("wait").unwrap_or(&Value::Null);
    if !wait.get("completion_id").is_some_and(truthy) {
        return ExecError::Invalid("wait step requires completion_id".to_owned());
    }
    ExecError::Runtime(format!(
        "wait step '{}' requires a completion_registry but none is configured on the \
         PipelineExecutor",
        step_id(rendered)
    ))
}

/// `context["steps"][step_id] = {"output": output}`.
fn record_output(context: &mut Context, step_id: &str, output: Value) {
    if let Some(Value::Object(steps)) = context.get_mut("steps") {
        steps.insert(step_id.to_owned(), json!({"output": output}));
    }
}

/// The context without underscore keys: a step row's `input_json`.
fn public_context(context: &Context) -> Value {
    Value::Object(
        context
            .iter()
            .filter(|(key, _)| !key.starts_with('_'))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

fn step_id(step: &Value) -> String {
    match step.get("id") {
        Some(Value::String(id)) => id.clone(),
        Some(other) => python_str(other),
        None => "None".to_owned(),
    }
}

/// Python `value != 0` for a JSON value.
fn differs_from_zero(value: &Value) -> bool {
    match value {
        Value::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(int), _) => int != 0,
            (None, Some(uint)) => uint != 0,
            (None, None) => number.as_f64().is_none_or(|float| float != 0.0),
        },
        Value::Bool(flag) => *flag,
        _ => true,
    }
}
