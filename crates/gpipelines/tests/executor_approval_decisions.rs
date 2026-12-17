//! The single-use approve and reject decisions over a waiting step: the rows they write, the
//! refusals, the child-session close and the project scope. Pinned to
//! `ApprovalManager.approve_step` and `reject_step`
//! (`src/gobby/workflows/pipeline/gatekeeper.py:167-247`), `consume_step_approval`
//! (`src/gobby/storage/pipeline_steps.py:155-203`), `close_pipeline_child_session`
//! (`src/gobby/storage/pipelines.py:42-56`), the Python tests
//! `tests/workflows/test_pipeline_executor_approvals.py:422-1060` and the recorded corpus
//! `tests/contracts/pipeline_execution/runtime.json` (`approvals`).
//!
//! Waiting runs are seeded through the real store, so no test here depends on the gate.

mod executor_support;

use std::sync::Arc;

use gobby_pipelines::executions::{ExecutionStatus, StepExecution, StepStatus};
use gobby_pipelines::executor::{approve_step, reject_step};
use serde_json::json;
use uuid::Uuid;

use executor_support::{
    CHILD, Fixture, Gate, LIVE_CHILD, PROJECT, Runner, Sessions, TOKEN_REFUSED, child_lookup,
    outcome, outcome_without, row, summary,
};

const TOKEN: &str = "synthetic-token-one";
const REVIEWER: &str = "synthetic-reviewer";

/// A run with a completed `first` step, waiting at `gated` under `token`.
fn waiting(fx: &Fixture, token: &str) -> Uuid {
    let run = fx.seed_run(PROJECT, "synthetic-gate", None, &json!({}));
    fx.seed_step(run, "first", StepStatus::Completed, Some("{}"), None);
    fx.wait_at(run, "gated", token);
    run
}

fn gated_row(fx: &Fixture, run: Uuid) -> StepExecution {
    fx.steps(run).pop().expect("gated step row")
}

fn status(fx: &Fixture, run: Uuid) -> &'static str {
    fx.execution(run).expect("execution row").status.as_str()
}

/// gatekeeper.py:184-199, storage/pipeline_steps.py:171-190;
/// test_pipeline_executor_approvals.py:423, 485, 524: the token is cleared, the step is
/// PENDING with its decider, and the returned execution is still waiting.
#[test]
fn approve_step_resets_the_step_and_records_the_decider() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, TOKEN);
    let result = fx.run(approve_step(&fx.store(), TOKEN, Some(REVIEWER)));
    assert_eq!(outcome_without(&result, TOKEN), "ok:waiting_approval");
    assert_eq!(result.ok().map(|execution| execution.id), Some(run));
    assert_eq!(
        summary(&fx.steps(run)),
        vec![
            row("first", "completed", None),
            row("gated", "pending", None)
        ]
    );
    let step = gated_row(&fx, run);
    assert!(step.approval_token.is_none(), "the token was not cleared");
    assert_eq!(step.approved_by.as_deref(), Some(REVIEWER));
    assert!(step.approved_at.is_some());
    assert!(step.started_at.is_some());
    assert_eq!(step.completed_at, None);
    let stored = fx.execution(run).expect("execution row");
    assert_eq!(stored.status, ExecutionStatus::WaitingApproval);
    assert!(
        stored.resume_token.as_deref() == Some(TOKEN),
        "the execution's resume token changed"
    );
}

/// storage/pipeline_steps.py:171-190: `approved_at` marks the approval, not `approved_by`,
/// which stays NULL without a decider and is stored as given when empty.
#[test]
fn approve_step_without_a_decider_still_marks_approved() {
    let Some(fx) = Fixture::new() else { return };
    for (token, decider) in [
        ("synthetic-token-none", None),
        ("synthetic-token-empty", Some("")),
    ] {
        let run = waiting(&fx, token);
        let result = fx.run(approve_step(&fx.store(), token, decider));
        assert_eq!(outcome_without(&result, token), "ok:waiting_approval");
        let step = gated_row(&fx, run);
        assert_eq!(step.status, StepStatus::Pending);
        assert_eq!(step.approved_by.as_deref(), decider);
        assert!(step.approved_at.is_some());
    }
}

/// gatekeeper.py:191-192, 229-230; test_pipeline_executor_approvals.py:467, 606: an unknown
/// token is refused by both decisions, with the sent token in the text, and writes nothing.
#[test]
fn unknown_token_is_refused_without_writes() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, TOKEN);
    let sessions = Sessions::with_live_child();
    let (steps, execution) = (fx.steps(run), fx.execution(run));
    let store = fx.store();
    let unknown = "synthetic-unknown";
    let approved = fx.run(approve_step(&store, unknown, Some(REVIEWER)));
    assert_eq!(outcome_without(&approved, unknown), TOKEN_REFUSED);
    let rejected = fx.run(reject_step(
        &store,
        Some(sessions.as_ref()),
        unknown,
        Some(REVIEWER),
    ));
    assert_eq!(outcome_without(&rejected, unknown), TOKEN_REFUSED);
    assert_eq!(fx.steps(run), steps);
    assert_eq!(fx.execution(run), execution);
    assert!(sessions.active_lookups().is_empty());
}

