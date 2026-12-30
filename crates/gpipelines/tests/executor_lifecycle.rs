//! Executor entry refusals, execution create and resume, step-row replay, cancellation
//! checkpoints, events and completion order. Pinned to
//! `src/gobby/workflows/pipeline_executor.py:304-892` and the Python tests
//! `tests/workflows/test_pipeline_executor_core.py`, `test_pipeline_executor_errors.py`,
//! `test_workflows_pipeline_resume.py`, `test_pipeline_executor_outputs.py:230-260` and the
//! recorded corpus `tests/contracts/pipeline_execution/runtime.json` (`success.*_database`).
//! Expected values were checked against live Python over in-memory fakes
//! (`p3probe/probe_lifecycle.py`).

mod executor_support;

use std::collections::BTreeSet;
use std::sync::Arc;

use gobby_pipelines::executions::{ExecutionStatus, StepStatus};
use gobby_pipelines::executor::{ExecuteRequest, step_invocation_id};
use serde_json::{Value, json};
use uuid::Uuid;

use executor_support::{
    CALLER, Delivery, Events, Fixture, Gate, Log, PROJECT, Runner, Sessions, cancel_hook, exit,
    object, outcome, pipeline, row, summary,
};

fn simple(name: &str) -> Value {
    pipeline(json!({"name": name, "steps": [{"id": "first", "exec": "tool one"}]}))
}

fn two_steps() -> Value {
    pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "second", "exec": "tool two"},
        ],
    }))
}

fn request(definition: Value) -> ExecuteRequest {
    ExecuteRequest::new(
        definition,
        object(json!({})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    )
}

/// pipeline_executor.py:331-332: raised before the `try`, so no row and no event.
#[test]
fn disabled_pipeline_is_refused_before_any_row() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::new();
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_events(events.clone());
    let mut definition = simple("synthetic-alpha");
    definition["enabled"] = json!(false);
    let result = fx.run(executor.execute(request(definition)));
    assert_eq!(
        outcome(&result),
        "err:Invalid:Pipeline 'synthetic-alpha' is disabled"
    );
    assert_eq!(fx.execution_count(), 0);
    assert!(events.names().is_empty());
}

/// pipeline_executor.py:350-356; test_pipeline_executor_errors.py:42.
#[test]
fn depth_limit_is_refused_before_any_row() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let mut call = request(simple("synthetic-alpha"));
    call.depth = 11;
    let result = fx.run(executor.execute(call));
    assert_eq!(
        outcome(&result),
        "err:Runtime:Pipeline nesting depth limit exceeded (11 > 10). Pipeline \
         'synthetic-alpha' would exceed maximum recursion depth."
    );
    assert_eq!(fx.execution_count(), 0);
}

/// pipeline_executor.py:358-369; test_pipeline_executor_errors.py:63: the stack prints as a
/// sorted Python list.
#[test]
fn cross_pipeline_cycle_is_refused_with_sorted_stack() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let mut call = request(simple("synthetic-alpha"));
    call.pipeline_stack =
        BTreeSet::from(["synthetic-beta".to_owned(), "synthetic-alpha".to_owned()]);
    let result = fx.run(executor.execute(call));
    assert_eq!(
        outcome(&result),
        "err:Runtime:Pipeline cycle detected: 'synthetic-alpha' is already in the call stack \
         ['synthetic-alpha', 'synthetic-beta']."
    );
    assert_eq!(fx.execution_count(), 0);
}

/// pipeline_executor.py:360-362: a stack holding only this pipeline is self-recursion,
/// bounded by the depth limit instead.
#[test]
fn self_recursion_on_the_stack_is_allowed() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let mut call = request(simple("synthetic-alpha"));
    call.pipeline_stack = BTreeSet::from(["synthetic-alpha".to_owned()]);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool one"]);
}

/// pipeline_executor.py:374-381; test_pipeline_executor_errors.py:19.
#[test]
fn missing_execution_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let executor = fx.executor(Runner::new(), Gate::open());
    let missing = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_dead);
    let mut call = request(simple("synthetic-alpha"));
    call.execution_id = Some(missing);
    let result = fx.run(executor.execute(call));
    assert_eq!(
        outcome(&result),
        format!("err:Invalid:Execution {missing} not found")
    );
    assert_eq!(fx.execution_count(), 0);
}

