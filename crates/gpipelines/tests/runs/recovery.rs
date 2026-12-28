//! Durable approved continuations left between token consumption and dispatch.

use chrono::{DateTime, Utc};
use gobby_pipelines::executions::ExecutionStore;
use gobby_pipelines::executor::{ExecError, approve_step};

use super::*;

fn approve_without_dispatch(fx: &Fixture) -> (Uuid, String, DateTime<Utc>, LauncherScope) {
    let mut gate = tool_step("gate", "original-tool");
    gate["approval"] = json!({"required": true});
    let definition = steps(NAME, json!([gate]));
    let original = LauncherScope::bound(Some(USER.to_string()));
    let tools = Arc::new(Tools::default());
    let initial = rig(fx, definition, Runner::new(), Arc::clone(&tools));
    let paused = fx
        .run(initial.control.run_foreground(RunRequest {
            launcher: original.clone(),
            ..launch()
        }))
        .expect("start under the original launcher");
    let Err(ExecError::ApprovalRequired(approval)) = paused else {
        panic!("expected an unconsumed approval, got {paused:?}");
    };
    let store = ExecutionStore::new(fx.pool(), Some(PROJECT));
    let waiting = fx
        .run(approve_step(
            &store,
            &approval.token,
            Some("later-approver"),
        ))
        .expect("commit the decision without dispatch");
    assert_eq!(waiting.status, ExecutionStatus::WaitingApproval);
    assert_eq!(waiting.id, approval.execution_id);
    assert_eq!(
        step_states(fx, waiting.id),
        [("gate".to_owned(), StepStatus::Pending)]
    );
    assert!(tools.called.lock().unwrap().is_empty());
    assert!(
        fx.run(store.get_step_by_approval_token(&approval.token))
            .expect("read token")
            .is_none()
    );
    let cutoff = fx.query_one("SELECT clock_timestamp()", &[]).get(0);
    (waiting.id, approval.token, cutoff, original)
}

#[test]
fn restart_recovers_an_approved_undispatched_step_under_the_original_launcher() {
    let Some(fx) = Fixture::new() else { return };
    let (id, token, cutoff, original) = approve_without_dispatch(&fx);
    let tools = Arc::new(Tools::default());
    let live = steps(NAME, json!([tool_step("gate", "changed-tool")]));
    let restarted = rig(&fx, live, Runner::new(), Arc::clone(&tools));

    let created_at = fx
        .query_one(
            "SELECT created_at FROM pipeline_executions WHERE id = $1",
            &[&id],
        )
        .get(0);
    let before = fx.executions();
    assert!(
        !fx.run(restarted.control.recover_approved(id, created_at))
            .expect("an execution created at the startup cutoff is ineligible")
    );
    assert_eq!(fx.executions(), before);
    assert_eq!(
        step_states(&fx, id),
        [("gate".to_owned(), StepStatus::Pending)]
    );
    assert!(!restarted.control.is_active(id));
    assert!(tools.called.lock().unwrap().is_empty());

    assert!(
        fx.run(restarted.control.recover_approved(id, cutoff))
            .expect("recovery admission")
    );
    until(&fx, "the recovered execution finishes", || {
        fx.executions()[0].status == ExecutionStatus::Completed
    });
    assert_eq!(*tools.called.lock().unwrap(), ["original-tool"]);
    assert_eq!(*tools.launchers.lock().unwrap(), [(id, original)]);
    assert_eq!(fx.executions()[0].id, id);
    assert!(
        !fx.run(restarted.control.recover_approved(id, cutoff))
            .expect("second recovery pass")
    );
    fx.run(
        restarted
            .control
            .approve(&token, None, LauncherScope::unbound()),
    )
    .expect_err("recovery must not revive a consumed token");
    assert_eq!(*tools.called.lock().unwrap(), ["original-tool"]);
}

#[test]
fn another_restart_recovers_a_claim_interrupted_before_step_dispatch() {
    let Some(fx) = Fixture::new() else { return };
    let (id, token, cutoff, original) = approve_without_dispatch(&fx);
    let reached = Arc::new(tokio::sync::Notify::new());
    let events = executor_support::Events::hooked("pipeline_started", {
        let reached = Arc::clone(&reached);
        Arc::new(move |execution_id| {
            let reached = Arc::clone(&reached);
            Box::pin(async move {
                assert_eq!(execution_id, id);
                reached.notify_one();
                std::future::pending::<()>().await;
            })
        })
    });
    let tools = Arc::new(Tools::default());
    let live = steps(NAME, json!([tool_step("gate", "changed-tool")]));
    let recovering = rig_with_events(
        &fx,
        std::slice::from_ref(&live),
        Runner::new(),
        Arc::clone(&tools),
        local(),
        Some(events),
    );
    assert!(
        fx.run(recovering.control.recover_approved(id, cutoff))
            .expect("first recovery admission")
    );
    fx.run(async { tokio::time::timeout(Duration::from_secs(10), reached.notified()).await })
        .expect("recovery reached the event before step dispatch");
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Running);
    assert_eq!(
        step_states(&fx, id),
        [("gate".to_owned(), StepStatus::Pending)]
    );
    assert!(tools.called.lock().unwrap().is_empty());
    fx.run(recovering.control.stop());
    assert!(!recovering.control.is_active(id));
    assert_eq!(fx.execution(id).unwrap().status, ExecutionStatus::Running);
    assert_eq!(
        step_states(&fx, id),
        [("gate".to_owned(), StepStatus::Pending)]
    );
    drop(recovering);

    let next_cutoff = fx.query_one("SELECT clock_timestamp()", &[]).get(0);
    let restarted = rig(&fx, live, Runner::new(), Arc::clone(&tools));
    assert!(
        fx.run(restarted.control.recover_approved(id, next_cutoff))
            .expect("recover the durable claim that never dispatched")
    );
    until(&fx, "the recovered execution finishes", || {
        fx.execution(id).unwrap().status == ExecutionStatus::Completed
    });
    assert_eq!(*tools.called.lock().unwrap(), ["original-tool"]);
    assert_eq!(*tools.launchers.lock().unwrap(), [(id, original)]);
    fx.run(
        restarted
            .control
            .approve(&token, None, LauncherScope::unbound()),
    )
    .expect_err("the second restart must not revive a consumed token");
}

#[test]
fn restart_refuses_an_approved_continuation_without_persisted_authority() {
    let Some(fx) = Fixture::new() else { return };
    let (id, _, cutoff, _) = approve_without_dispatch(&fx);
    fx.query_one(
        "UPDATE pipeline_executions SET launch_scope = NULL WHERE id = $1 RETURNING id",
        &[&id],
    );
    let before = fx.executions();
    let prior_steps = step_states(&fx, id);
    let tools = Arc::new(Tools::default());
    let live = steps(NAME, json!([tool_step("gate", "changed-tool")]));
    let restarted = rig(&fx, live, Runner::new(), Arc::clone(&tools));

    let error = fx
        .run(restarted.control.recover_approved(id, cutoff))
        .expect_err("a missing launch record must refuse recovery");
    assert_eq!(
        error.detail(),
        Some(&json!({"code": "launch_scope_unavailable"}))
    );
    assert_eq!(fx.executions(), before);
    assert_eq!(step_states(&fx, id), prior_steps);
    assert!(!restarted.control.is_active(id));
    assert!(tools.called.lock().unwrap().is_empty());
}
