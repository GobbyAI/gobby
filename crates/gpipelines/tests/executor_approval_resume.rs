//! `Executor::approve`: consuming the token, choosing the definition, resuming the run and
//! mapping what the resumed run returns. Pinned to `PipelineExecutor.approve`
//! (`src/gobby/workflows/pipeline_executor_steps.py:178-251`) and the Python tests
//! `tests/workflows/test_workflows_pipeline_resume.py:64-245` and
//! `tests/workflows/test_pipeline_executor_approvals.py:737-866`.
//!
//! Waiting runs are seeded through the real store, so `approve` is the first call under test.

mod executor_support;

use std::sync::Arc;

use gobby_pipelines::executions::{ExecutionStatus, StepExecution, StepStatus};
use gobby_pipelines::executor::{ExecuteRequest, Executor};
use serde_json::{Value, json};
use uuid::Uuid;

use executor_support::{
    CHILD, Events, Fixture, Gate, Loader, PROJECT, Runner, SYSTEM, Sessions, TOKEN_REFUSED, exit,
    object, outcome_without, pipeline, row, summary,
};

const TOKEN: &str = "synthetic-token-one";
const REVIEWER: &str = "synthetic-reviewer";
const NAME: &str = "synthetic-gate";

/// One step `gated` that runs `command` after approval.
fn gated(command: &str) -> Value {
    pipeline(json!({
        "name": NAME,
        "steps": [{"id": "gated", "exec": command, "approval": {"required": true}}],
    }))
}

/// A run of `snapshot` waiting at `gated` under [`TOKEN`].
fn waiting(fx: &Fixture, snapshot: Option<&Value>) -> Uuid {
    waiting_under(fx, snapshot, TOKEN)
}

fn waiting_under(fx: &Fixture, snapshot: Option<&Value>, token: &str) -> Uuid {
    let run = fx.seed_run(PROJECT, NAME, snapshot, &json!({}));
    fx.wait_at(run, "gated", token);
    run
}

/// An executor behind the store-backed gate.
fn executor(fx: &Fixture, runner: &Arc<Runner>) -> Executor {
    fx.executor(Arc::clone(runner), Arc::new(fx.manager()))
}

fn step(fx: &Fixture, run: Uuid, step_id: &str) -> StepExecution {
    fx.steps(run)
        .into_iter()
        .find(|step| step.step_id == step_id)
        .expect("step row")
}

fn status(fx: &Fixture, run: Uuid) -> &'static str {
    fx.execution(run).expect("execution row").status.as_str()
}

/// The gated step is approved and still PENDING: its token is gone and it never ran.
fn assert_approved_but_not_run(fx: &Fixture, run: Uuid) {
    let gated = step(fx, run, "gated");
    assert_eq!(gated.status, StepStatus::Pending);
    assert_eq!(gated.approved_by.as_deref(), Some(REVIEWER));
    assert!(gated.approved_at.is_some());
    assert!(gated.approval_token.is_none(), "the token was not cleared");
}

/// pipeline_executor_steps.py:184-227, gatekeeper.py:105-106;
/// test_workflows_pipeline_resume.py:64, 146: the run resumes with its stored inputs, replays
/// completed steps, passes the approved gate once and runs the steps after it. `execute` gets
/// no session, so the child session is registered under the system session.
#[test]
fn approve_runs_the_gated_action_and_later_steps() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "steps": [
            {"id": "first", "exec": "tool one"},
            {
                "id": "gated",
                "exec": "tool ${{ inputs.who }} ${{ steps.first.output.stdout }}",
                "approval": {"required": true},
            },
            {
                "id": "later",
                "exec": "tool later",
                "condition": "steps.gated.output.stdout == 'approved-output'",
            },
        ],
        "outputs": {"result": "${{ steps.gated.output.stdout }}"},
    }));
    let run = fx.seed_run(PROJECT, NAME, Some(&definition), &json!({"who": "alpha"}));
    let first = r#"{"stdout": "replayed", "stderr": "", "exit_code": 0}"#;
    fx.seed_step(run, "first", StepStatus::Completed, Some(first), None);
    fx.wait_at(run, "gated", TOKEN);
    let runner = Runner::with(&[("tool alpha replayed", exit(0, "approved-output", ""))]);
    let events = Events::new();
    let sessions = Sessions::new();
    let executor = executor(&fx, &runner)
        .with_events(events.clone())
        .with_sessions(sessions.clone());
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&result, TOKEN), "ok:completed");
    assert_eq!(result.ok().map(|execution| execution.id), Some(run));
    assert_eq!(runner.commands(), vec!["tool alpha replayed", "tool later"]);
    assert_eq!(
        summary(&fx.steps(run)),
        vec![
            row("first", "completed", None),
            row("gated", "completed", None),
            row("later", "completed", None),
        ]
    );
    let gated = step(&fx, run, "gated");
    assert_eq!(gated.approved_by.as_deref(), Some(REVIEWER));
    assert!(gated.approved_at.is_some());
    assert_eq!(
        fx.execution(run).and_then(|row| row.outputs_json),
        Some(json!({"result": "approved-output"}))
    );
    assert_eq!(
        events.names(),
        vec![
            "pipeline_started",
            "step_started",
            "step_completed",
            "step_started",
            "step_completed",
            "pipeline_completed",
        ]
    );
    let parents: Vec<_> = sessions
        .registered()
        .iter()
        .map(|request| request.parent_session_id)
        .collect();
    assert_eq!(parents, vec![SYSTEM]);
    assert_eq!(sessions.closed(), vec![CHILD]);
}

