//! Executor step handling: conditions, rendering, dispatch, output classification, the
//! approval-gate seam, the failed-steps safety net and the failure handler's writes. Pinned
//! to `src/gobby/workflows/pipeline_executor.py:612-765, 815-860`,
//! `src/gobby/workflows/pipeline_executor_steps.py:45-124` and the Python tests
//! `tests/workflows/test_pipeline_executor_core.py:488-851`,
//! `test_pipeline_executor_errors.py:90`, `test_pipeline_executor_conditions.py:164`,
//! `test_pipeline_guard_refusal.py:73` and the corpus
//! `tests/contracts/pipeline_execution/runtime.json` (`resume.failed_database`). Expected
//! values were checked against live Python over in-memory fakes (`p3probe/probe_lifecycle.py`,
//! `probe_handlers.py`).

mod executor_support;

use std::sync::Arc;

use gobby_pipelines::executions::{ExecutionStatus, ExecutionStore, StepStatus, StepUpdate};
use gobby_pipelines::executor::{
    ExecuteRequest, Executor, PipelineConfig, PromptFailure, PromptRunner, step_invocation_id,
};
use serde_json::{Value, json};

use executor_support::{
    Events, Fixture, Gate, Hook, PROJECT, Prompt, Reply, Runner, SYSTEM, exit, object, outcome,
    pipeline, renderer, row, summary,
};

fn request(definition: Value) -> ExecuteRequest {
    ExecuteRequest::new(
        definition,
        object(json!({})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    )
}

fn one_step(step: Value) -> Value {
    pipeline(json!({"name": "synthetic-alpha", "steps": [step]}))
}

/// The only execution row's id; nil when there is none.
fn only_id(fx: &Fixture) -> uuid::Uuid {
    fx.executions()
        .first()
        .map(|execution| execution.id)
        .unwrap_or_default()
}

/// pipeline_executor.py:626-647; test_pipeline_executor_conditions.py:164: a false condition
/// skips the step without running it, and later steps still run.
#[test]
fn false_condition_skips_step_without_running_it() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {"label": {"default": "x"}},
        "steps": [
            {"id": "skipme", "condition": "inputs.label == 'never'", "exec": "tool never"},
            {"id": "after", "exec": "tool after"},
        ],
    }));
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool after"]);
    let steps = fx.steps(only_id(&fx));
    assert_eq!(
        summary(&steps),
        vec![
            row("skipme", "skipped", None),
            row("after", "completed", None)
        ]
    );
    assert_eq!(steps[0].output_json, None);
    assert_eq!(steps[0].started_at, None);
}

/// pipeline_executor.py:718-745, 768-776; test_pipeline_executor_core.py:511: JSON object
/// stdout merges into the output, which feeds the pipeline outputs.
#[test]
fn json_stdout_merges_into_output_and_outputs() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [{"id": "first", "exec": "tool one"}],
        "outputs": {"merged": "${{ steps.first.output.merged }}", "ref": "$first.output.stdout"},
    }));
    let stdout = "{\"merged\": 1, \"exit_code\": 0}\n";
    let runner = Runner::with(&[("tool one", exit(0, stdout, ""))]);
    let executor = fx.executor(runner, Gate::open());
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(outcome(&result), "ok:completed");
    let id = only_id(&fx);
    assert_eq!(
        fx.steps(id)[0].output_json,
        Some(json!({"stdout": stdout, "stderr": "", "exit_code": 0, "merged": 1}))
    );
    assert_eq!(
        fx.execution(id).and_then(|row| row.outputs_json),
        Some(json!({"merged": 1, "ref": stdout}))
    );
}

/// pipeline_executor.py:685-724: the merge runs after the failure checks, so stdout can
/// overwrite `exit_code` on a successful step (probe `merge`).
#[test]
fn stdout_merge_runs_after_failure_checks() {
    let Some(fx) = Fixture::new() else { return };
    let stdout = r#"{"exit_code": 5, "k": "v"}"#;
    let runner = Runner::with(&[("tool one", exit(0, stdout, ""))]);
    let executor = fx.executor(runner, Gate::open());
    let result = fx.run(executor.execute(request(one_step(
        json!({"id": "first", "exec": "tool one"}),
    ))));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(
        fx.steps(only_id(&fx))[0].output_json,
        Some(json!({"stdout": stdout, "stderr": "", "exit_code": 5, "k": "v"}))
    );
}