/// pipeline_executor.py:372-388, 819-892 (trap T1); test_workflows_pipeline_resume.py:251.
/// The refusal is raised with the execution bound, so the failure handler still runs: its
/// FAILED write is a no-op against the terminal row, but `pipeline_failed` is emitted.
#[test]
fn resuming_cancelled_execution_is_refused_and_still_emits_pipeline_failed() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.seed_execution("synthetic-alpha", ExecutionStatus::Cancelled);
    let events = Events::new();
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_events(events.clone());
    let mut call = request(simple("synthetic-alpha"));
    call.execution_id = Some(id);
    let result = fx.run(executor.execute(call));
    let text = format!(
        "Cannot resume execution {id}: status is cancelled (terminal). Start a new execution \
         instead."
    );
    assert_eq!(outcome(&result), format!("err:Invalid:{text}"));
    assert_eq!(
        events.payloads(),
        vec![(
            "pipeline_failed".to_owned(),
            json!({"pipeline_name": "synthetic-alpha", "error": text})
        )]
    );
    assert_eq!(events.execution_ids(), vec![id]);
    let stored = fx.execution(id).expect("seeded row");
    assert_eq!(stored.status, ExecutionStatus::Cancelled);
    assert_eq!(stored.outputs_json, None);
    assert!(runner.commands().is_empty());
}

/// pipeline_executor.py:374-388, 819-892 (trap T1); test_workflows_pipeline_resume.py:287.
#[test]
fn resuming_completed_execution_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.seed_execution("synthetic-alpha", ExecutionStatus::Completed);
    let events = Events::new();
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_events(events.clone());
    let mut call = request(simple("synthetic-alpha"));
    call.execution_id = Some(id);
    let result = fx.run(executor.execute(call));
    let text = format!(
        "Cannot resume execution {id}: status is completed (terminal). Start a new execution \
         instead."
    );
    assert_eq!(outcome(&result), format!("err:Invalid:{text}"));
    assert_eq!(
        events.payloads(),
        vec![(
            "pipeline_failed".to_owned(),
            json!({"pipeline_name": "synthetic-alpha", "error": text})
        )]
    );
    assert_eq!(
        fx.execution(id).map(|row| row.status),
        Some(ExecutionStatus::Completed)
    );
}

/// pipeline_executor.py:176-197, 389-417, 768-776; test_pipeline_executor_core.py:98, 250;
/// runtime.json `success.http_database.execution`.
#[test]
fn new_run_records_snapshot_inputs_and_completion() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {"label": {"type": "string", "default": "fallback"}},
        "steps": [{"id": "first", "exec": "tool ${{ inputs.label }}"}],
        "outputs": {"result": "${{ steps.first.output.stdout }}"},
    }));
    let runner = Runner::with(&[("tool label-x", exit(0, "done", ""))]);
    let executor = fx.executor(runner, Gate::open());
    let mut call = ExecuteRequest::new(
        definition.clone(),
        object(json!({"label": "label-x"})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    );
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    let rows = fx.executions();
    assert_eq!(rows.len(), 1);
    let stored = &rows[0];
    assert_eq!(result.ok().map(|execution| execution.id), Some(stored.id));
    assert_eq!(stored.pipeline_name, "synthetic-alpha");
    assert_eq!(stored.project_id, PROJECT);
    assert_eq!(stored.status, ExecutionStatus::Completed);
    assert_eq!(stored.inputs_json, Some(json!({"label": "label-x"})));
    assert_eq!(stored.definition_json, Some(definition));
    assert_eq!(stored.session_id, Some(CALLER));
    assert_eq!(stored.parent_execution_id, None);
    assert_eq!(stored.outputs_json, Some(json!({"result": "done"})));
    assert!(stored.completed_at.is_some());
}

/// pipeline_executor.py:497-554, 576, 612-623; runtime.json `success.http_database.steps`:
/// each step row's `input_json` is the context without underscore keys, with defaults,
/// string coercion, the injected `session_id` and the step's invocation id.
#[test]
fn step_rows_carry_the_public_context() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {
            "label": {"type": "string", "default": "fallback"},
            "count": {"type": "string", "default": 3},
            "bare": "plain",
            "unset": {"default": null},
        },
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "second", "exec": "tool two"},
        ],
    }));
    let runner = Runner::with(&[("tool one", exit(0, "done", ""))]);
    let executor = fx.executor(runner, Gate::open());
    let mut call = ExecuteRequest::new(
        definition,
        object(json!({"label": "label-x"})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    );
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    let id = result.map(|execution| execution.id).unwrap_or_default();
    let steps = fx.steps(id);
    let inputs = json!({
        "label": "label-x",
        "count": "3",
        "bare": "plain",
        "unset": null,
        "session_id": CALLER.to_string(),
    });
    let context = |step: &str, steps: Value| {
        json!({
            "inputs": inputs,
            "steps": steps,
            "session_id": CALLER.to_string(),
            "parent_session_id": null,
            "project_id": PROJECT.to_string(),
            "project_path": null,
            "current_branch": "main",
            "invocation_id": step_invocation_id(id, step).to_string(),
        })
    };
    let inputs_seen: Vec<Option<Value>> =
        steps.iter().map(|step| step.input_json.clone()).collect();
    assert_eq!(
        inputs_seen,
        vec![
            Some(context("first", json!({}))),
            Some(context(
                "second",
                json!({"first": {"output": {"stdout": "done", "stderr": "", "exit_code": 0}}})
            )),
        ]
    );
}