/// pipeline_executor_steps.py:192-194; test_pipeline_executor_approvals.py:738: the snapshot
/// taken at launch runs, and the live definition (edited and disabled since) is not loaded.
#[test]
fn approve_uses_the_launch_snapshot_over_the_live_definition() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, Some(&gated("tool snapshot")));
    let mut live = gated("tool live");
    live["enabled"] = json!(false);
    let loader = Loader::with(&[live]);
    let runner = Runner::new();
    let executor = executor(&fx, &runner).with_loader(loader.clone());
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&result, TOKEN), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool snapshot"]);
    assert!(loader.requested().is_empty());
    assert_eq!(status(&fx, run), "completed");
}

/// pipeline_executor_steps.py:195-198: a row without a snapshot loads the definition by the
/// execution's pipeline name and project. No decider is named, so the gate must pass the step
/// on `approved_at` alone (gatekeeper.py:105-106).
#[test]
fn approve_without_snapshot_uses_the_loader() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, None);
    let loader = Loader::with(&[gated("tool live")]);
    let runner = Runner::new();
    let executor = executor(&fx, &runner).with_loader(loader.clone());
    let result = fx.run(executor.approve(TOKEN, None, gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&result, TOKEN), "ok:completed");
    assert_eq!(loader.requested(), vec![(NAME.to_owned(), PROJECT)]);
    assert_eq!(runner.commands(), vec!["tool live"]);
    assert_eq!(status(&fx, run), "completed");
}

/// pipeline_executor_steps.py:199-201: with neither a snapshot nor a loader the approval
/// stands and the still-waiting execution is returned as a success.
#[test]
fn approve_without_snapshot_or_loader_returns_the_waiting_run() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, None);
    let runner = Runner::new();
    let events = Events::new();
    let executor = executor(&fx, &runner).with_events(events.clone());
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&result, TOKEN), "ok:waiting_approval");
    assert_eq!(result.ok().map(|execution| execution.id), Some(run));
    assert_approved_but_not_run(&fx, run);
    assert_eq!(status(&fx, run), "waiting_approval");
    assert!(runner.commands().is_empty());
    assert!(events.names().is_empty());
}

/// pipeline_executor_steps.py:202-203, 237-238; test_pipeline_executor_approvals.py:780: a
/// definition that no longer exists is an error; the step stays approved and the execution
/// still waits.
#[test]
fn approve_with_missing_definition_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, None);
    let runner = Runner::new();
    let executor = executor(&fx, &runner).with_loader(Loader::with(&[]));
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(
        outcome_without(&result, TOKEN),
        "err:Invalid:Pipeline 'synthetic-gate' not found for resume"
    );
    assert_approved_but_not_run(&fx, run);
    assert_eq!(status(&fx, run), "waiting_approval");
    let again = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&again, TOKEN), TOKEN_REFUSED);
}