/// pipeline_executor.py:685-702, 838-860 (trap T2); test_pipeline_executor_errors.py:90;
/// runtime.json `resume.failed_database`: the handler overwrites the step's `Exit code N`
/// error with the raised text and keeps its output; later steps never get a row.
#[test]
fn nonzero_exit_fails_step_and_run_with_raised_text() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "second", "exec": "tool two"},
        ],
    }));
    let runner = Runner::with(&[("tool one", exit(7, "out", "bad thing"))]);
    let executor = fx.executor(runner.clone(), Gate::open());
    let result = fx.run(executor.execute(request(definition)));
    let error = "Step 'first' failed with exit code 7: bad thing";
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    let id = only_id(&fx);
    let steps = fx.steps(id);
    assert_eq!(summary(&steps), vec![row("first", "failed", Some(error))]);
    assert_eq!(
        steps[0].output_json,
        Some(json!({"stdout": "out", "stderr": "bad thing", "exit_code": 7}))
    );
    let stored = fx.execution(id).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::Failed);
    assert_eq!(stored.outputs_json, Some(json!({"error": error})));
    assert_eq!(runner.commands(), vec!["tool one"]);
}

/// pipeline_executor.py:687-691: the message is stderr, else stdout, else `Unknown error`;
/// a signal is a negative exit code.
#[test]
fn exit_failure_message_falls_back_to_stdout_then_unknown() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::with(&[
        ("tool out", exit(2, "only stdout", "")),
        ("tool silent", exit(3, "", "")),
        ("tool killed", Reply::Signal(9)),
    ]);
    let executor = fx.executor(runner, Gate::open());
    let texts: Vec<String> = ["tool out", "tool silent", "tool killed"]
        .into_iter()
        .map(|command| {
            let definition = one_step(json!({"id": "first", "exec": command}));
            outcome(&fx.run(executor.execute(request(definition))))
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            "err:StepFailed:Step 'first' failed with exit code 2: only stdout",
            "err:StepFailed:Step 'first' failed with exit code 3: Unknown error",
            "err:StepFailed:Step 'first' failed with exit code -9: Unknown error",
        ]
    );
}

/// pipeline_executor_steps.py:53-65, 117-119 (trap T5): dispatch tests the unrendered step,
/// so `exec: ""` runs nothing and completes with a null output.
#[test]
fn blank_exec_completes_without_running() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::new();
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_events(events.clone());
    let result = fx.run(executor.execute(request(one_step(json!({"id": "blank", "exec": ""})))));
    assert_eq!(outcome(&result), "ok:completed");
    assert!(runner.commands().is_empty());
    let steps = fx.steps(only_id(&fx));
    assert_eq!(summary(&steps), vec![row("blank", "completed", None)]);
    assert_eq!(steps[0].output_json, None);
    assert!(events.payloads().contains(&(
        "step_completed".to_owned(),
        json!({"step_id": "blank", "step_name": "blank", "output": null})
    )));
}

/// pipeline_executor_steps.py:87-95 (trap T5): a template that renders empty reaches the
/// handler, which reports `Empty command`.
#[test]
fn rendered_empty_exec_fails_with_empty_command() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {"cmd": {"type": "string", "default": ""}},
        "steps": [{"id": "rendered", "exec": "${{ inputs.cmd }}"}],
    }));
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let result = fx.run(executor.execute(request(definition)));
    let error = "Step 'rendered' failed with exit code 1: Empty command";
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    assert!(runner.commands().is_empty());
    let steps = fx.steps(only_id(&fx));
    assert_eq!(
        summary(&steps),
        vec![row("rendered", "failed", Some(error))]
    );
    assert_eq!(
        steps[0].output_json,
        Some(json!({"stdout": "", "stderr": "Empty command", "exit_code": 1}))
    );
}

/// pipeline_executor_steps.py:73, renderer.py:222-223: a render failure fails the step and
/// the run with the `Failed to render step` text. Only the prefix is pinned: pair 2 keeps
/// template engine details out of errors.
#[test]
fn render_failure_fails_step_with_render_prefix() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let definition = one_step(json!({"id": "broken", "exec": "tool ${{ inputs.nope }}"}));
    let result = fx.run(executor.execute(request(definition)));
    let text = outcome(&result);
    assert!(
        text.starts_with("err:Invalid:Failed to render step broken: "),
        "{text}"
    );
    let error = text.trim_start_matches("err:Invalid:");
    let id = only_id(&fx);
    assert_eq!(
        summary(&fx.steps(id)),
        vec![row("broken", "failed", Some(error))]
    );
    assert_eq!(
        fx.execution(id).and_then(|row| row.outputs_json),
        Some(json!({"error": error}))
    );
    assert!(runner.commands().is_empty());
}

