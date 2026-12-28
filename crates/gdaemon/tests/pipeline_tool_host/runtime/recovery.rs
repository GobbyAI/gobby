use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_daemon::pipeline_host::{CompletionReads, recover_approval_continuations};
use gobby_pipelines::executions::{CompletionSubscriberStore, CreateExecution, ExecutionStore};
use gobby_pipelines::executor::approve_step;

use super::*;
use crate::pipeline_wait_host::SECOND;

const NAME: &str = "fixture-approved-recovery";

fn definition() -> Value {
    model::normalize(json!({
        "name": NAME,
        "steps": [{
            "id": "gate",
            "mcp": {"server": SERVER, "tool": "echo"},
            "approval": {"required": true},
        }],
    }))
    .expect("valid recovery definition")
}

fn approve_without_dispatch(fx: &Fixture, control: &RunControl, project: Uuid) -> Uuid {
    let paused = fx
        .run(control.run_foreground(RunRequest {
            project_id: project,
            session_id: (project == PROJECT).then_some(FIRST),
            ..call(NAME)
        }))
        .expect("start the fixture execution");
    let Err(ExecError::ApprovalRequired(approval)) = paused else {
        panic!("expected a durable approval gate, got {paused:?}");
    };
    let store = ExecutionStore::new(Arc::clone(&fx.pool), Some(project));
    let row = fx
        .run(approve_step(
            &store,
            &approval.token,
            Some("fixture-approver"),
        ))
        .expect("consume approval without dispatch");
    assert_eq!(row.status, ExecutionStatus::WaitingApproval);
    row.id
}

fn corrupt_scope(fx: &Fixture, id: Uuid) {
    fx.query(
        "UPDATE pipeline_executions SET launch_scope = $2 WHERE id = $1 RETURNING id",
        &[&id, &json!({"token": "synthetic-private-scope-marker"})],
    );
}

fn execution_snapshot(fx: &Fixture, id: Uuid) -> Value {
    fx.query(
        "SELECT jsonb_build_object('execution', to_jsonb(pe), 'steps', (
             SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id)
             FROM step_executions s WHERE s.execution_id = pe.id
         )) FROM pipeline_executions pe WHERE pe.id = $1",
        &[&id],
    )[0]
    .get(0)
}

fn cutoff(fx: &Fixture) -> DateTime<Utc> {
    fx.query("SELECT clock_timestamp()", &[])[0].get(0)
}