/// pipeline_executor_steps.py:205-210, 237-238; test_workflows_pipeline_resume.py:196: a
/// disabled definition cancels the execution and is an error. Nothing runs, no event is
/// emitted and the child session is left alone.
#[test]
fn approve_of_a_disabled_definition_cancels_the_run() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, None);
    let mut disabled = gated("tool live");
    disabled["enabled"] = json!(false);
    let runner = Runner::new();
    let events = Events::new();
    let sessions = Sessions::with_live_child();
    let executor = executor(&fx, &runner)
        .with_loader(Loader::with(&[disabled]))
        .with_events(events.clone())
        .with_sessions(sessions.clone());
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(
        outcome_without(&result, TOKEN),
        "err:Invalid:Pipeline 'synthetic-gate' is disabled"
    );
    assert_approved_but_not_run(&fx, run);
    assert_eq!(status(&fx, run), "cancelled");
    assert!(runner.commands().is_empty());
    assert!(events.names().is_empty());
    assert!(sessions.active_lookups().is_empty());
    assert!(sessions.closed().is_empty());
}

/// pipeline_executor_steps.py:192-194, 237-238, pipeline_executor.py:184-189: the snapshot
/// Python stores when serialization fails does not validate, and the loader is not asked
/// instead. The validation text is not pinned: pydantic's embeds input values.
#[test]
fn approve_with_an_invalid_snapshot_is_refused_and_stays_waiting() {
    let Some(fx) = Fixture::new() else { return };
    let snapshot = json!({"name": NAME, "error": "serialization failed"});
    let run = waiting(&fx, Some(&snapshot));
    let loader = Loader::with(&[gated("tool live")]);
    let runner = Runner::new();
    let executor = executor(&fx, &runner).with_loader(loader.clone());
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    let text = outcome_without(&result, TOKEN);
    assert!(text.starts_with("err:"), "{text}");
    assert_ne!(text, TOKEN_REFUSED);
    assert_approved_but_not_run(&fx, run);
    assert_eq!(status(&fx, run), "waiting_approval");
    assert!(loader.requested().is_empty());
    assert!(runner.commands().is_empty());
}

/// pipeline_executor_steps.py:228-235: a second gate is a success that returns the waiting
/// row under a new token, and that token finishes the run.
#[test]
fn second_gate_returns_a_waiting_run_with_a_new_token() {
    let Some(fx) = Fixture::new() else { return };
    let definition = pipeline(json!({
        "name": NAME,
        "steps": [
            {"id": "gated", "exec": "tool one", "approval": {"required": true}},
            {"id": "again", "exec": "tool two", "approval": {"required": true}},
        ],
    }));
    let run = waiting(&fx, Some(&definition));
    let runner = Runner::new();
    let executor = executor(&fx, &runner);
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&result, TOKEN), "ok:waiting_approval");
    assert_eq!(runner.commands(), vec!["tool one"]);
    assert_eq!(
        summary(&fx.steps(run)),
        vec![
            row("gated", "completed", None),
            row("again", "waiting_approval", None),
        ]
    );
    let next = step(&fx, run, "again")
        .approval_token
        .expect("second gate token");
    assert!(next != TOKEN, "the second gate reused the token");
    let returned = result.ok().and_then(|execution| execution.resume_token);
    assert!(
        returned.as_deref() == Some(next.as_str()),
        "the returned row is stale"
    );
    let finished = fx.run(executor.approve(&next, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&finished, &next), "ok:completed");
    assert_eq!(runner.commands(), vec!["tool one", "tool two"]);
}

