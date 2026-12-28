//! Approval expiry: the atomic store write and one pass over the overdue steps. Pinned to
//! `expire_approval_timeout` (`src/gobby/storage/pipelines.py:58-75`), the loop body
//! `src/gobby/runner_maintenance/storage_hygiene.py:182-205`, the Python tests
//! `tests/storage/test_pipeline_storage.py:1079-1165` and
//! `tests/test_runner_approval_timeout.py:37-52` and the recorded corpus
//! `tests/contracts/pipeline_execution/runtime.json` (`approval_expiry`).
//!
//! Waiting runs are seeded through the real store, with `started_at` moved into the past.

mod executor_support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::domain_error::DomainError;
use gobby_pipelines::executions::{ExecutionStatus, StepExecution, StepStatus, StepUpdate};
use gobby_pipelines::executor::{ExpiryPass, approve_step, expire_approval_timeouts, reject_step};
use serde_json::json;
use uuid::Uuid;

use executor_support::{
    CHILD, Fixture, LIVE_CHILD, PROJECT, Sessions, TOKEN_REFUSED, child_lookup, outcome_without,
    row, summary,
};

const TOKEN: &str = "synthetic-token-one";
const OTHER: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0002);
const TIMED_OUT: &str = "Approval timed out";

/// A run of `project` waiting at `step_id`, started `age` seconds ago with a 10 s timeout.
fn overdue(fx: &Fixture, project: Uuid, step_id: &str, token: &str, age: u32) -> (Uuid, i32) {
    let run = fx.seed_run(project, "synthetic-gate", None, &json!({}));
    let step = fx.wait_at(run, step_id, token);
    fx.sql(&format!(
        "UPDATE step_executions
         SET approval_timeout_seconds = 10,
             started_at = statement_timestamp() - make_interval(secs => {age})
         WHERE id = {step}"
    ));
    (run, step)
}

/// The daemon's expiry loop runs over every project (test_runner_approval_timeout.py:52).
fn expire(fx: &Fixture, step: i32, run: Uuid) -> Result<(), DomainError> {
    fx.run(fx.store_for(None).expire_approval_timeout(step, run))
}

fn pass(fx: &Fixture, scope: Option<Uuid>, sessions: &Arc<Sessions>, limit: i64) -> ExpiryPass {
    let store = fx.store_for(scope);
    fx.run(expire_approval_timeouts(
        &store,
        Some(sessions.as_ref()),
        limit,
    ))
    .expect("expiry pass")
}

fn expired(step_id: &str, run: Uuid) -> (String, Uuid) {
    (step_id.to_owned(), run)
}

fn only_step(fx: &Fixture, run: Uuid) -> StepExecution {
    fx.steps(run).pop().expect("step row")
}

fn status(fx: &Fixture, run: Uuid) -> &'static str {
    fx.execution(run).expect("execution row").status.as_str()
}

/// storage/pipelines.py:58-74; test_pipeline_storage.py:1115-1127 and the corpus row
/// `approval_expiry.expired_database`: both rows are terminal, nobody is named as the
/// decider, and the used-up token stays on both rows.
#[test]
fn expiry_fails_the_step_and_cancels_the_execution() {
    let Some(fx) = Fixture::new() else { return };
    let (run, step) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    expire(&fx, step, run).expect("expire the approval");
    assert_eq!(
        summary(&fx.steps(run)),
        vec![row("gated", "failed", Some(TIMED_OUT))]
    );
    let stored = only_step(&fx, run);
    assert!(stored.completed_at.is_some());
    assert_eq!((stored.approved_by, stored.approved_at), (None, None));
    assert!(
        stored.approval_token.as_deref() == Some(TOKEN),
        "expiry changed the step's token"
    );
    let execution = fx.execution(run).expect("execution row");
    assert_eq!(execution.status, ExecutionStatus::Cancelled);
    assert!(execution.completed_at.is_some());
    assert_eq!(execution.outputs_json, None);
    assert!(
        execution.resume_token.as_deref() == Some(TOKEN),
        "expiry changed the execution's token"
    );
}