/// pipeline_executor_steps.py:87-95; test_pipeline_executor_core.py:541, 572: a rendered
/// timeout reaches the runner as a float, and no timeout keeps the handler default.
#[test]
fn rendered_timeouts_reach_the_runner() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {"limit": {"default": 5}},
        "steps": [
            {"id": "a", "exec": "tool a", "timeout_seconds": "${{ inputs.limit }}"},
            {"id": "b", "exec": "tool b"},
            {"id": "third", "exec": "tool third", "timeout_seconds": 7},
        ],
    }));
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.timeouts(), vec![5.0, 300.0, 7.0]);
}

/// test_pipeline_executor_core.py:605: an invalid rendered timeout is a render failure.
/// Python's text is a multi-line pydantic error; the prefix and the validator message are
/// common to both.
#[test]
fn invalid_rendered_timeout_fails_the_step() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {"limit": {"default": 0}},
        "steps": [{"id": "a", "exec": "tool a", "timeout_seconds": "${{ inputs.limit }}"}],
    }));
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let text = outcome(&fx.run(executor.execute(request(definition))));
    assert!(
        text.starts_with("err:Invalid:Failed to render step a: "),
        "{text}"
    );
    assert!(
        text.contains("timeout_seconds must be greater than 0"),
        "{text}"
    );
    assert!(runner.commands().is_empty());
}

/// handlers.py:205-206, pipeline_executor.py:705-715, 838-848: without an LLM service the
/// step output carries the error and the step fails with the prefixed text.
#[test]
fn prompt_without_runner_fails_with_prefixed_error() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let result = fx.run(executor.execute(request(one_step(json!({"id": "ask", "prompt": "hi"})))));
    let missing = "prompt step requires llm_service but none configured";
    let error = format!("Step 'ask' failed: {missing}");
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    let steps = fx.steps(only_id(&fx));
    assert_eq!(summary(&steps), vec![row("ask", "failed", Some(&error))]);
    assert_eq!(steps[0].output_json, Some(json!({"error": missing})));
}

/// pipeline_executor_steps.py:96-103; test_pipeline_executor_core.py:823, 851: the prompt
/// renders, the run's settings epoch supplies the feature settings, and the LLM service is
/// resolved at the step.
#[test]
fn prompt_uses_config_epoch_and_current_runner() {
    let Some(fx) = Fixture::new() else { return };
    let prompt = Prompt::replying(Ok("synthetic answer".to_owned()));
    let current: Arc<dyn PromptRunner> = prompt.clone();
    let settings = PipelineConfig {
        nesting_depth_limit: 10,
        prompt_step: json!({"feature": "synthetic-feature"}),
    };
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_config_source(Arc::new(move || settings.clone()))
        .with_prompt_runners(Arc::new(move || Some(Arc::clone(&current))));
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {"topic": {"default": "parsers"}},
        "steps": [{"id": "ask", "prompt": "about ${{ inputs.topic }}"}],
    }));
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(
        prompt.calls(),
        vec![(
            json!({"feature": "synthetic-feature"}),
            "about parsers".to_owned(),
            "workflows.pipeline.prompt_step".to_owned()
        )]
    );
    assert_eq!(
        fx.steps(only_id(&fx))[0].output_json,
        Some(json!({"response": "synthetic answer"}))
    );
}

/// handlers.py:208-221, pipeline_executor.py:819-860 (probe `prompt-exec-other`): an
/// unhandled LLM failure fails the step and run with its own text and no output.
#[test]
fn prompt_other_failure_fails_unprefixed() {
    let Some(fx) = Fixture::new() else { return };
    let prompt = Prompt::replying(Err(PromptFailure::Other(
        "synthetic other failure".to_owned(),
    )));
    let current: Arc<dyn PromptRunner> = prompt;
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_prompt_runners(Arc::new(move || Some(Arc::clone(&current))));
    let result = fx.run(executor.execute(request(one_step(json!({"id": "ask", "prompt": "hi"})))));
    assert_eq!(outcome(&result), "err:Host:synthetic other failure");
    let steps = fx.steps(only_id(&fx));
    assert_eq!(
        summary(&steps),
        vec![row("ask", "failed", Some("synthetic other failure"))]
    );
    assert_eq!(steps[0].output_json, None);
}