/// gatekeeper.py:218-247, pipeline_executor_steps.py:253-262;
/// test_pipeline_executor_approvals.py:562, 624, 661, 695, 870 and the corpus row
/// `approvals.mcp_reject.decided_database`: the step fails, the execution is cancelled, the
/// decider is only in the error text, and earlier steps keep their rows.
/// `Executor::reject` writes the same rows and closes the child through its own sessions.
#[test]
fn reject_step_fails_the_step_and_cancels_the_execution() {
    let Some(fx) = Fixture::new() else { return };
    let direct = waiting(&fx, "synthetic-token-direct");
    let result = fx.run(reject_step(
        &fx.store(),
        None,
        "synthetic-token-direct",
        Some(REVIEWER),
    ));
    assert_eq!(
        outcome_without(&result, "synthetic-token-direct"),
        "ok:cancelled"
    );
    assert_eq!(result.ok().map(|execution| execution.id), Some(direct));
    let through = waiting(&fx, "synthetic-token-through");
    let sessions = Sessions::with_live_child();
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_sessions(sessions.clone());
    let result = fx.run(executor.reject("synthetic-token-through", Some(REVIEWER)));
    assert_eq!(
        outcome_without(&result, "synthetic-token-through"),
        "ok:cancelled"
    );
    assert_eq!(result.ok().map(|execution| execution.id), Some(through));
    assert_eq!(sessions.active_lookups(), vec![child_lookup(through)]);
    assert_eq!(sessions.closed(), vec![CHILD]);
    for (run, token) in [
        (direct, "synthetic-token-direct"),
        (through, "synthetic-token-through"),
    ] {
        assert_eq!(
            summary(&fx.steps(run)),
            vec![
                row("first", "completed", None),
                row("gated", "failed", Some("Rejected by synthetic-reviewer")),
            ]
        );
        let step = gated_row(&fx, run);
        assert!(step.approval_token.is_none(), "the token was not cleared");
        assert_eq!((step.approved_by, step.approved_at), (None, None));
        assert!(step.completed_at.is_some());
        let stored = fx.execution(run).expect("execution row");
        assert_eq!(stored.status, ExecutionStatus::Cancelled);
        assert!(stored.completed_at.is_some());
        assert_eq!(stored.outputs_json, None);
        assert!(
            stored.resume_token.as_deref() == Some(token),
            "the execution's resume token changed"
        );
    }
}

/// gatekeeper.py:218-220 (`if rejected_by`): an empty decider reads as absent.
#[test]
fn reject_text_names_the_decider_only_when_given() {
    let Some(fx) = Fixture::new() else { return };
    for (token, decider, error) in [
        ("synthetic-token-none", None, "Rejected"),
        ("synthetic-token-empty", Some(""), "Rejected"),
        ("synthetic-token-space", Some(" "), "Rejected by  "),
        (
            "synthetic-token-named",
            Some(REVIEWER),
            "Rejected by synthetic-reviewer",
        ),
    ] {
        let run = waiting(&fx, token);
        let result = fx.run(reject_step(&fx.store(), None, token, decider));
        assert_eq!(outcome_without(&result, token), "ok:cancelled");
        assert_eq!(gated_row(&fx, run).error.as_deref(), Some(error));
    }
}

/// gatekeeper.py:232-247, storage/pipelines.py:42-56; test_pipeline_executor_approvals.py:945:
/// the live child session is found by its external id and closed once. No live session,
/// a failed lookup and a failed close all leave the rejection a success. When the execution
/// is already terminal the step still fails, the call is refused and nothing is closed.
#[test]
fn reject_closes_only_the_live_child_session_once() {
    let Some(fx) = Fixture::new() else { return };
    let store = fx.store();
    let reject = |sessions: &Arc<Sessions>, token: &str| {
        let sessions = Arc::clone(sessions);
        let result = fx.run(reject_step(&store, Some(sessions.as_ref()), token, None));
        outcome_without(&result, token)
    };
    let live = Sessions::with_live_child();
    let run = waiting(&fx, TOKEN);
    assert_eq!(reject(&live, TOKEN), "ok:cancelled");
    assert_eq!(live.active_lookups(), vec![child_lookup(run)]);
    assert_eq!(live.closed(), vec![CHILD]);
    assert_eq!(reject(&live, TOKEN), TOKEN_REFUSED);
    assert_eq!(live.active_lookups().len(), 1);
    assert_eq!(live.closed(), vec![CHILD]);

    let gone = Sessions::new();
    let run = waiting(&fx, "synthetic-token-gone");
    assert_eq!(reject(&gone, "synthetic-token-gone"), "ok:cancelled");
    assert_eq!(gone.active_lookups(), vec![child_lookup(run)]);
    assert!(gone.closed().is_empty());

    let unfindable = Arc::new(Sessions {
        active: Some(LIVE_CHILD),
        fail_find_active: true,
        ..Sessions::default()
    });
    waiting(&fx, "synthetic-token-lookup");
    assert_eq!(
        reject(&unfindable, "synthetic-token-lookup"),
        "ok:cancelled"
    );
    assert!(unfindable.closed().is_empty());

    let unclosable = Arc::new(Sessions {
        active: Some(LIVE_CHILD),
        fail_close: true,
        ..Sessions::default()
    });
    waiting(&fx, "synthetic-token-close");
    assert_eq!(reject(&unclosable, "synthetic-token-close"), "ok:cancelled");
    assert_eq!(unclosable.closed(), vec![CHILD]);

    let ended = Sessions::with_live_child();
    let run = waiting(&fx, "synthetic-token-ended");
    fx.run(store.update_execution_status(run, ExecutionStatus::Cancelled, None, None))
        .expect("cancel the run");
    assert_eq!(
        reject(&ended, "synthetic-token-ended"),
        format!("err:Invalid:Execution {run} not found")
    );
    assert_eq!(gated_row(&fx, run).status, StepStatus::Failed);
    assert!(ended.active_lookups().is_empty());
    assert!(ended.closed().is_empty());
}