/// pipeline_executor.py:403-419, 556-572; test_workflows_pipeline_resume.py:323: a FAILED
/// run is claimed, every step row is reset and re-executed in place.
#[test]
fn failed_resume_resets_and_reruns_every_step() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.seed_execution("synthetic-alpha", ExecutionStatus::Failed);
    fx.seed_step(
        id,
        "first",
        StepStatus::Completed,
        Some(r#"{"stdout": "old"}"#),
        None,
    );
    fx.seed_step(id, "second", StepStatus::Failed, None, Some("old failure"));
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let mut call = request(two_steps());
    call.execution_id = Some(id);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool one", "tool two"]);
    assert_eq!(
        summary(&fx.steps(id)),
        vec![
            row("first", "completed", None),
            row("second", "completed", None)
        ]
    );
    assert_eq!(
        fx.execution(id).map(|row| row.status),
        Some(ExecutionStatus::Completed)
    );
}

/// pipeline_executor.py:583-609: resuming a non-failed run replays completed outputs into
/// the context and keeps skipped steps skipped.
#[test]
fn running_resume_replays_completed_and_skipped_steps() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.seed_execution("synthetic-alpha", ExecutionStatus::Running);
    fx.seed_step(
        id,
        "first",
        StepStatus::Completed,
        Some(r#"{"stdout": "seed"}"#),
        None,
    );
    fx.seed_step(id, "skipped", StepStatus::Skipped, None, None);
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [
            {"id": "first", "exec": "tool one"},
            {"id": "skipped", "exec": "tool skipped"},
            {"id": "second", "exec": "tool ${{ steps.first.output.stdout }}"},
        ],
    }));
    let runner = Runner::new();
    let executor = fx.executor(runner.clone(), Gate::open());
    let mut call = request(definition);
    call.execution_id = Some(id);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool seed"]);
    assert_eq!(
        summary(&fx.steps(id)),
        vec![
            row("first", "completed", None),
            row("skipped", "skipped", None),
            row("second", "completed", None),
        ]
    );
}

/// pipeline_executor.py:266-271, 577-580; test_pipeline_executor_core.py:410: a persisted
/// cancellation stops the run before the next step and returns the cancelled row.
#[test]
fn cancellation_before_next_step_returns_cancelled() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::hooked("step_completed", cancel_hook(fx.pool()));
    let runner = Runner::new();
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_events(events.clone());
    let result = fx.run(executor.execute(request(two_steps())));
    assert_eq!(outcome(&result), "ok:cancelled");
    assert_eq!(runner.commands(), vec!["tool one"]);
    let id = result.map(|execution| execution.id).unwrap_or_default();
    assert_eq!(
        summary(&fx.steps(id)),
        vec![row("first", "completed", None)]
    );
    assert_eq!(
        events.names(),
        vec!["pipeline_started", "step_started", "step_completed"]
    );
}

/// pipeline_executor.py:678-682; test_pipeline_executor_core.py:446: a cancellation persisted
/// while a step runs wins over its output, and the step row stays RUNNING.
#[test]
fn cancellation_during_step_leaves_step_running() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::hooked("step_started", cancel_hook(fx.pool()));
    let runner = Runner::with(&[("tool one", exit(0, "too-late", ""))]);
    let executor = fx
        .executor(runner.clone(), Gate::open())
        .with_events(events.clone());
    let result = fx.run(executor.execute(request(two_steps())));
    assert_eq!(outcome(&result), "ok:cancelled");
    assert_eq!(runner.commands(), vec!["tool one"]);
    let id = result.map(|execution| execution.id).unwrap_or_default();
    let steps = fx.steps(id);
    assert_eq!(summary(&steps), vec![row("first", "running", None)]);
    assert_eq!(steps[0].output_json, None);
    assert_eq!(events.names(), vec!["pipeline_started", "step_started"]);
}