/// storage/pipelines.py:42-56, 75; test_pipeline_storage.py:1129: the pass closes the live
/// child session once. A failed lookup or close, or no session manager, does not fail the
/// expiry.
#[test]
fn expiry_closes_the_child_session() {
    let Some(fx) = Fixture::new() else { return };
    let (run, _) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let live = Sessions::with_live_child();
    let first = pass(&fx, None, &live, 100);
    assert_eq!(first.expired, vec![expired("gated", run)]);
    assert!(first.failed.is_empty());
    assert_eq!(live.active_lookups(), vec![child_lookup(run)]);
    assert_eq!(live.closed(), vec![CHILD]);
    assert_eq!(pass(&fx, None, &live, 100), ExpiryPass::default());
    assert_eq!(live.closed(), vec![CHILD]);

    for (token, sessions) in [
        (
            "synthetic-token-lookup",
            Sessions {
                active: Some(LIVE_CHILD),
                fail_find_active: true,
                ..Sessions::default()
            },
        ),
        (
            "synthetic-token-close",
            Sessions {
                active: Some(LIVE_CHILD),
                fail_close: true,
                ..Sessions::default()
            },
        ),
    ] {
        let (run, _) = overdue(&fx, PROJECT, "gated", token, 60);
        let result = pass(&fx, None, &Arc::new(sessions), 100);
        assert_eq!(result.expired, vec![expired("gated", run)]);
        assert!(result.failed.is_empty());
        assert_eq!(status(&fx, run), "cancelled");
    }

    let (run, _) = overdue(&fx, PROJECT, "gated", "synthetic-token-alone", 60);
    let result = fx.run(expire_approval_timeouts(&fx.store_for(None), None, 100));
    assert_eq!(
        result.map(|pass| pass.expired),
        Ok(vec![expired("gated", run)])
    );
}

/// storage/pipelines.py:66-67: a step row that does not exist is refused and the execution
/// keeps waiting.
#[test]
fn missing_step_is_refused() {
    let Some(fx) = Fixture::new() else { return };
    let (run, step) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let missing = step + 1000;
    let result = expire(&fx, missing, run);
    assert_eq!(
        result.map_err(|error| error.to_string()),
        Err(format!("Step execution {missing} not found"))
    );
    assert_eq!(status(&fx, run), "waiting_approval");
    assert_eq!(
        summary(&fx.steps(run)),
        vec![row("gated", "waiting_approval", None)]
    );
}

/// storage/pipelines.py:60-74, storage/pipeline_executions.py:188-218 (a terminal row takes
/// no update); test_pipeline_storage.py:1079: the execution is refused with Python's text and
/// the step write is rolled back with it.
#[test]
fn missing_or_terminal_execution_rolls_the_step_back() {
    let Some(fx) = Fixture::new() else { return };
    let refusal = |run: Uuid| Err(format!("Pipeline execution {run} not found"));
    let (run, step) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let before = fx.steps(run);
    let missing = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0099);
    let result = expire(&fx, step, missing).map_err(|error| error.to_string());
    assert_eq!(result, refusal(missing));
    assert_eq!(fx.steps(run), before);
    assert_eq!(status(&fx, run), "waiting_approval");

    for (terminal, token) in [
        (ExecutionStatus::Cancelled, "synthetic-token-cancelled"),
        (ExecutionStatus::Completed, "synthetic-token-completed"),
        (ExecutionStatus::Failed, "synthetic-token-failed"),
    ] {
        let (run, step) = overdue(&fx, PROJECT, "gated", token, 60);
        fx.run(
            fx.store()
                .update_execution_status(run, terminal, None, None),
        )
        .expect("end the run");
        let before = (fx.steps(run), fx.execution(run));
        let result = expire(&fx, step, run).map_err(|error| error.to_string());
        assert_eq!(result, refusal(run));
        assert_eq!((fx.steps(run), fx.execution(run)), before);
    }
}