/// pipeline_executor.py:753-765, 856-860 (trap T3): a failed step row the loop did not
/// raise for fails the run; the FAILED write with the built outputs comes first, so the
/// handler's `{"error": ...}` write is a no-op against the terminal row.
#[test]
fn safety_net_fails_run_and_keeps_built_outputs() {
    let Some(fx) = Fixture::new() else { return };
    let pool = fx.pool();
    let ghost: Hook = Arc::new(move |execution_id| {
        let store = ExecutionStore::new(Arc::clone(&pool), Some(PROJECT));
        Box::pin(async move {
            let step = store
                .create_step_execution(execution_id, "ghost", None)
                .await
                .expect("create ghost step");
            store
                .update_step_execution(
                    step.id,
                    StepUpdate {
                        status: Some(StepStatus::Failed),
                        ..StepUpdate::default()
                    },
                )
                .await
                .expect("fail ghost step");
        })
    });
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [{"id": "first", "exec": "tool one"}],
        "outputs": {"k": "v"},
    }));
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_events(Events::hooked("step_completed", ghost));
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(
        outcome(&result),
        "err:StepFailed:Pipeline has failed steps: ghost"
    );
    let id = only_id(&fx);
    let stored = fx.execution(id).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::Failed);
    assert_eq!(stored.outputs_json, Some(json!({"k": "v"})));
    assert_eq!(
        summary(&fx.steps(id)),
        vec![
            row("first", "completed", None),
            row("ghost", "failed", None)
        ]
    );
}

/// pipeline_executor.py:67-69, 576: each step renders with its own invocation id.
#[test]
fn invocation_id_renders_into_commands() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let definition = one_step(json!({"id": "first", "exec": "tool ${{ invocation_id }}"}));
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(outcome(&result), "ok:completed");
    let id = only_id(&fx);
    assert_eq!(
        runner.commands(),
        vec![format!("tool {}", step_invocation_id(id, "first"))]
    );
}

/// pipeline_executor.py:650-669: the gate sees each step after it goes RUNNING; skipped
/// steps never reach it.
#[test]
fn approval_gate_checks_each_running_step() {
    let Some(fx) = Fixture::new() else { return };
    let gate = Gate::open();
    let executor = fx.executor(Runner::new(), gate.clone());
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "skipme", "condition": "false", "exec": "tool never"},
            {"id": "second", "exec": "tool two"},
        ],
    }));
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(gate.checked(), vec!["first", "second"]);
}

/// pipeline_executor.py:815-817: ApprovalRequired passes through untouched: the run stays
/// RUNNING, the step stays RUNNING, and no `pipeline_failed` is emitted.
#[test]
fn approval_required_pauses_without_failing() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::new();
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::requiring_approval("second"))
        .with_events(events.clone());
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "second", "exec": "tool two"},
        ],
    }));
    let result = fx.run(executor.execute(request(definition)));
    let id = only_id(&fx);
    assert_eq!(
        outcome(&result),
        format!(
            "err:ApprovalRequired:Approval required for step 'second' in execution '{id}': \
             needs a human"
        )
    );
    assert_eq!(runner.commands(), vec!["tool one"]);
    assert_eq!(
        summary(&fx.steps(id)),
        vec![
            row("first", "completed", None),
            row("second", "running", None)
        ]
    );
    assert_eq!(
        fx.execution(id).map(|row| row.status),
        Some(ExecutionStatus::Running)
    );
    assert!(!events.names().contains(&"pipeline_failed".to_owned()));
}

/// pipeline_executor.py:827-860; test_pipeline_guard_refusal.py:73: a guard refusal fails
/// the step and the run with its raw text.
#[test]
fn step_refusal_fails_step_and_run_with_raw_text() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::refusing("first"));
    let result = fx.run(executor.execute(request(one_step(
        json!({"id": "first", "exec": "tool one"}),
    ))));
    assert_eq!(outcome(&result), "err:StepRefusal:guard said no");
    assert!(runner.commands().is_empty());
    let id = only_id(&fx);
    assert_eq!(
        summary(&fx.steps(id)),
        vec![row("first", "failed", Some("guard said no"))]
    );
    assert_eq!(
        fx.execution(id).and_then(|row| row.outputs_json),
        Some(json!({"error": "guard said no"}))
    );
}