/// pipeline_executor_steps.py:236-249, pipeline_state.py:198-203;
/// test_pipeline_executor_approvals.py:809: after the resume, a failed step and a guard
/// refusal are errors. Any other failure, here a render failure, returns the failed row as a
/// success. The approval stays on the step in every case.
#[test]
fn step_failure_and_refusal_propagate_but_other_failures_return_the_failed_run() {
    let Some(fx) = Fixture::new() else { return };
    let failing = waiting_under(&fx, Some(&gated("tool bad")), "synthetic-token-failing");
    let runner = Runner::with(&[("tool bad", exit(3, "", "broke"))]);
    let result = fx.run(executor(&fx, &runner).approve("synthetic-token-failing", Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    let error = "Step 'gated' failed with exit code 3: broke";
    assert_eq!(
        outcome_without(&result, "synthetic-token-failing"),
        format!("err:StepFailed:{error}")
    );

    let definition = pipeline(json!({
        "name": NAME,
        "steps": [
            {"id": "gated", "exec": "tool one", "approval": {"required": true}},
            {"id": "guarded", "exec": "tool two"},
        ],
    }));
    let refused = waiting_under(&fx, Some(&definition), "synthetic-token-refused");
    let guard = fx.executor(Runner::new(), Gate::refusing("guarded"));
    let result = fx.run(guard.approve("synthetic-token-refused", Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(
        outcome_without(&result, "synthetic-token-refused"),
        "err:StepRefusal:guard said no"
    );

    let broken = waiting_under(
        &fx,
        Some(&gated("tool ${{ inputs.nope }}")),
        "synthetic-token-broken",
    );
    let runner = Runner::new();
    let result = fx.run(executor(&fx, &runner).approve("synthetic-token-broken", Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(
        outcome_without(&result, "synthetic-token-broken"),
        "ok:failed"
    );
    assert_eq!(result.ok().map(|execution| execution.id), Some(broken));
    assert!(runner.commands().is_empty());
    let text = step(&fx, broken, "gated").error.unwrap_or_default();
    assert!(text.starts_with("Failed to render step gated: "), "{text}");

    for run in [failing, refused, broken] {
        assert_eq!(status(&fx, run), "failed");
        assert_eq!(
            step(&fx, run, "gated").approved_by.as_deref(),
            Some(REVIEWER)
        );
    }
}

/// pipeline_executor_steps.py:184-187, 236-249, pipeline_executor.py:383-388, 877-883: a
/// cancelled run's step can still be approved. The resume is refused as terminal, which
/// emits `pipeline_failed`, and `approve` returns the cancelled row as a success.
#[test]
fn approve_after_cancel_returns_the_cancelled_run() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, Some(&gated("tool one")));
    fx.run(
        fx.store()
            .update_execution_status(run, ExecutionStatus::Cancelled, None, None),
    )
    .expect("cancel the run");
    let runner = Runner::new();
    let events = Events::new();
    let executor = executor(&fx, &runner).with_events(events.clone());
    let result = fx.run(executor.approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&result, TOKEN), "ok:cancelled");
    assert_eq!(result.ok().map(|execution| execution.id), Some(run));
    assert_approved_but_not_run(&fx, run);
    assert!(runner.commands().is_empty());
    assert_eq!(
        events.payloads(),
        vec![(
            "pipeline_failed".to_owned(),
            json!({
                "pipeline_name": NAME,
                "error": format!(
                    "Cannot resume execution {run}: status is cancelled (terminal). Start a \
                     new execution instead."
                ),
            })
        )]
    );
}

/// pipeline_executor_steps.py:219-227, 338-339: the token belongs to the nested run, so
/// approving it finishes only that run, at depth 0. The parent run and its
/// `invoke_pipeline` step stay RUNNING.
#[test]
fn approving_a_nested_gate_resumes_only_the_child() {
    let Some(fx) = Fixture::new() else { return };
    let child = pipeline(json!({
        "name": "synthetic-child",
        "steps": [{"id": "inner", "exec": "tool inner", "approval": {"required": true}}],
    }));
    let parent = pipeline(json!({
        "name": "synthetic-parent",
        "steps": [
            {"id": "call", "invoke_pipeline": "synthetic-child"},
            {"id": "later", "exec": "tool later"},
        ],
    }));
    // The fake gate pauses the nested run; `hold` then writes the rows the real gate writes.
    let launcher = fx
        .executor(Runner::new(), Gate::requiring_approval("inner"))
        .with_loader(Loader::with(&[child]));
    let request = ExecuteRequest::new(parent, object(json!({})), PROJECT);
    fx.run(launcher.execute(request))
        .expect_err("the nested run pauses");
    let runs = fx.executions();
    let (outer, inner) = (runs[0].id, runs[1].id);
    fx.hold(inner, step(&fx, inner, "inner").id, TOKEN);

    let runner = Runner::new();
    let result = fx.run(executor(&fx, &runner).approve(TOKEN, Some(REVIEWER), gobby_core::mcp::LauncherScope::unbound()));
    assert_eq!(outcome_without(&result, TOKEN), "ok:completed");
    assert_eq!(result.ok().map(|execution| execution.id), Some(inner));
    assert_eq!(runner.commands(), vec!["tool inner"]);
    assert_eq!(status(&fx, inner), "completed");
    assert_eq!(status(&fx, outer), "running");
    assert_eq!(
        summary(&fx.steps(outer)),
        vec![row("call", "running", None)]
    );
}