/// Diverges from Python by coordinator ruling fe695a08. `storage/pipelines.py:61-65` updates
/// the step by id alone, so a decision made after the overdue steps were listed is
/// overwritten and its run cancelled. Here a step that is no longer waiting is refused with
/// the missing-step text, and neither row changes.
#[test]
fn decided_step_is_never_overwritten() {
    let Some(fx) = Fixture::new() else { return };
    for decided in [
        StepStatus::Pending,
        StepStatus::Running,
        StepStatus::Completed,
        StepStatus::Failed,
        StepStatus::Skipped,
        StepStatus::Cancelled,
    ] {
        let token = format!("synthetic-token-{}", decided.as_str());
        let (run, step) = overdue(&fx, PROJECT, "gated", &token, 60);
        let update = StepUpdate {
            status: Some(decided),
            ..StepUpdate::default()
        };
        fx.run(fx.store().update_step_execution(step, update))
            .expect("decide the step");
        fx.run(
            fx.store()
                .update_execution_status(run, ExecutionStatus::Running, None, None),
        )
        .expect("resume the run");
        let before = (fx.steps(run), fx.execution(run));
        let result = expire(&fx, step, run).map_err(|error| error.to_string());
        assert_eq!(
            result,
            Err(format!("Step execution {step} not found")),
            "{decided:?}"
        );
        assert_eq!((fx.steps(run), fx.execution(run)), before, "{decided:?}");
    }
}

/// storage_hygiene.py:188-205; test_runner_approval_timeout.py:37,
/// test_pipeline_storage.py:1079: a step that cannot be expired is reported, keeps waiting
/// and closes nothing, and the pass goes on. The next pass retries it. The failure is a
/// trigger that refuses the execution write.
#[test]
fn one_failure_does_not_end_the_pass() {
    let Some(fx) = Fixture::new() else { return };
    let (stuck, stuck_step) = overdue(&fx, PROJECT, "stuck", "synthetic-token-stuck", 120);
    let (run, _) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let before = (fx.steps(stuck), fx.execution(stuck));
    fx.sql(&format!(
        "CREATE FUNCTION synthetic_refusal() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'synthetic refusal'; END $$;
         CREATE TRIGGER synthetic_refusal BEFORE UPDATE ON pipeline_executions
             FOR EACH ROW WHEN (OLD.id = '{stuck}') EXECUTE FUNCTION synthetic_refusal();"
    ));
    let sessions = Sessions::with_live_child();
    let first = pass(&fx, None, &sessions, 100);
    assert_eq!(first.expired, vec![expired("gated", run)]);
    let failed: Vec<i32> = first.failed.iter().map(|(step, _)| *step).collect();
    assert_eq!(failed, vec![stuck_step]);
    assert_eq!((fx.steps(stuck), fx.execution(stuck)), before);
    assert_eq!(status(&fx, run), "cancelled");
    assert_eq!(sessions.active_lookups(), vec![child_lookup(run)]);

    fx.sql("DROP TRIGGER synthetic_refusal ON pipeline_executions");
    let second = pass(&fx, None, &sessions, 100);
    assert_eq!(second.expired, vec![expired("stuck", stuck)]);
    assert!(second.failed.is_empty());
    assert_eq!(status(&fx, stuck), "cancelled");
}

/// storage_hygiene.py:24, 183-187, storage/pipeline_steps.py:219-238;
/// test_runner_approval_timeout.py:52: an unscoped pass expires the oldest steps of every
/// project up to the limit, and a scoped pass only its own project's.
#[test]
fn pass_honors_limit_and_unscoped_store() {
    let Some(fx) = Fixture::new() else { return };
    fx.sql(&format!(
        "INSERT INTO projects (id, name) VALUES ('{OTHER}', 'other project')"
    ));
    let (newest, _) = overdue(&fx, PROJECT, "newest", "synthetic-token-newest", 60);
    let (middle, _) = overdue(&fx, PROJECT, "middle", "synthetic-token-middle", 120);
    let (oldest, _) = overdue(&fx, OTHER, "oldest", "synthetic-token-oldest", 240);
    let sessions = Sessions::new();
    let first = pass(&fx, None, &sessions, 2);
    assert_eq!(
        first.expired,
        vec![expired("oldest", oldest), expired("middle", middle)]
    );
    assert_eq!(status(&fx, newest), "waiting_approval");

    let (foreign, foreign_step) = overdue(&fx, OTHER, "foreign", "synthetic-token-foreign", 240);
    let scoped = pass(&fx, Some(PROJECT), &sessions, 100);
    assert_eq!(scoped.expired, vec![expired("newest", newest)]);
    let untouched = only_step(&fx, foreign);
    assert_eq!(untouched.id, foreign_step);
    assert_eq!(untouched.status, StepStatus::WaitingApproval);
}