/// handlers.py:152-199 through the executor (probe `timeout-exec`): a timed-out step fails
/// with the handler's text, `300s` by default and the float repr for a literal timeout.
#[test]
fn timed_out_step_fails_with_python_timeout_text() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::with(&[("tool a", Reply::TimedOut)]);
    let executor = fx.executor(runner, Gate::open());
    let texts: Vec<String> = [
        json!({"id": "a", "exec": "tool a"}),
        json!({"id": "a", "exec": "tool a", "timeout_seconds": 7}),
    ]
    .into_iter()
    .map(|step| outcome(&fx.run(executor.execute(request(one_step(step))))))
    .collect();
    assert_eq!(
        texts,
        vec![
            "err:StepFailed:Step 'a' failed with exit code -1: Command timed out after 300s",
            "err:StepFailed:Step 'a' failed with exit code -1: Command timed out after 7.0s",
        ]
    );
}

/// pipeline_executor_steps.py:84-86, 144-155 (probe `host hold`): without the completion
/// registry a later pair adds, a wait step fails the run with Python's RuntimeError text,
/// unprefixed.
#[test]
fn wait_step_without_completion_host_fails_unprefixed() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let definition = one_step(json!({"id": "hold", "wait": {"completion_id": "abc"}}));
    let result = fx.run(executor.execute(request(definition)));
    let error = "wait step 'hold' requires a completion_registry but none is configured on the \
                 PipelineExecutor";
    assert_eq!(outcome(&result), format!("err:Runtime:{error}"));
    let steps = fx.steps(only_id(&fx));
    assert_eq!(summary(&steps), vec![row("hold", "failed", Some(error))]);
    assert_eq!(steps[0].output_json, None);
}

/// pipeline_executor_steps.py:109-116, handlers.py:36-43 (probe `host tool`): without the
/// tool proxy a later pair adds, an MCP step fails the run with Python's RuntimeError text.
#[test]
fn mcp_step_without_tool_host_fails_unprefixed() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let definition =
        one_step(json!({"id": "tool", "mcp": {"server": "synthetic", "tool": "echo"}}));
    let result = fx.run(executor.execute(request(definition)));
    let error = "MCP step tool requires tool_proxy_getter but none configured";
    assert_eq!(outcome(&result), format!("err:Runtime:{error}"));
    assert_eq!(
        summary(&fx.steps(only_id(&fx))),
        vec![row("tool", "failed", Some(error))]
    );
}

/// renderer.py:420-422, pipeline_executor.py:612-626 (trap T4; probe `strict`): with strict
/// conditions a broken condition raises after the step row is created and before it runs,
/// so the row stays PENDING while the run fails.
#[test]
fn strict_condition_failure_leaves_step_pending() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let executor = Executor::new(
        fx.store(),
        renderer().with_strict_conditions(true),
        Gate::open(),
        runner.clone(),
        SYSTEM,
    );
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "broken", "condition": "inputs.missing.deeper == 1", "exec": "tool two"},
        ],
    }));
    let result = fx.run(executor.execute(request(definition)));
    let text = outcome(&result);
    assert!(
        text.starts_with("err:Invalid:Condition evaluation failed for step broken: "),
        "{text}"
    );
    assert_eq!(runner.commands(), vec!["tool one"]);
    let id = only_id(&fx);
    assert_eq!(
        summary(&fx.steps(id)),
        vec![
            row("first", "completed", None),
            row("broken", "pending", None)
        ]
    );
    let stored = fx.execution(id).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::Failed);
    assert_eq!(
        stored.outputs_json,
        Some(json!({"error": text.trim_start_matches("err:Invalid:")}))
    );
}

/// pipeline_executor.py:768-776, pipeline_executor_outputs.py:40-76 (probe `outputs-fail`): an
/// output that fails to build fails the run after every step completed; no step is touched.
#[test]
fn output_build_failure_fails_run_with_steps_completed() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [{"id": "first", "exec": "tool one"}],
        "outputs": {"bad": "${{ steps.nowhere.output.x }}"},
    }));
    let executor = fx.executor(Runner::new(), Gate::open());
    let result = fx.run(executor.execute(request(definition)));
    let text = outcome(&result);
    assert!(
        text.starts_with("err:Invalid:Invalid expression: "),
        "{text}"
    );
    let id = only_id(&fx);
    assert_eq!(
        summary(&fx.steps(id)),
        vec![row("first", "completed", None)]
    );
    let stored = fx.execution(id).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::Failed);
    assert_eq!(
        stored.outputs_json,
        Some(json!({"error": text.trim_start_matches("err:Invalid:")}))
    );
}