#[test]
fn recovery_uses_a_strict_cutoff_and_replays_durable_interruption_notices() {
    let Some(fx) = Fixture::new() else { return };
    let opted_in = |name: &str| {
        model::normalize(json!({
            "name": name,
            "resume_on_restart": true,
            "steps": [{"id": "step", "mcp": {"server": SERVER, "tool": "echo"}}],
        }))
        .expect("valid opted-in definition")
    };
    let resumable = opted_in("fixture-stale");
    let loader = Loader::new(vec![
        resumable.clone(),
        opted_in("fixture-unusable-snapshot"),
    ]);
    let store = ExecutionStore::new(Arc::clone(&fx.pool), Some(PROJECT));
    let subscribers = CompletionSubscriberStore::new(Arc::clone(&fx.pool));
    let boundary = cutoff(&fx);
    let before = boundary - TimeDelta::microseconds(1);
    let seed = |name: &str, status: ExecutionStatus, created| {
        let execution = fx
            .run(store.create_execution(CreateExecution {
                pipeline_name: name.to_owned(),
                session_id: Some(FIRST),
                ..Default::default()
            }))
            .expect("create a pipeline execution");
        fx.run(store.update_execution_status(execution.id, status, None, None))
            .expect("update the execution status");
        fx.query("UPDATE pipeline_executions SET created_at = $2, updated_at = $2 WHERE id = $1 RETURNING id", &[&execution.id, &created]);
        let row = fx.run(store.get_execution(execution.id)).unwrap().unwrap();
        assert_eq!(
            (row.created_at, row.updated_at, row.status),
            (created, created, status)
        );
        row.id
    };
    let interrupted = seed(
        "fixture-previously-interrupted",
        ExecutionStatus::Interrupted,
        before,
    );
    let stale = seed("fixture-stale", ExecutionStatus::Running, before);
    fx.query(
        "UPDATE pipeline_executions SET definition_json = $2 WHERE id = $1 RETURNING id",
        &[&stale, &resumable],
    );
    assert_eq!(
        fx.run(store.get_execution(stale))
            .unwrap()
            .unwrap()
            .definition_json,
        Some(resumable)
    );
    let unusable = seed(
        "fixture-unusable-snapshot",
        ExecutionStatus::Running,
        before,
    );
    let untouched = seed("fixture-at-cutoff", ExecutionStatus::Running, boundary);
    let pending_boundary = boundary - TimeDelta::seconds(120);
    let pending_equal = seed(
        "fixture-pending-at-threshold",
        ExecutionStatus::Pending,
        pending_boundary,
    );
    let pending_older = seed(
        "fixture-pending-older",
        ExecutionStatus::Pending,
        pending_boundary - TimeDelta::microseconds(1),
    );
    let after = seed(
        "fixture-post-cutoff",
        ExecutionStatus::Running,
        boundary + TimeDelta::microseconds(1),
    );
    fx.run(subscribers.add_completion_subscribers(interrupted, &[FIRST, SECOND]))
        .unwrap();
    fx.run(subscribers.add_completion_subscribers(stale, &[FIRST, SECOND]))
        .unwrap();
    fx.run(subscribers.add_completion_subscribers(untouched, &[FIRST]))
        .unwrap();
    fx.run(subscribers.add_completion_subscribers(unusable, &[FIRST]))
        .unwrap();

    for attempt in 0..2 {
        let restarted = compose(&fx, Arc::clone(&loader), None);
        fx.run(restarted.control.recover_previous_runs(boundary))
            .expect("recover the old runs");
        let failed = fx.run(store.get_execution(unusable)).unwrap().unwrap();
        assert_eq!(failed.status, ExecutionStatus::Failed);
        assert_eq!(
            failed.outputs_json,
            Some(json!({"error":"definition_snapshot_unusable"}))
        );
        assert!(
            fx.run(subscribers.get_completion_subscribers(unusable))
                .unwrap()
                .is_empty()
        );
        assert!(restarted.shared.seen().is_empty());
        for id in [interrupted, stale] {
            let row = fx.run(store.get_execution(id)).unwrap().unwrap();
            assert_eq!(row.status, ExecutionStatus::Interrupted);
            assert!(
                fx.run(subscribers.get_completion_subscribers(id))
                    .unwrap()
                    .is_empty()
            );
            let notices = fx.query(
                "SELECT to_session, content, metadata_json FROM inter_session_messages
                 WHERE metadata_json->>'completion_id' = $1 ORDER BY to_session",
                &[&id.to_string()],
            );
            let expected = format!(
                "[Completion Notification] Pipeline \"{}\" ({id}) was interrupted.\n\
                Status: interrupted (daemon restarted)\nYou may retry with run_pipeline.",
                row.pipeline_name
            );
            assert_eq!(notices.len(), 2);
            for (notice, recipient) in notices.iter().zip([FIRST, SECOND]) {
                assert_eq!(notice.get::<_, Uuid>(0), recipient);
                assert_eq!(notice.get::<_, String>(1), expected);
                let metadata: Value = notice.get(2);
                assert_eq!(
                    metadata["error"],
                    "Daemon restarted while execution was in progress"
                );
            }
            if attempt == 0 {
                // Simulate a crash after notices commit but before subscriber removal.
                fx.run(subscribers.add_completion_subscribers(id, &[FIRST, SECOND]))
                    .unwrap();
            }
        }
        let current = fx.run(store.get_execution(untouched)).unwrap().unwrap();
        assert_eq!(
            (current.updated_at, current.status),
            (boundary, ExecutionStatus::Running)
        );
        assert_eq!(
            fx.run(subscribers.get_completion_subscribers(untouched))
                .unwrap(),
            vec![FIRST]
        );
        for (id, expected_status) in [
            (pending_equal, ExecutionStatus::Pending),
            (pending_older, ExecutionStatus::Interrupted),
            (after, ExecutionStatus::Running),
        ] {
            assert_eq!(
                fx.run(store.get_execution(id)).unwrap().unwrap().status,
                expected_status
            );
        }
    }
}