/// storage/pipeline_steps.py:185-186: the expired step keeps its token but no longer waits,
/// so neither decision accepts it and the rows do not change.
#[test]
fn expired_token_cannot_be_approved() {
    let Some(fx) = Fixture::new() else { return };
    let (run, _) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let result = pass(&fx, None, &Sessions::new(), 100);
    assert_eq!(result.expired, vec![expired("gated", run)]);
    let before = (fx.steps(run), fx.execution(run));
    let store = fx.store();
    let approved = fx.run(approve_step(&store, TOKEN, None));
    assert_eq!(outcome_without(&approved, TOKEN), TOKEN_REFUSED);
    let rejected = fx.run(reject_step(&store, None, TOKEN, None));
    assert_eq!(outcome_without(&rejected, TOKEN), TOKEN_REFUSED);
    assert_eq!((fx.steps(run), fx.execution(run)), before);
}

#[test]
fn overdue_unswept_token_cannot_resume_execution() {
    let Some(fx) = Fixture::new() else { return };
    let (run, _) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let before = (fx.steps(run), fx.execution(run));
    let approved = fx.run(approve_step(&fx.store(), TOKEN, None));
    assert_eq!(outcome_without(&approved, TOKEN), TOKEN_REFUSED);
    assert_eq!((fx.steps(run), fx.execution(run)), before);
}

#[test]
fn overdue_unswept_token_cannot_cancel_execution() {
    let Some(fx) = Fixture::new() else { return };
    let (run, _) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let before = (fx.steps(run), fx.execution(run));
    let sessions = Sessions::with_live_child();
    let rejected = fx.run(reject_step(
        &fx.store(),
        Some(sessions.as_ref()),
        TOKEN,
        None,
    ));
    assert_eq!(outcome_without(&rejected, TOKEN), TOKEN_REFUSED);
    assert_eq!((fx.steps(run), fx.execution(run)), before);
    assert!(sessions.active_lookups().is_empty());
    assert!(sessions.closed().is_empty());
}

#[test]
fn token_can_be_consumed_before_the_deadline() {
    let Some(fx) = Fixture::new() else { return };
    let (run, _) = overdue(&fx, PROJECT, "gated", TOKEN, 0);
    let approved = fx.run(approve_step(&fx.store(), TOKEN, None));
    assert_eq!(outcome_without(&approved, TOKEN), "ok:waiting_approval");
    assert_eq!(only_step(&fx, run).status, StepStatus::Pending);
    assert!(only_step(&fx, run).approval_token.is_none());
}

#[test]
fn approval_deadline_is_checked_after_waiting_for_the_step_lock() {
    let Some(fx) = Fixture::new() else { return };
    let (run, step) = overdue(&fx, PROJECT, "gated", TOKEN, 5);
    let before = (fx.steps(run), fx.execution(run));
    fx.sql(&format!(
        "BEGIN; SELECT id FROM step_executions WHERE id = {step} FOR UPDATE"
    ));
    let store = fx.store();
    let decision = fx.spawn(async move { approve_step(&store, TOKEN, None).await });
    let limit = Instant::now() + Duration::from_secs(8);
    let mut observe = fx.run(async { tokio::time::interval(Duration::from_millis(25)) });
    let mut blocked_before_deadline = false;
    loop {
        assert!(
            Instant::now() < limit,
            "observe the lock and database deadline"
        );
        fx.run(observe.tick());
        let state = fx.query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
             ), started_at + approval_timeout_seconds * INTERVAL '1 second' <= clock_timestamp()
             FROM step_executions WHERE id = $1",
            &[&step],
        );
        let blocked: bool = state.get(0);
        let expired: bool = state.get(1);
        assert!(
            !decision.is_finished(),
            "decision completed while the step was locked"
        );
        blocked_before_deadline |= blocked && !expired;
        if expired {
            assert!(
                blocked_before_deadline && blocked,
                "observe the live decision wait past the deadline"
            );
            break;
        }
    }
    fx.sql("COMMIT");
    let approved = fx.run(decision).expect("approval command finished");
    assert_eq!(outcome_without(&approved, TOKEN), TOKEN_REFUSED);
    assert_eq!((fx.steps(run), fx.execution(run)), before);
}