/// pipeline_executor.py:421-428, 626-647, 657-664, 738-745, 785-790; probe `success`:
/// event names, payloads and the execution id on each.
#[test]
fn success_emits_events_with_python_payloads() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "inputs": {"label": {"type": "string", "default": "fallback"}},
        "steps": [
            {"id": "first", "exec": "tool ${{ inputs.label }}"},
            {"id": "skipme", "condition": "inputs.label == 'never'", "exec": "tool never"},
        ],
        "outputs": {"result": "${{ steps.first.output.stdout }}"},
    }));
    let events = Events::new();
    let runner = Runner::with(&[("tool label-x", exit(0, "done", ""))]);
    let executor = fx
        .executor(runner, Gate::open())
        .with_events(events.clone());
    let call = ExecuteRequest::new(
        definition,
        object(json!({"label": "label-x"})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    );
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    let output = json!({"stdout": "done", "stderr": "", "exit_code": 0});
    assert_eq!(
        events.payloads(),
        vec![
            (
                "pipeline_started".to_owned(),
                json!({"pipeline_name": "synthetic-alpha", "inputs": {"label": "label-x"},
                       "step_count": 2})
            ),
            (
                "step_started".to_owned(),
                json!({"step_id": "first", "step_name": "first"})
            ),
            (
                "step_completed".to_owned(),
                json!({"step_id": "first", "step_name": "first", "output": output})
            ),
            (
                "step_skipped".to_owned(),
                json!({"step_id": "skipme", "step_name": "skipme",
                       "reason": "condition not met"})
            ),
            (
                "pipeline_completed".to_owned(),
                json!({"pipeline_name": "synthetic-alpha", "outputs": {"result": "done"}})
            ),
        ]
    );
    let id = result.map(|execution| execution.id).unwrap_or_default();
    assert!(events.execution_ids().iter().all(|seen| *seen == id));
}

/// pipeline_executor_events.py:18-34: a failing event callback is logged and swallowed.
#[test]
fn event_sink_failures_never_fail_the_run() {
    let Some(fx) = Fixture::new() else { return };
    let events = Events::failing();
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_events(events.clone());
    let result = fx.run(executor.execute(request(simple("synthetic-alpha"))));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(
        events.names(),
        vec![
            "pipeline_started",
            "step_started",
            "step_completed",
            "pipeline_completed"
        ]
    );
}

/// pipeline_executor.py:768-802: status, webhook, `pipeline_completed`, completion notice,
/// then the child-session close.
#[test]
fn completion_runs_delivery_events_and_close_in_python_order() {
    let Some(fx) = Fixture::new() else { return };
    let log = Arc::new(Log::default());
    let sessions = Arc::new(Sessions {
        log: Some(log.clone()),
        ..Sessions::default()
    });
    let definition = pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [{"id": "first", "exec": "tool one"}],
        "outputs": {"result": "${{ steps.first.output.stdout }}"},
    }));
    let runner = Runner::with(&[("tool one", exit(0, "done", ""))]);
    let executor = fx
        .executor(runner, Gate::open())
        .with_events(Events::logging(log.clone()))
        .with_sessions(sessions)
        .with_delivery(Arc::new(Delivery { log: log.clone() }));
    let mut call = request(definition);
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    assert_eq!(outcome(&result), "ok:completed");
    assert_eq!(
        log.entries(),
        vec![
            "event:pipeline_started",
            "event:step_started",
            "event:step_completed",
            "webhook_completed",
            "event:pipeline_completed",
            r#"notify:completed:{"result":"done"}"#,
            "close",
        ]
    );
}

/// pipeline_executor.py:819-892: the failure path writes the step and execution, then runs
/// the webhook, `pipeline_failed`, the completion notice and the close.
#[test]
fn failure_runs_delivery_events_and_close_in_python_order() {
    let Some(fx) = Fixture::new() else { return };
    let log = Arc::new(Log::default());
    let sessions = Arc::new(Sessions {
        log: Some(log.clone()),
        ..Sessions::default()
    });
    let runner = Runner::with(&[("tool one", exit(7, "", "bad"))]);
    let executor = fx
        .executor(runner, Gate::open())
        .with_events(Events::logging(log.clone()))
        .with_sessions(sessions)
        .with_delivery(Arc::new(Delivery { log: log.clone() }));
    let mut call = request(simple("synthetic-alpha"));
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    let error = "Step 'first' failed with exit code 7: bad";
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    assert_eq!(
        log.entries(),
        vec![
            "event:pipeline_started".to_owned(),
            "event:step_started".to_owned(),
            format!("webhook_failed:{error}"),
            "event:pipeline_failed".to_owned(),
            format!("notify:failed:{error}"),
            "close".to_owned(),
        ]
    );
}