fn attention(fx: &Fixture) -> AttentionStore {
    AttentionStore::new(
        Arc::clone(&fx.pool),
        || (Utc::now(), Instant::now()),
        |_| Box::pin(async {}),
    )
}

#[test]
fn opted_in_restart_reuses_the_durable_output_and_retries_the_started_step() {
    let Some(fx) = Fixture::new() else { return };
    let name = "fixture-restart-snapshot";
    let snapshot = model::normalize(json!({
        "name": name,
        "inputs": {"label": {"type": "string"}},
        "steps": [
            {"id": "first", "mcp": {"server": SERVER, "tool": "echo"}},
            {"id": "started", "mcp": {"server": SERVER, "tool": "hold"}},
        ],
        "outputs": {"answer": "${{ steps.first.output.answer }}", "label": "${{ inputs.label }}"},
    }))
    .expect("valid stored definition");
    let original = compose(&fx, Loader::new(vec![snapshot]), None);
    let id = fx
        .run(original.control.run_background(RunRequest {
            inputs: Map::from_iter([("label".to_owned(), json!("stored input"))]),
            ..call(name)
        }))
        .expect("valid initial run");
    fx.run(async {
        tokio::time::timeout(
            Duration::from_secs(10),
            original.shared.hold_started.notified(),
        )
        .await
    })
    .expect("the initial run reaches the second step");
    let store = ExecutionStore::new(Arc::clone(&fx.pool), Some(PROJECT));
    let steps = fx
        .run(store.get_steps_for_execution(id))
        .expect("persisted steps");
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].status.as_str(), "completed");
    assert_eq!(steps[1].status.as_str(), "running");
    assert_eq!(original.shared.seen().len(), 1);
    fx.run(original.control.stop());

    let live = model::normalize(json!({
        "name": name,
        "resume_on_restart": true,
        "steps": [{"id": "replacement", "mcp": {"server": SERVER, "tool": "echo"}}],
    }))
    .expect("valid replacement definition");
    let restarted = compose(&fx, Loader::new(vec![live]), None);
    fx.run(restarted.control.recover_previous_runs(cutoff(&fx)))
        .expect("start the recovered run");
    fx.run(async {
        tokio::time::timeout(
            Duration::from_secs(10),
            restarted.shared.hold_started.notified(),
        )
        .await
    })
    .expect("recovery invokes the started step again");
    restarted.shared.release_hold.notify_one();
    let durable = CompletionReads::native(Arc::clone(&fx.pool));
    let result = fx
        .run(
            restarted
                .waiter
                .wait(id, Some(Duration::from_secs(10)), &durable),
        )
        .expect("recovery completes the original run");
    assert_eq!(result["status"], "completed");
    assert_eq!(result["outputs"]["label"], "stored input");
    assert_eq!(
        result["outputs"]["answer"],
        super::super::answered()["answer"]
    );
    assert!(
        restarted.shared.seen().is_empty(),
        "durable first and replacement never dispatch"
    );
}