/// Port rule, narrower than storage/pipelines.py:42-56: an external id and source can name a
/// session of another owner, so a live session is closed only when the stored execution row
/// names it. Another live session and a row without a session are looked up and left open, and
/// the rejection or expiry still succeeds.
#[test]
fn only_the_session_on_the_execution_row_is_closed() {
    let Some(fx) = Fixture::new() else { return };
    let foreign = gobby_pipelines::executor::SessionRecord {
        id: executor_support::CALLER,
        parent_session_id: None,
    };
    let mut seen = Vec::new();
    let mut wanted = Vec::new();
    for (case, live, unowned) in [("mismatch", foreign, false), ("null", LIVE_CHILD, true)] {
        for decision in ["reject", "expiry"] {
            let token = format!("synthetic-token-{case}-{decision}");
            let (run, step) = overdue(&fx, PROJECT, "gated", &token, 60);
            if decision == "reject" {
                fx.sql(&format!(
                    "UPDATE step_executions SET started_at = clock_timestamp() WHERE id = '{step}'"
                ));
            }
            if unowned {
                fx.sql(&format!(
                    "UPDATE pipeline_executions SET session_id = NULL WHERE id = '{run}'"
                ));
            }
            let stored = fx.execution(run).expect("execution row").session_id;
            assert_eq!(stored, (!unowned).then_some(CHILD));
            let sessions = Arc::new(Sessions {
                active: Some(live),
                ..Sessions::default()
            });
            if decision == "reject" {
                let store = fx.store();
                let result = fx.run(reject_step(&store, Some(sessions.as_ref()), &token, None));
                assert_eq!(outcome_without(&result, &token), "ok:cancelled");
            } else {
                let result = pass(&fx, None, &sessions, 100);
                assert_eq!(result.expired, vec![expired("gated", run)]);
                assert!(result.failed.is_empty());
            }
            assert_eq!(status(&fx, run), "cancelled");
            assert_eq!(sessions.active_lookups(), vec![child_lookup(run)]);
            seen.push((case, decision, sessions.closed()));
            wanted.push((case, decision, Vec::new()));
        }
    }
    assert_eq!(seen, wanted);
}

/// Port rule: storage/pipelines.py:60-75 trusts its caller to pair the two ids. Here a waiting
/// step of another run, in this project or another, is refused with the missing-execution text
/// under either store scope, and all rows stay as they were.
#[test]
fn step_of_another_run_is_never_expired() {
    let Some(fx) = Fixture::new() else { return };
    fx.sql(&format!(
        "INSERT INTO projects (id, name) VALUES ('{OTHER}', 'other project')"
    ));
    let (run, _) = overdue(&fx, PROJECT, "gated", TOKEN, 60);
    let (sibling, sibling_step) = overdue(&fx, PROJECT, "gated", "synthetic-token-sibling", 60);
    let (foreign, foreign_step) = overdue(&fx, OTHER, "gated", "synthetic-token-foreign", 60);
    let rows = || [run, sibling, foreign].map(|id| (fx.steps(id), fx.execution(id)));
    let before = rows();
    for scope in [None, Some(PROJECT)] {
        for step in [sibling_step, foreign_step] {
            let result = fx.run(fx.store_for(scope).expire_approval_timeout(step, run));
            assert_eq!(
                result.map_err(|error| error.to_string()),
                Err(format!("Pipeline execution {run} not found"))
            );
            assert!(rows() == before, "a mismatched pair changed a row");
        }
    }
}
