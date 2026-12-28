use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_daemon::pipeline_host::{CompletionReads, recover_approval_continuations};
use gobby_pipelines::executions::ExecutionStore;
use gobby_pipelines::executor::approve_step;

use super::*;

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
    let store = ExecutionStore::new(Arc::clone(&fx.pool), Some(project)).on_machine(MACHINE);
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

fn attention(fx: &Fixture) -> AttentionStore {
    AttentionStore::new(
        Arc::clone(&fx.pool),
        || (Utc::now(), Instant::now()),
        |_| Box::pin(async {}),
    )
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
}