/// gatekeeper.py:184-192, 222-230; test_pipeline_executor_approvals.py:923, 982 and the
/// corpus rows `approvals.*.reused_token`: either decision uses the token up for both.
#[test]
fn reject_after_approve_and_approve_after_reject_are_refused() {
    let Some(fx) = Fixture::new() else { return };
    let store = fx.store();
    let approved = waiting(&fx, "synthetic-token-approved");
    let token = "synthetic-token-approved";
    let first = fx.run(approve_step(&store, token, Some(REVIEWER)));
    assert_eq!(outcome_without(&first, token), "ok:waiting_approval");
    fx.run(store.update_execution_status(approved, ExecutionStatus::Completed, None, None))
        .expect("complete the run");
    let steps = fx.steps(approved);
    let late = fx.run(reject_step(&store, None, token, Some(REVIEWER)));
    assert_eq!(outcome_without(&late, token), TOKEN_REFUSED);
    let twice = fx.run(approve_step(&store, token, None));
    assert_eq!(outcome_without(&twice, token), TOKEN_REFUSED);
    assert_eq!(fx.steps(approved), steps);
    assert_eq!(status(&fx, approved), "completed");

    let rejected = waiting(&fx, "synthetic-token-rejected");
    let token = "synthetic-token-rejected";
    let first = fx.run(reject_step(&store, None, token, Some(REVIEWER)));
    assert_eq!(outcome_without(&first, token), "ok:cancelled");
    let steps = fx.steps(rejected);
    let late = fx.run(approve_step(&store, token, Some(REVIEWER)));
    assert_eq!(outcome_without(&late, token), TOKEN_REFUSED);
    assert_eq!(fx.steps(rejected), steps);
    assert_eq!(status(&fx, rejected), "cancelled");
}

/// storage/pipeline_steps.py:176-203 (one guarded UPDATE);
/// test_pipeline_executor_approvals.py:1003: of two concurrent approvals one wins and the
/// other gets the token refusal.
#[test]
fn concurrent_approvals_have_one_winner() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, TOKEN);
    let outcomes = fx.run(async {
        let calls = ["reviewer-a", "reviewer-b"].map(|decider| {
            let store = fx.store();
            tokio::spawn(async move {
                let result = approve_step(&store, TOKEN, Some(decider)).await;
                (decider, outcome_without(&result, TOKEN))
            })
        });
        let mut outcomes = Vec::new();
        for call in calls {
            outcomes.push(call.await.expect("approval task"));
        }
        outcomes
    });
    let mut texts: Vec<&str> = outcomes.iter().map(|(_, text)| text.as_str()).collect();
    texts.sort_unstable();
    assert_eq!(texts, vec![TOKEN_REFUSED, "ok:waiting_approval"]);
    let winner = outcomes
        .iter()
        .find(|(_, text)| text.starts_with("ok:"))
        .map(|(decider, _)| (*decider).to_owned());
    let step = gated_row(&fx, run);
    assert_eq!(step.status, StepStatus::Pending);
    assert_eq!(step.approved_by, winner);
}

/// storage/pipeline_steps.py:174-175, 185-189: an unscoped store tests `project_id IS NULL`
/// and a foreign one tests another project, so both refuse a live token. The token still
/// works in its own project.
#[test]
fn unscoped_and_foreign_stores_cannot_decide() {
    let Some(fx) = Fixture::new() else { return };
    let run = waiting(&fx, TOKEN);
    let steps = fx.steps(run);
    for scope in [None, Some(Uuid::nil())] {
        let store = fx.store_for(scope);
        let approved = fx.run(approve_step(&store, TOKEN, Some(REVIEWER)));
        assert_eq!(outcome_without(&approved, TOKEN), TOKEN_REFUSED);
        let rejected = fx.run(reject_step(&store, None, TOKEN, Some(REVIEWER)));
        assert_eq!(outcome_without(&rejected, TOKEN), TOKEN_REFUSED);
        assert_eq!(fx.steps(run), steps);
        assert_eq!(status(&fx, run), "waiting_approval");
    }
    let owned = fx.run(approve_step(&fx.store(), TOKEN, None));
    assert_eq!(outcome(&owned), "ok:waiting_approval");
}