#[test]
fn a_bad_approval_recovery_row_does_not_hold_up_valid_runs() {
    let Some(fx) = Fixture::new() else { return };
    let loader = Loader::new(vec![definition()]);
    let initial = compose(&fx, Arc::clone(&loader), None);
    let bad = approve_without_dispatch(&fx, &initial.control, PROJECT);
    let good = approve_without_dispatch(&fx, &initial.control, PROJECT);
    let other = approve_without_dispatch(&fx, &initial.control, OTHER_PROJECT);
    fx.query(
        "UPDATE pipeline_executions SET created_at = now() - interval '1 hour'
         WHERE id = $1 RETURNING id",
        &[&bad],
    );
    corrupt_scope(&fx, bad);
    let before = execution_snapshot(&fx, bad);
    assert!(initial.shared.seen().is_empty());
    drop(initial);

    let restarted = compose(&fx, loader, None);
    let attention = attention(&fx);
    fx.run(recover_approval_continuations(
        &fx.pool,
        &restarted.control,
        &attention,
        cutoff(&fx),
    ))
    .expect("one refused row must not fail the recovery pass");
    let durable = CompletionReads::native(Arc::clone(&fx.pool));
    for id in [good, other] {
        let result = fx
            .run(
                restarted
                    .waiter
                    .wait(id, Some(Duration::from_secs(10)), &durable),
            )
            .expect("valid sibling recovery completes");
        assert_eq!(result["status"], "completed");
    }
    assert_eq!(execution_snapshot(&fx, bad), before);
    assert_eq!(restarted.shared.seen().len(), 2);
}

fn attention_snapshot(fx: &Fixture) -> Value {
    let rows = fx.query(
        "SELECT to_jsonb(a) FROM attention_states a WHERE state = 'blocked'",
        &[],
    );
    assert_eq!(rows.len(), 1, "one blocked recovery attention item");
    rows[0].get(0)
}

#[test]
fn recovery_persists_one_redacted_attention_item_across_starts() {
    let Some(fx) = Fixture::new() else { return };
    let loader = Loader::new(vec![definition()]);
    let initial = compose(&fx, Arc::clone(&loader), None);
    let id = approve_without_dispatch(&fx, &initial.control, PROJECT);
    let scope: Value = fx.query(
        "SELECT launch_scope FROM pipeline_executions WHERE id = $1",
        &[&id],
    )[0]
    .get(0);
    let foreign = approve_without_dispatch(&fx, &initial.control, PROJECT);
    let mut foreign_scope = scope.clone();
    foreign_scope["machine_id"] = json!(Uuid::new_v4());
    fx.query(
        "UPDATE pipeline_executions SET launch_scope = $2 WHERE id = $1 RETURNING id",
        &[&foreign, &foreign_scope],
    );
    let foreign_before = execution_snapshot(&fx, foreign);
    corrupt_scope(&fx, id);
    let before = execution_snapshot(&fx, id);
    drop(initial);

    let recover = |lease_epoch| {
        epoch(&fx, lease_epoch);
        fx.pool.rebind_fence(WriteFence::new(LEASE, lease_epoch));
        let restarted = compose(&fx, Arc::clone(&loader), None);
        let attention = attention(&fx);
        fx.run(recover_approval_continuations(
            &fx.pool,
            &restarted.control,
            &attention,
            cutoff(&fx),
        ))
        .expect("scope failure is isolated to one row");
        assert_eq!(execution_snapshot(&fx, id), before);
        assert!(!restarted.control.is_active(id));
        assert!(restarted.shared.seen().is_empty());
        attention_snapshot(&fx)
    };
    let first = recover(1);
    assert_eq!(first["payload"], json!({"execution_id": id}));
    assert!(!first.to_string().contains("synthetic-private-scope-marker"));
    assert_eq!(recover(2), first);
    fx.query(
        "UPDATE pipeline_executions SET launch_scope = $2 WHERE id = $1 RETURNING id",
        &[&id, &scope],
    );
    epoch(&fx, 3);
    fx.pool.rebind_fence(WriteFence::new(LEASE, 3));
    let restarted = compose(&fx, loader, None);
    fx.run(recover_approval_continuations(
        &fx.pool,
        &restarted.control,
        &attention(&fx),
        cutoff(&fx),
    ))
    .expect("recovery clears the repaired approval's blocked attention");
    assert!(
        fx.query(
            "SELECT 1 FROM attention_states WHERE state = 'blocked'",
            &[]
        )
        .is_empty()
    );
    assert_eq!(execution_snapshot(&fx, foreign), foreign_before);
    let durable = CompletionReads::native(Arc::clone(&fx.pool));
    let repaired = fx
        .run(
            restarted
                .waiter
                .wait(id, Some(Duration::from_secs(10)), &durable),
        )
        .unwrap();
    assert_eq!(repaired["status"], "completed");
}
