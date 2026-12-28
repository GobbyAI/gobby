//! The explicit failure marker. Every native writer that marks a run failed stores the
//! failure text in `failure_error`, in the same UPDATE that sets the status, so a durable
//! read never has to guess from `outputs_json`. A resume clears it, and a write that
//! errors reaches the caller as a typed store error after the failure effects run.
//! Python never writes the column (rulings gobby#23332 ddcfcc41, 74111c5f).

mod executor_support;

use std::sync::Arc;

use gobby_pipelines::executions::{ExecutionStatus, ExecutionStore, StepStatus, StepUpdate};
use gobby_pipelines::executor::ExecuteRequest;
use serde_json::{Value, json};

use executor_support::{
    CALLER, Delivery, Events, Fixture, Gate, Hook, Log, PROJECT, Runner, Sessions, exit, object,
    outcome, pipeline,
};

const RESTART_OUTPUT: &str = "Daemon restarted before or during pipeline execution";

fn request(definition: Value) -> ExecuteRequest {
    ExecuteRequest::new(
        definition,
        object(json!({})),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    )
}

fn failing_exec() -> Value {
    pipeline(json!({
        "name": "synthetic-alpha",
        "steps": [{"id": "first", "exec": "tool one"}],
    }))
}

fn only_id(fx: &Fixture) -> uuid::Uuid {
    let executions = fx.executions();
    assert_eq!(executions.len(), 1, "expected one execution row");
    executions[0].id
}

/// The failure handler stores the raised text as the marker beside `{"error": ...}`.
#[test]
fn raised_failure_stores_marker_with_status() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::with(&[("tool one", exit(7, "", "bad thing"))]);
    let executor = fx.executor(runner, Gate::open());
    let result = fx.run(executor.execute(request(failing_exec())));
    let error = "Step 'first' failed with exit code 7: bad thing";
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    let stored = fx.execution(only_id(&fx)).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::Failed);
    assert_eq!(stored.outputs_json, Some(json!({"error": error})));
    assert_eq!(stored.failure_error.as_deref(), Some(error));
}

/// The failed-steps safety net is the write that marks the run failed (the handler's later
/// write meets a terminal row), so it stores the marker itself and keeps the built outputs,
/// even when those outputs are one string named `error`.
#[test]
fn safety_net_stores_marker_and_keeps_built_outputs() {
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
        "outputs": {"error": "synthetic built output"},
    }));
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_events(Events::hooked("step_completed", ghost));
    let result = fx.run(executor.execute(request(definition)));
    let error = "Pipeline has failed steps: ghost";
    assert_eq!(outcome(&result), format!("err:StepFailed:{error}"));
    let stored = fx.execution(only_id(&fx)).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::Failed);
    assert_eq!(
        stored.outputs_json,
        Some(json!({"error": "synthetic built output"}))
    );
    assert_eq!(stored.failure_error.as_deref(), Some(error));
}

/// A completed run carries no marker.
#[test]
fn completed_run_has_no_marker() {
    let Some(fx) = Fixture::new() else { return };
    let runner = Runner::with(&[("tool one", exit(0, "", ""))]);
    let executor = fx.executor(runner, Gate::open());
    let result = fx.run(executor.execute(request(failing_exec())));
    assert_eq!(outcome(&result), "ok:completed");
    let stored = fx.execution(only_id(&fx)).expect("execution row");
    assert_eq!(stored.failure_error, None);
}

/// A failed-status write that errors still runs the failure effects in order, and the
/// caller receives the store error. No row is marked.
#[test]
fn failed_status_write_error_reaches_caller_after_effects() {
    let Some(fx) = Fixture::new() else { return };
    fx.sql(
        "CREATE FUNCTION synthetic_refuse_failed() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.status = 'failed' THEN
                 RAISE EXCEPTION 'synthetic refusal';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER synthetic_refuse_failed BEFORE UPDATE ON pipeline_executions
             FOR EACH ROW EXECUTE FUNCTION synthetic_refuse_failed();",
    );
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
    let mut call = request(failing_exec());
    call.session_id = Some(CALLER);
    let result = fx.run(executor.execute(call));
    assert!(
        outcome(&result).starts_with("err:Store:"),
        "expected a store error, got {}",
        outcome(&result)
    );
    let error = "Step 'first' failed with exit code 7: bad";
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
    let stored = fx.execution(only_id(&fx)).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::Running);
    assert_eq!(stored.failure_error, None);
}

/// Restart recovery marks the rows it fails and leaves the rows it interrupts unmarked.
#[test]
fn stale_recovery_marks_failed_rows_only() {
    let Some(fx) = Fixture::new() else { return };
    let store = fx.store();
    let failed = fx.seed_execution("synthetic-alpha", ExecutionStatus::Running);
    assert_eq!(
        fx.run(store.fail_stale_running_executions(&[], 120))
            .unwrap(),
        1
    );
    let interrupted = fx.seed_execution("synthetic-beta", ExecutionStatus::Running);
    assert_eq!(
        fx.run(store.interrupt_stale_running_executions(&[], 120, None))
            .unwrap(),
        1
    );
    let failed = fx.execution(failed).expect("failed row");
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert_eq!(failed.failure_error.as_deref(), Some(RESTART_OUTPUT));
    let interrupted = fx.execution(interrupted).expect("interrupted row");
    assert_eq!(interrupted.status, ExecutionStatus::Interrupted);
    assert_eq!(interrupted.failure_error, None);
}

/// The stall writer stores the marker it is given on a failed transition, and none when the
/// run stays running.
#[test]
fn stalled_failure_stores_given_marker() {
    let Some(fx) = Fixture::new() else { return };
    let store = fx.store();
    let id = fx.seed_execution("synthetic-alpha", ExecutionStatus::Running);
    let observed = fx.execution(id).expect("seeded row").updated_at;
    let kept = fx
        .run(store.update_stalled_execution_status(
            id,
            ExecutionStatus::Running,
            ExecutionStatus::Running,
            observed,
            None,
            None,
        ))
        .unwrap()
        .expect("row stays running");
    assert_eq!(kept.failure_error, None);
    let failed = fx
        .run(store.update_stalled_execution_status(
            id,
            ExecutionStatus::Failed,
            ExecutionStatus::Running,
            kept.updated_at,
            Some(r#"{"error": "synthetic stall"}"#),
            Some("synthetic stall"),
        ))
        .unwrap()
        .expect("row fails");
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert_eq!(failed.failure_error.as_deref(), Some("synthetic stall"));
    assert_eq!(
        fx.execution(id)
            .expect("stored row")
            .failure_error
            .as_deref(),
        Some("synthetic stall")
    );
}

/// Claiming a failed run for resume clears its marker in the same UPDATE.
#[test]
fn resume_claim_clears_marker() {
    let Some(fx) = Fixture::new() else { return };
    let store = fx.store();
    let id = fx.seed_execution("synthetic-alpha", ExecutionStatus::Failed);
    fx.sql(&format!(
        "UPDATE pipeline_executions SET failure_error = 'synthetic earlier failure'
         WHERE id = '{id}'"
    ));
    let claimed = fx
        .run(store.claim_failed_execution_for_resume(id))
        .unwrap()
        .expect("claimed");
    assert_eq!(claimed.status, ExecutionStatus::Running);
    assert_eq!(claimed.failure_error, None);
    assert_eq!(fx.execution(id).expect("stored row").failure_error, None);
}
