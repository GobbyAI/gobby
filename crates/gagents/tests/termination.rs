use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_agents::capture::{
    CapturedOutput, EndedRun, HOST_DEADLINE, Held, RunTerminal, RunTermination, STOP_CEILING,
    StopEffect, StopFailure, StopOutcome, StoppedTerminal, TerminalIncarnation, capture_then_stop,
    terminate_run,
};
use gobby_agents::completion_wait::{CompletionWaiter, DurableCompletion};
use gobby_agents::effects::EffectFailure;
use gobby_agents::retry::{
    TerminationCandidate, TerminationRetry, retry_termination, termination_candidates,
};
use gobby_agents::run_outcome::{RunOutcomes, get_run_outcome};
use gobby_agents::runs::{
    RunReadError, RunStatus, TerminalAction,
    completion::{
        CompletionDelivery, CompletionHandoff, CompletionRefusal, ComposedResult, ExitFacts,
        compose_exit,
    },
};
use gobby_agents::structured_end::{ClaimRelease, StructuredEnd, end_structured_run};
use gobby_agents::termination::{
    CaptureState, EndedRunAction, EndedRunOutcome, EndedSessionRun, IntentOutcome,
    SandboxViolations, TerminalCapture, TerminationIntent, record_termination_intent,
    store_capture, terminate_ended_session_run,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::{StaleAuthority, WriteFence};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::StatusSink;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{HubGuard, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "termination/blocked_run.rs"]
mod blocked_run;
#[path = "termination/execution.rs"]
mod execution;
#[path = "termination/host_binding.rs"]
mod host_binding;
#[path = "termination/release.rs"]
mod release;
#[path = "termination/retry_selection.rs"]
mod retry_selection;
#[path = "termination/self_end.rs"]
mod self_end;
#[path = "termination/spawned_clear.rs"]
mod spawned_clear;
#[path = "termination/stop_lock.rs"]
mod stop_lock;

const PARENT: Uuid = Uuid::from_u128(301);
const RUN: Uuid = Uuid::from_u128(401);
const SUMMARY: &str = "synthetic summary";
const STORED_RESULT: &str = "prior synthetic result";
const FAIL_REASON: &str = "synthetic failure";
const DEPLOYMENT: &str = "0123456789abcdef";
const READ_ROW: &str = "SELECT to_jsonb(run)::text FROM agent_runs AS run WHERE id = $1";

struct Fixture {
    database: RunDatabase,
    _guard: HubGuard,
}

impl Fixture {
    fn new() -> Self {
        let url = database_url_for_tests().expect("isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("protected test hub");
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("isolated migrated fixture");
        let mut client = connect_readwrite_without_grant(database.url()).expect("seed connection");
        client
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES
                   ('50000000-0000-0000-0000-000000000001', 'ended-run@example.test',
                    'Synthetic', 'synthetic');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES
                   ('60000000-0000-0000-0000-000000000001', 'ended-run',
                    '50000000-0000-0000-0000-000000000001');
                 INSERT INTO projects (id, name) VALUES
                   ('10000000-0000-0000-0000-000000000001', 'ended-run');
                 INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                   ('{PARENT}', 'ended-run-parent', '60000000-0000-0000-0000-000000000001',
                    'codex', '10000000-0000-0000-0000-000000000001', 1, 'active');
                 INSERT INTO deployment_runtime
                   (deployment_token, fencing_epoch, grant_signing_secret) VALUES
                   ('{DEPLOYMENT}', 1, 'synthetic');"
            ))
            .expect("ordinary fixture rows");
        Self {
            database,
            _guard: guard,
        }
    }

    /// Seed a run and its own session, each naming the other.
    fn seed_run(&self, run_id: Uuid, status: &str, pending_action: Option<&str>) {
        let session = session_for(run_id);
        let mut client =
            connect_readwrite_without_grant(self.database.url()).expect("seed run connection");
        client
            .batch_execute(&format!(
                "INSERT INTO sessions
                   (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                   ('{session}', 'ended-run-{run_id}', '60000000-0000-0000-0000-000000000001',
                    'codex', '10000000-0000-0000-0000-000000000001', {}, 'active');",
                run_id.as_u128()
            ))
            .expect("seed the run's session");
        client
            .execute(
                "INSERT INTO agent_runs
                   (id, machine_id, parent_session_id, child_session_id, provider, prompt, status,
                    result, error, pid, tool_calls_count, turns_used, completed_at,
                    pending_terminal_action)
                 VALUES ($1, '60000000-0000-0000-0000-000000000001', $2, $3, 'fixture', '', $4,
                    $5, 'prior synthetic error', 4242, 1, 2,
                    CASE WHEN $4 IN ('pending', 'running') THEN NULL ELSE to_timestamp(42) END,
                    $6)",
                &[
                    &run_id,
                    &PARENT,
                    &session,
                    &status,
                    &STORED_RESULT,
                    &pending_action,
                ],
            )
            .expect("seed synthetic run");
        self.change_binding(&format!(
            "UPDATE sessions SET agent_run_id = '{run_id}' WHERE id = '{session}'"
        ));
    }

    fn change_binding(&self, statement: &str) {
        let mut client =
            connect_readwrite_without_grant(self.database.url()).expect("binding connection");
        assert_eq!(
            client.execute(statement, &[]).expect("change binding"),
            1,
            "{statement}"
        );
    }

    fn pool(&self, application_name: &str) -> Pool {
        Pool::build(
            self.database.url(),
            PoolSettings {
                max_size: 2,
                application_name: application_name.into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool")
    }

    /// Bound to the epoch the fixture's deployment row holds.
    fn armed_pool(&self, application_name: &str) -> Pool {
        self.pool(application_name)
            .with_fence(WriteFence::new(DEPLOYMENT, 1))
    }

    fn teardown(self) {
        self.database.teardown().expect("remove isolated fixture");
    }
}

fn session_for(run_id: Uuid) -> Uuid {
    Uuid::from_u128(run_id.as_u128() + 1000)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime")
}

async fn read_row(pool: &Pool, run_id: Uuid) -> Option<Value> {
    let row: Option<String> = pool
        .read_snapshot(async |tx| -> Result<_, TransactionError> {
            Ok(tx
                .query_opt(READ_ROW, &[&run_id])
                .await?
                .map(|row| row.get(0)))
        })
        .await
        .expect("read stored run");
    row.map(|row| serde_json::from_str(&row).expect("decode stored run"))
}

#[derive(Debug, PartialEq, Eq)]
struct Delivery {
    handoff: CompletionHandoff,
    stored_status: Option<String>,
}

struct Recorder {
    observer: Pool,
    run_id: Uuid,
    deliveries: Mutex<Vec<Delivery>>,
    admission_closed: bool,
}

impl Recorder {
    fn new(fixture: &Fixture, run_id: Uuid, admission_closed: bool) -> Self {
        Self {
            observer: fixture.pool("gobby-gdaemon-ended-run-delivery-observer"),
            run_id,
            deliveries: Mutex::new(Vec::new()),
            admission_closed,
        }
    }

    fn finish(self) -> Vec<Delivery> {
        self.deliveries.into_inner().expect("delivery recorder")
    }
}

impl CompletionDelivery for Recorder {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            // This pool has its own connection, so it can only see committed state.
            let stored_status = read_row(&self.observer, self.run_id)
                .await
                .and_then(|row| row["status"].as_str().map(str::to_owned));
            self.deliveries
                .lock()
                .expect("delivery recorder")
                .push(Delivery {
                    handoff,
                    stored_status,
                });
            if self.admission_closed {
                Err(CompletionRefusal::AdmissionClosed)
            } else {
                Ok(())
            }
        })
    }
}

fn expected_delivery(run_id: Uuid, status: &str) -> Delivery {
    Delivery {
        handoff: CompletionHandoff::Composed {
            run_id,
            result: Some(ComposedResult {
                status: status.into(),
                run_id,
                dirty_paths: None,
                terminal_reason: None,
                incomplete_step: None,
                remediation: None,
                signoff_message: None,
                error: None,
            }),
            message: format!("Agent {run_id} completed with status {status}"),
        },
        stored_status: Some(status.into()),
    }
}

fn complete_request(run_id: Uuid) -> EndedSessionRun<'static> {
    EndedSessionRun {
        run_id,
        session_id: session_for(run_id),
        action: EndedRunAction::Complete,
        result: Some(SUMMARY),
        tool_calls_count: 7,
        turns_used: 3,
        sandbox_violations: None,
        held_terminals: &[],
    }
}

fn ignore_transitions() -> StatusSink {
    Arc::new(|_| {})
}

fn assert_completed_row(row: &Value) {
    assert_eq!(row["status"], json!("success"));
    assert_eq!(row["result"], json!(SUMMARY));
    assert_eq!(row["tool_calls_count"], json!(7));
    assert_eq!(row["turns_used"], json!(3));
    assert!(row["completed_at"].is_string());
    assert_eq!(row.get("error"), Some(&Value::Null));
    assert_eq!(row.get("pid"), Some(&Value::Null));
}

#[test]
fn completes_pending_and_running_before_delivery() {
    let fixture = Fixture::new();
    let pending_run = RUN;
    let running_run = Uuid::from_u128(402);
    fixture.seed_run(pending_run, "pending", None);
    fixture.seed_run(running_run, "running", None);
    let actual = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let mut actual = Vec::new();
        for run_id in [pending_run, running_run] {
            let recorder = Recorder::new(&fixture, run_id, false);
            let outcome = terminate_ended_session_run(
                &pool,
                &recorder,
                ignore_transitions(),
                &complete_request(run_id),
            )
            .await
            .expect("end active run");
            let row = read_row(&pool, run_id).await.expect("stored run");
            actual.push((outcome, row, recorder.finish()));
        }
        actual
    });
    fixture.teardown();
    assert_eq!(
        actual
            .iter()
            .map(|(outcome, _, _)| *outcome)
            .collect::<Vec<_>>(),
        [EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }; 2]
    );
    for ((_, row, deliveries), run_id) in actual.iter().zip([pending_run, running_run]) {
        assert_completed_row(row);
        assert_eq!(deliveries, &[expected_delivery(run_id, "success")]);
    }
}

#[test]
fn fails_active_run_and_preserves_result_when_none_is_supplied() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let request = EndedSessionRun {
        action: EndedRunAction::Fail {
            reason: FAIL_REASON,
        },
        result: None,
        ..complete_request(RUN)
    };
    let (outcome, row, deliveries) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let recorder = Recorder::new(&fixture, RUN, false);
        let outcome = terminate_ended_session_run(&pool, &recorder, ignore_transitions(), &request)
            .await
            .expect("fail active run");
        let row = read_row(&pool, RUN).await.expect("stored run");
        (outcome, row, recorder.finish())
    });
    fixture.teardown();
    assert_eq!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Error
        }
    );
    assert_eq!(row["status"], json!("error"));
    assert_eq!(row["error"], json!(FAIL_REASON));
    assert_eq!(row["result"], json!(STORED_RESULT));
    assert_eq!(row["tool_calls_count"], json!(7));
    assert_eq!(row["turns_used"], json!(3));
    assert!(row["completed_at"].is_string());
    assert_eq!(row.get("pid"), Some(&Value::Null));
    assert_eq!(deliveries, [expected_delivery(RUN, "error")]);
}

#[test]
fn already_terminal_delivers_stored_status_without_mutating_the_row() {
    let fixture = Fixture::new();
    let cases = [
        (RUN, "success", RunStatus::Success),
        (Uuid::from_u128(402), "error", RunStatus::Error),
        (Uuid::from_u128(403), "timeout", RunStatus::Timeout),
        (Uuid::from_u128(404), "cancelled", RunStatus::Cancelled),
    ];
    for (run_id, label, _) in cases {
        fixture.seed_run(run_id, label, None);
    }
    let actual = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let mut actual = Vec::new();
        for (run_id, _, _) in cases {
            let before = read_row(&pool, run_id)
                .await
                .expect("stored run before entry");
            let recorder = Recorder::new(&fixture, run_id, false);
            let outcome = terminate_ended_session_run(
                &pool,
                &recorder,
                ignore_transitions(),
                &complete_request(run_id),
            )
            .await
            .expect("inspect terminal run");
            let after = read_row(&pool, run_id)
                .await
                .expect("stored run after entry");
            actual.push((outcome, before, after, recorder.finish()));
        }
        actual
    });
    fixture.teardown();
    assert_eq!(
        actual
            .iter()
            .map(|(outcome, _, _, _)| *outcome)
            .collect::<Vec<_>>(),
        cases.map(|(_, _, status)| EndedRunOutcome::AlreadyTerminal { status })
    );
    for ((_, before, after, deliveries), (run_id, label, _)) in actual.iter().zip(cases) {
        assert_eq!(after, before, "{label}");
        assert_eq!(deliveries, &[expected_delivery(run_id, label)]);
    }
}

#[test]
fn pending_terminal_actions_leave_the_run_to_its_terminator() {
    let fixture = Fixture::new();
    let cases = [
        (RUN, "complete"),
        (Uuid::from_u128(402), "fail"),
        (Uuid::from_u128(403), "timeout"),
        (Uuid::from_u128(404), "cancel"),
    ];
    for (run_id, action) in cases {
        fixture.seed_run(run_id, "running", Some(action));
    }
    let actual = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let mut actual = Vec::new();
        for (run_id, _) in cases {
            let before = read_row(&pool, run_id)
                .await
                .expect("stored run before entry");
            let recorder = Recorder::new(&fixture, run_id, false);
            let outcome = terminate_ended_session_run(
                &pool,
                &recorder,
                ignore_transitions(),
                &complete_request(run_id),
            )
            .await
            .expect("inspect terminator ownership");
            let after = read_row(&pool, run_id)
                .await
                .expect("stored run after entry");
            actual.push((outcome, before, after, recorder.finish()));
        }
        actual
    });
    fixture.teardown();
    assert_eq!(
        actual
            .iter()
            .map(|(outcome, _, _, _)| *outcome)
            .collect::<Vec<_>>(),
        [EndedRunOutcome::OwnedByTerminator; 4]
    );
    for ((_, before, after, deliveries), (_, action)) in actual.iter().zip(cases) {
        assert_eq!(after, before, "{action}");
        assert!(deliveries.is_empty(), "{action}");
    }
}

#[test]
fn rechecks_terminator_ownership_after_the_row_lock_releases() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let mut writer =
        connect_readwrite_without_grant(fixture.database.url()).expect("second connection");
    let mut held = writer.transaction().expect("begin ownership transaction");
    let writer_pid: i32 = held
        .query_one("SELECT pg_backend_pid()", &[])
        .expect("ownership connection pid")
        .get(0);
    assert_eq!(
        held.execute(
            "UPDATE agent_runs SET pending_terminal_action = 'fail' WHERE id = $1",
            &[&RUN],
        )
        .expect("persist ownership under lock"),
        1
    );
    let owned_row: String = held.query_one(READ_ROW, &[&RUN]).expect("owned row").get(0);
    let owned_row: Value = serde_json::from_str(&owned_row).expect("decode owned run");
    let runtime = runtime();
    let candidate = fixture.armed_pool("gobby-gdaemon-ended-run-race-candidate");
    let observer = fixture.pool("gobby-gdaemon-ended-run-lock-observer");
    let recorder = Recorder::new(&fixture, RUN, false);
    let (entry, blocked) = runtime.block_on(async {
        let entry = tokio::spawn(async move {
            let outcome = terminate_ended_session_run(
                &candidate,
                &recorder,
                ignore_transitions(),
                &complete_request(RUN),
            )
            .await
            .expect("end run after ownership check");
            (outcome, recorder.finish())
        });
        let blocked = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if entry.is_finished() {
                    return false;
                }
                let blocked: bool = observer
                    .read_snapshot(async |tx| -> Result<_, TransactionError> {
                        Ok(tx
                            .query_one(
                                "SELECT EXISTS (
                                SELECT 1 FROM pg_stat_activity
                                WHERE datname = current_database()
                                  AND application_name = 'gobby-gdaemon-ended-run-race-candidate'
                                  AND $1 = ANY(pg_blocking_pids(pid))
                            )",
                                &[&writer_pid],
                            )
                            .await?
                            .get(0))
                    })
                    .await
                    .expect("observe whether the entry waits for the writer");
                if blocked {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or(false);
        (entry, blocked)
    });
    held.commit().expect("release ownership row lock");
    drop(writer);
    let (outcome, deliveries, after) = runtime.block_on(async {
        let (outcome, deliveries) = tokio::time::timeout(Duration::from_secs(5), entry)
            .await
            .expect("entry finishes after release")
            .expect("entry task");
        let after = read_row(&observer, RUN)
            .await
            .expect("stored run after entry");
        (outcome, deliveries, after)
    });
    drop(observer);
    drop(runtime);
    fixture.teardown();
    assert_eq!(
        (blocked, outcome),
        (true, EndedRunOutcome::OwnedByTerminator)
    );
    assert_eq!(after, owned_row);
    assert!(deliveries.is_empty());
}

#[test]
fn closed_delivery_admission_leaves_the_transition_committed() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let (outcome, row, deliveries) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let recorder = Recorder::new(&fixture, RUN, true);
        let outcome = terminate_ended_session_run(
            &pool,
            &recorder,
            ignore_transitions(),
            &complete_request(RUN),
        )
        .await
        .expect("end run despite closed delivery admission");
        let row = read_row(&pool, RUN).await.expect("stored run");
        (outcome, row, recorder.finish())
    });
    fixture.teardown();
    assert_eq!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    );
    assert_completed_row(&row);
    assert_eq!(deliveries, [expected_delivery(RUN, "success")]);
}

#[test]
fn missing_run_has_no_delivery() {
    let fixture = Fixture::new();
    let (outcome, row, deliveries) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let recorder = Recorder::new(&fixture, RUN, false);
        let outcome = terminate_ended_session_run(
            &pool,
            &recorder,
            ignore_transitions(),
            &complete_request(RUN),
        )
        .await
        .expect("inspect missing run");
        (outcome, read_row(&pool, RUN).await, recorder.finish())
    });
    fixture.teardown();
    assert_eq!(outcome, EndedRunOutcome::NotFound);
    assert_eq!(row, None);
    assert!(deliveries.is_empty());
}

#[test]
fn unbound_sessions_leave_the_run_and_its_delivery_untouched() {
    let fixture = Fixture::new();
    let successor = Uuid::from_u128(420);
    fixture.seed_run(successor, "running", None);
    let moved_to = session_for(successor);
    let mut cases = Vec::new();
    for (base, status) in [(430, "running"), (440, "success")] {
        let [cleared, rebound, replaced, unknown] =
            [base, base + 1, base + 2, base + 3].map(Uuid::from_u128);
        for run_id in [cleared, rebound, replaced, unknown] {
            fixture.seed_run(run_id, status, None);
        }
        fixture.change_binding(&format!(
            "UPDATE sessions SET agent_run_id = NULL WHERE id = '{}'",
            session_for(cleared)
        ));
        fixture.change_binding(&format!(
            "UPDATE sessions SET agent_run_id = '{successor}' WHERE id = '{}'",
            session_for(rebound)
        ));
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET child_session_id = '{moved_to}' WHERE id = '{replaced}'"
        ));
        cases.extend([
            (cleared, session_for(cleared), "session names no run"),
            (
                rebound,
                session_for(rebound),
                "session moved to a successor",
            ),
            (
                replaced,
                session_for(replaced),
                "run moved to another session",
            ),
            (unknown, Uuid::from_u128(999), "session does not exist"),
        ]);
    }
    let actual = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let mut actual = Vec::new();
        for &(run_id, session_id, _) in &cases {
            let before = read_row(&pool, run_id)
                .await
                .expect("stored run before entry");
            let recorder = Recorder::new(&fixture, run_id, false);
            let request = EndedSessionRun {
                session_id,
                ..complete_request(run_id)
            };
            let outcome =
                terminate_ended_session_run(&pool, &recorder, ignore_transitions(), &request)
                    .await
                    .expect("inspect the session binding");
            let after = read_row(&pool, run_id)
                .await
                .expect("stored run after entry");
            actual.push((outcome, before, after, recorder.finish()));
        }
        actual
    });
    fixture.teardown();
    for ((outcome, before, after, deliveries), (run_id, _, label)) in actual.iter().zip(&cases) {
        assert_eq!(
            *outcome,
            EndedRunOutcome::SessionNotBound,
            "{label}: {run_id}"
        );
        assert_eq!(after, before, "{label}: {run_id}");
        assert!(deliveries.is_empty(), "{label}: {run_id}");
    }
}

#[test]
fn run_without_a_recorded_child_ends_with_the_session_that_names_it() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET child_session_id = NULL WHERE id = '{RUN}'"
    ));
    let (outcome, row, deliveries) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let recorder = Recorder::new(&fixture, RUN, false);
        let outcome = terminate_ended_session_run(
            &pool,
            &recorder,
            ignore_transitions(),
            &complete_request(RUN),
        )
        .await
        .expect("end run without a recorded child");
        let row = read_row(&pool, RUN).await.expect("stored run");
        (outcome, row, recorder.finish())
    });
    fixture.teardown();
    assert_eq!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    );
    assert_completed_row(&row);
    assert_eq!(deliveries, [expected_delivery(RUN, "success")]);
}

#[test]
fn empty_fail_reason_and_result_fall_back_on_a_pending_run() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "pending", None);
    let request = EndedSessionRun {
        action: EndedRunAction::Fail { reason: "" },
        result: Some(""),
        ..complete_request(RUN)
    };
    let (outcome, row, deliveries) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let recorder = Recorder::new(&fixture, RUN, false);
        let outcome = terminate_ended_session_run(&pool, &recorder, ignore_transitions(), &request)
            .await
            .expect("fail pending run without a reason");
        let row = read_row(&pool, RUN).await.expect("stored run");
        (outcome, row, recorder.finish())
    });
    fixture.teardown();
    assert_eq!(row["error"], json!("Agent failed"));
    assert_eq!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Error
        }
    );
    assert_eq!(row["status"], json!("error"));
    assert_eq!(row["result"], json!(STORED_RESULT));
    assert_eq!(deliveries, [expected_delivery(RUN, "error")]);
}

/// Ends `RUN` on `pool`, which must refuse: returns the error, the row before and after, and
/// the deliveries.
fn refused_end(
    fixture: &Fixture,
    pool: &Pool,
) -> (Option<RunReadError>, [Value; 2], Vec<Delivery>) {
    runtime().block_on(async {
        let observer = fixture.pool("gobby-gdaemon-ended-run-refusal-observer");
        let before = read_row(&observer, RUN).await.expect("seeded run");
        let recorder = Recorder::new(fixture, RUN, false);
        let refused = terminate_ended_session_run(
            pool,
            &recorder,
            ignore_transitions(),
            &complete_request(RUN),
        )
        .await
        .err();
        let after = read_row(&observer, RUN).await.expect("stored run");
        (refused, [before, after], recorder.finish())
    })
}

#[test]
fn unarmed_pool_neither_ends_the_run_nor_delivers() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let pool = fixture.pool("gobby-gdaemon-ended-run-unarmed");
    let (refused, [before, after], deliveries) = refused_end(&fixture, &pool);
    drop(pool);
    fixture.teardown();
    assert!(
        matches!(
            refused,
            Some(RunReadError::Transaction(TransactionError::Unfenced))
        ),
        "an unarmed pool is refused: {refused:?}"
    );
    assert_eq!(after, before);
    assert!(deliveries.is_empty());
}

#[test]
fn stale_and_revoked_authority_neither_end_the_run_nor_deliver() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let stale = fixture
        .pool("gobby-gdaemon-ended-run-stale")
        .with_fence(WriteFence::new(DEPLOYMENT, 2));
    let revoked = fixture.armed_pool("gobby-gdaemon-ended-run-revoked");
    revoked.revoke_fence();
    let cases = [
        (
            refused_end(&fixture, &stale),
            StaleAuthority {
                expected: Some(2),
                found: Some(1),
            },
        ),
        (refused_end(&fixture, &revoked), StaleAuthority::revoked()),
    ];
    drop((stale, revoked));
    fixture.teardown();
    for ((refused, [before, after], deliveries), expected) in cases {
        assert!(
            matches!(
                refused,
                Some(RunReadError::Transaction(TransactionError::Stale(found))) if found == expected
            ),
            "expected {expected:?}: {refused:?}"
        );
        assert_eq!(after, before);
        assert!(deliveries.is_empty());
    }
}

/// `_execute_terminal_transition` takes the fence shared before its first write
/// (`src/gobby/storage/agents/_lifecycle.py:50-54`), so an exclusive holder delays the end.
#[test]
fn waits_for_the_exclusive_fence_holder_before_ending_the_run() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let mut holder =
        connect_readwrite_without_grant(fixture.database.url()).expect("fence holder connection");
    let mut held = holder.transaction().expect("begin fence transaction");
    let holder_pid: i32 = held
        .query_one(
            "SELECT pg_backend_pid(), pg_advisory_xact_lock($1)",
            &[&WriteFence::new(DEPLOYMENT, 1).key()],
        )
        .expect("hold the fence exclusively")
        .get(0);
    let runtime = runtime();
    let candidate = fixture.armed_pool("gobby-gdaemon-ended-run-fence-candidate");
    let observer = fixture.pool("gobby-gdaemon-ended-run-fence-observer");
    let recorder = Recorder::new(&fixture, RUN, false);
    let (entry, blocked, waiting) = runtime.block_on(async {
        let entry = tokio::spawn(async move {
            let outcome = terminate_ended_session_run(
                &candidate,
                &recorder,
                ignore_transitions(),
                &complete_request(RUN),
            )
            .await
            .expect("end run after the fence is free");
            (outcome, recorder.finish())
        });
        let blocked = tokio::time::timeout(Duration::from_secs(5), async {
            while !entry.is_finished() {
                let blocked: bool = observer
                    .read_snapshot(async |tx| -> Result<_, TransactionError> {
                        Ok(tx
                            .query_one(
                                "SELECT EXISTS (
                                SELECT 1 FROM pg_stat_activity
                                WHERE datname = current_database()
                                  AND application_name = 'gobby-gdaemon-ended-run-fence-candidate'
                                  AND $1 = ANY(pg_blocking_pids(pid))
                            )",
                                &[&holder_pid],
                            )
                            .await?
                            .get(0))
                    })
                    .await
                    .expect("observe whether the entry waits for the fence");
                if blocked {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        })
        .await
        .unwrap_or(false);
        let waiting = read_row(&observer, RUN).await.expect("run while waiting");
        (entry, blocked, waiting)
    });
    held.commit().expect("release the fence");
    drop(holder);
    let (outcome, deliveries) = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), entry)
            .await
            .expect("entry finishes after release")
            .expect("entry task")
    });
    drop(observer);
    drop(runtime);
    fixture.teardown();
    assert!(blocked, "the entry waits for the exclusive holder");
    assert_eq!(waiting["status"], "running");
    assert_eq!(
        outcome,
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    );
    assert_eq!(deliveries, [expected_delivery(RUN, "success")]);
}

/// Columns a recorded intent may change; every other column must stay as it was.
const INTENT_COLUMNS: [&str; 5] = [
    "pending_terminal_action",
    "pending_terminal_reason",
    "termination_requested_at",
    "result",
    "updated_at",
];

fn without_intent_columns(row: &Value) -> Value {
    let mut row = row.clone();
    let columns = row.as_object_mut().expect("stored run object");
    for column in INTENT_COLUMNS {
        assert!(columns.remove(column).is_some(), "run row has {column}");
    }
    row
}

fn cancel_intent(run_id: Uuid) -> TerminationIntent<'static> {
    TerminationIntent {
        run_id,
        action: TerminalAction::Cancel,
        reason: Some("synthetic reason"),
        result_prefix: None,
    }
}

/// Records `intent` on `pool` and returns the outcome with the row before and after. The
/// runtime ends with the call, so a pool serves one call.
fn record(
    fixture: &Fixture,
    pool: &Pool,
    intent: &TerminationIntent<'_>,
) -> (Result<IntentOutcome, RunReadError>, [Option<Value>; 2]) {
    runtime().block_on(async {
        let observer = fixture.pool("gobby-gdaemon-intent-observer");
        let before = read_row(&observer, intent.run_id).await;
        let outcome = record_termination_intent(pool, intent).await;
        let after = read_row(&observer, intent.run_id).await;
        (outcome, [before, after])
    })
}

/// `src/gobby/storage/agents/_termination.py:43-58`.
#[test]
fn intent_is_stored_on_pending_and_running_runs() {
    let fixture = Fixture::new();
    let cases = [
        (501, "pending", TerminalAction::Complete, "complete"),
        (502, "running", TerminalAction::Fail, "fail"),
        (503, "pending", TerminalAction::Timeout, "timeout"),
        (504, "running", TerminalAction::Cancel, "cancel"),
    ];
    let mut actual = Vec::new();
    for (id, status, action, stored_action) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, status, None);
        let pool = fixture.armed_pool("gobby-gdaemon-intent-candidate");
        let intent = TerminationIntent {
            action,
            ..cancel_intent(run_id)
        };
        actual.push((status, stored_action, record(&fixture, &pool, &intent)));
    }
    fixture.teardown();
    for (status, stored_action, (outcome, [before, after])) in actual {
        let (before, after) = (before.expect("seeded run"), after.expect("stored run"));
        assert_eq!(
            outcome.expect("record intent"),
            IntentOutcome::Recorded(CaptureState {
                result: Some(STORED_RESULT.into()),
                capture_id: None,
                capture_revision: 0,
            }),
            "{status}"
        );
        assert_eq!(
            after["pending_terminal_action"],
            json!(stored_action),
            "{status}"
        );
        assert_eq!(
            after["pending_terminal_reason"],
            json!("synthetic reason"),
            "{status}"
        );
        assert!(after["termination_requested_at"].is_string(), "{status}");
        assert_eq!(after["result"], json!(STORED_RESULT), "{status}");
        assert_ne!(after["updated_at"], before["updated_at"], "{status}");
        assert_eq!(after["status"], json!(status));
        assert_eq!(
            without_intent_columns(&after),
            without_intent_columns(&before),
            "{status}"
        );
    }
}

/// Action and reason are overwritten (`_termination.py:46-47`), so a retry without a reason
/// clears the stored one. The request time is stamped afresh, where Python keeps the first
/// (`:48`), so an intent that a later writer overwrote never carries the earlier writer's
/// time. A capture already stored is reported as it stands, for the next capture write to
/// check against.
#[test]
fn a_second_intent_stamps_a_fresh_request_time() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", Some("fail"));
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET termination_requested_at = to_timestamp(42),
           pending_terminal_reason = 'first synthetic reason',
           capture_id = 'synthetic-capture', capture_revision = 3 WHERE id = '{RUN}'"
    ));
    let pool = fixture.armed_pool("gobby-gdaemon-intent-candidate");
    let intent = TerminationIntent {
        reason: None,
        ..cancel_intent(RUN)
    };
    let (outcome, [before, after]) = record(&fixture, &pool, &intent);
    drop(pool);
    fixture.teardown();
    let (before, after) = (before.expect("seeded run"), after.expect("stored run"));
    assert_eq!(
        outcome.expect("record intent"),
        IntentOutcome::Recorded(CaptureState {
            result: Some(STORED_RESULT.into()),
            capture_id: Some("synthetic-capture".into()),
            capture_revision: 3,
        })
    );
    assert_eq!(after["pending_terminal_action"], json!("cancel"));
    assert_eq!(after["pending_terminal_reason"], Value::Null);
    assert!(before["termination_requested_at"].is_string());
    assert!(after["termination_requested_at"].is_string());
    assert_ne!(
        after["termination_requested_at"],
        before["termination_requested_at"]
    );
}

/// The same action and reason recorded again still stamp a fresh request time, so a writer
/// that compares the stored action, reason and time can tell its own intent from a rewrite.
#[test]
fn the_same_intent_recorded_again_stamps_a_fresh_request_time() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", Some("cancel"));
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET termination_requested_at = to_timestamp(42),
           pending_terminal_reason = 'synthetic reason' WHERE id = '{RUN}'"
    ));
    let pool = fixture.armed_pool("gobby-gdaemon-intent-candidate");
    let (outcome, [before, after]) = record(&fixture, &pool, &cancel_intent(RUN));
    drop(pool);
    fixture.teardown();
    let (before, after) = (before.expect("seeded run"), after.expect("stored run"));
    assert!(
        matches!(outcome, Ok(IntentOutcome::Recorded(_))),
        "{outcome:?}"
    );
    assert_eq!(after["pending_terminal_action"], json!("cancel"));
    assert_eq!(after["pending_terminal_reason"], json!("synthetic reason"));
    assert!(before["termination_requested_at"].is_string());
    assert!(after["termination_requested_at"].is_string());
    assert_ne!(
        after["termination_requested_at"],
        before["termination_requested_at"]
    );
}

/// A stored request time ahead of the database clock still gives way to a strictly later
/// one, so a clock tie or regression never leaves a rewrite with its predecessor's time.
#[test]
fn a_rewrite_stamps_a_time_later_than_a_stored_time_ahead_of_the_clock() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", Some("cancel"));
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET termination_requested_at = to_timestamp(4102444800),
           pending_terminal_reason = 'synthetic reason' WHERE id = '{RUN}'"
    ));
    let pool = fixture.armed_pool("gobby-gdaemon-intent-candidate");
    let (outcome, _) = record(&fixture, &pool, &cancel_intent(RUN));
    drop(pool);
    let stored = fixture.stored(
        "SELECT json_build_object(
                  'later', termination_requested_at > to_timestamp(4102444800))::text
         FROM agent_runs WHERE id = $1",
        RUN,
    );
    fixture.teardown();
    assert!(
        matches!(outcome, Ok(IntentOutcome::Recorded(_))),
        "{outcome:?}"
    );
    assert_eq!(stored["later"], json!(true));
}

/// `_termination.py:49-52`: an empty prefix, or a stored result, leaves the result alone.
#[test]
fn the_result_prefix_fills_only_an_empty_result() {
    let fixture = Fixture::new();
    let cases = [
        (Uuid::from_u128(511), "NULL", Some(SUMMARY), Some(SUMMARY)),
        (Uuid::from_u128(512), "''", Some(SUMMARY), Some(SUMMARY)),
        (
            Uuid::from_u128(513),
            "result",
            Some(SUMMARY),
            Some(STORED_RESULT),
        ),
        (Uuid::from_u128(514), "NULL", Some(""), None),
        (Uuid::from_u128(515), "''", None, Some("")),
    ];
    let mut actual = Vec::new();
    for (run_id, stored, result_prefix, expected) in cases {
        fixture.seed_run(run_id, "running", None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET result = {stored} WHERE id = '{run_id}'"
        ));
        let intent = TerminationIntent {
            result_prefix,
            ..cancel_intent(run_id)
        };
        let pool = fixture.armed_pool("gobby-gdaemon-intent-candidate");
        actual.push((run_id, expected, record(&fixture, &pool, &intent)));
    }
    fixture.teardown();
    for (run_id, expected, (outcome, [_, after])) in actual {
        assert_eq!(
            outcome.expect("record intent"),
            IntentOutcome::Recorded(CaptureState {
                result: expected.map(str::to_owned),
                capture_id: None,
                capture_revision: 0,
            }),
            "{run_id}"
        );
        assert_eq!(
            after.expect("stored run")["result"],
            json!(expected),
            "{run_id}"
        );
    }
}

/// `_termination.py:56` writes nothing, and `_intent_rejected`
/// (`src/gobby/agents/capture.py:269-282`) reports the status. A queued run is rejected too.
#[test]
fn a_run_that_is_not_active_keeps_its_row() {
    let fixture = Fixture::new();
    let cases = [
        (Uuid::from_u128(521), "success", RunStatus::Success),
        (Uuid::from_u128(522), "error", RunStatus::Error),
        (Uuid::from_u128(523), "timeout", RunStatus::Timeout),
        (Uuid::from_u128(524), "cancelled", RunStatus::Cancelled),
        (Uuid::from_u128(525), "queued", RunStatus::Queued),
    ];
    let mut actual = Vec::new();
    for (run_id, label, status) in cases {
        fixture.seed_run(run_id, label, None);
        let pool = fixture.armed_pool("gobby-gdaemon-intent-candidate");
        actual.push((status, record(&fixture, &pool, &cancel_intent(run_id))));
    }
    fixture.teardown();
    for (status, (outcome, [before, after])) in actual {
        assert_eq!(
            outcome.expect("judge inactive run"),
            IntentOutcome::NotActive { status }
        );
        assert!(before.is_some());
        assert_eq!(after, before);
    }
}

/// `capture.py:271-272`.
#[test]
fn missing_run_records_no_intent() {
    let fixture = Fixture::new();
    let pool = fixture.armed_pool("gobby-gdaemon-intent-candidate");
    let (outcome, rows) = record(&fixture, &pool, &cancel_intent(RUN));
    drop(pool);
    fixture.teardown();
    assert_eq!(outcome.expect("judge missing run"), IntentOutcome::NotFound);
    assert_eq!(rows, [None, None]);
}

#[test]
fn intent_is_refused_without_live_fence_authority() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let unarmed = fixture.pool("gobby-gdaemon-intent-unarmed");
    let stale = fixture
        .pool("gobby-gdaemon-intent-stale")
        .with_fence(WriteFence::new(DEPLOYMENT, 2));
    let revoked = fixture.armed_pool("gobby-gdaemon-intent-revoked");
    revoked.revoke_fence();
    let [from_unarmed, from_stale, from_revoked] =
        [&unarmed, &stale, &revoked].map(|pool| record(&fixture, pool, &cancel_intent(RUN)));
    drop((unarmed, stale, revoked));
    fixture.teardown();
    assert!(
        matches!(
            from_unarmed.0,
            Err(RunReadError::Transaction(TransactionError::Unfenced))
        ),
        "{:?}",
        from_unarmed.0
    );
    for (outcome, expected) in [
        (
            &from_stale.0,
            StaleAuthority {
                expected: Some(2),
                found: Some(1),
            },
        ),
        (&from_revoked.0, StaleAuthority::revoked()),
    ] {
        assert!(
            matches!(
                outcome,
                Err(RunReadError::Transaction(TransactionError::Stale(found))) if *found == expected
            ),
            "expected {expected:?}: {outcome:?}"
        );
    }
    for (_, [before, after]) in [from_unarmed, from_stale, from_revoked] {
        assert!(before.is_some());
        assert_eq!(after, before);
    }
}

const CAPTURE_ID: &str = "70000000-0000-0000-0000-000000000001";
const PLAIN_META: &str = r#"{"truncated":false,"dropped_bytes":0,"total_bytes":null}"#;
const NO_CAPTURE: CaptureState = CaptureState {
    result: None,
    capture_id: None,
    capture_revision: 0,
};
const PLAIN_CAPTURE: TerminalCapture<'static> = TerminalCapture {
    text: "synthetic line one\nsynthetic line two",
    truncated: false,
    dropped_bytes: Some(0),
    total_bytes: None,
};

/// `_capture_slot` in `src/gobby/agents/capture.py:122-141`. `label` is `TMUX` in older slots.
fn slot(label: &str, capture_id: &str, meta: &str, text: &str) -> String {
    format!(
        "--- GOBBY {label} CAPTURE {capture_id} ---\n{meta}\n{text}\n\
         --- END GOBBY {label} CAPTURE {capture_id} ---"
    )
}

type CaptureAttempt = (
    Result<Option<CaptureState>, RunReadError>,
    [Option<Value>; 2],
);

/// Stores `capture` on `pool` and returns the outcome with the row before and after. The
/// runtime ends with the call, so a pool serves one call.
fn capture_run(
    fixture: &Fixture,
    pool: &Pool,
    run_id: Uuid,
    expected: &CaptureState,
    capture: &TerminalCapture<'_>,
) -> CaptureAttempt {
    runtime().block_on(async {
        let observer = fixture.pool("gobby-gdaemon-capture-observer");
        let before = read_row(&observer, run_id).await;
        let outcome = store_capture(pool, run_id, expected, capture).await;
        let after = read_row(&observer, run_id).await;
        (outcome, [before, after])
    })
}

/// Every column a capture write must leave alone.
fn without_capture_columns(row: &Value) -> Value {
    let mut row = row.clone();
    let columns = row.as_object_mut().expect("stored run object");
    for column in ["result", "capture_id", "capture_revision", "updated_at"] {
        assert!(columns.remove(column).is_some(), "run row has {column}");
    }
    row
}

/// `src/gobby/storage/agents/_termination.py:80-87`: the first slot follows a stored result.
#[test]
fn first_capture_is_appended_under_a_new_id() {
    let fixture = Fixture::new();
    let cut = TerminalCapture {
        truncated: true,
        dropped_bytes: Some(5),
        total_bytes: Some(42),
        ..PLAIN_CAPTURE
    };
    let uncounted = TerminalCapture {
        dropped_bytes: None,
        ..cut
    };
    let cases = [
        (601, "pending", "NULL", "", PLAIN_CAPTURE, PLAIN_META),
        (
            602,
            "running",
            "''",
            "",
            cut,
            r#"{"truncated":true,"dropped_bytes":5,"total_bytes":42}"#,
        ),
        (
            603,
            "running",
            "result",
            "prior synthetic result\n\n",
            uncounted,
            r#"{"truncated":true,"dropped_bytes":null,"total_bytes":42}"#,
        ),
    ];
    let mut actual = Vec::new();
    for (id, status, stored, prefix, capture, meta) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, status, None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET result = {stored} WHERE id = '{run_id}'"
        ));
        let pool = fixture.armed_pool("gobby-gdaemon-capture-candidate");
        let attempt = capture_run(&fixture, &pool, run_id, &NO_CAPTURE, &capture);
        actual.push((id, prefix, meta, attempt));
    }
    fixture.teardown();
    for (id, prefix, meta, (outcome, [before, after])) in actual {
        let (before, after) = (before.expect("seeded run"), after.expect("stored run"));
        let state = outcome.expect("store capture").expect("capture is current");
        assert_eq!(state.capture_revision, 1, "{id}");
        let capture_id = state.capture_id.expect("new capture id");
        let parsed = Uuid::parse_str(&capture_id).expect("capture id is a UUID");
        assert_eq!(parsed.to_string(), capture_id, "{id}");
        let result = format!(
            "{prefix}{}",
            slot("TERMINAL", &capture_id, meta, PLAIN_CAPTURE.text)
        );
        assert_eq!(state.result.as_deref(), Some(result.as_str()), "{id}");
        assert_eq!(after["result"], json!(result), "{id}");
        assert_eq!(after["capture_id"], json!(capture_id), "{id}");
        assert_eq!(after["capture_revision"], json!(1), "{id}");
        assert_ne!(after["updated_at"], before["updated_at"], "{id}");
        assert_eq!(
            without_capture_columns(&after),
            without_capture_columns(&before),
            "{id}"
        );
    }
}

/// `_termination.py:88`: the new slot replaces the old one and everything after it. A slot that
/// still has the older delimiter keeps it (`src/gobby/agents/capture.py:247-252`).
#[test]
fn a_later_capture_replaces_the_slot_under_its_own_delimiter() {
    let fixture = Fixture::new();
    let cases = [(611, "TERMINAL"), (612, "TMUX")];
    let mut actual = Vec::new();
    for (id, label) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, "running", None);
        let stored = format!(
            "{SUMMARY}\n\n{}\nsynthetic text after the slot",
            slot(label, CAPTURE_ID, PLAIN_META, "older synthetic text")
        );
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET result = '{stored}', capture_id = '{CAPTURE_ID}',
               capture_revision = 3 WHERE id = '{run_id}'"
        ));
        let expected = CaptureState {
            result: Some(stored),
            capture_id: Some(CAPTURE_ID.into()),
            capture_revision: 3,
        };
        let pool = fixture.armed_pool("gobby-gdaemon-capture-candidate");
        let attempt = capture_run(&fixture, &pool, run_id, &expected, &PLAIN_CAPTURE);
        actual.push((label, attempt));
    }
    fixture.teardown();
    for (label, (outcome, [_, after])) in actual {
        let after = after.expect("stored run");
        let result = format!(
            "{SUMMARY}\n\n{}",
            slot(label, CAPTURE_ID, PLAIN_META, PLAIN_CAPTURE.text)
        );
        assert_eq!(
            outcome.expect("store capture"),
            Some(CaptureState {
                result: Some(result.clone()),
                capture_id: Some(CAPTURE_ID.into()),
                capture_revision: 4,
            }),
            "{label}"
        );
        assert_eq!(after["result"], json!(result), "{label}");
        assert_eq!(after["capture_id"], json!(CAPTURE_ID), "{label}");
        assert_eq!(after["capture_revision"], json!(4), "{label}");
    }
}

/// The predicate at `_termination.py:90-96`.
#[test]
fn a_capture_that_is_not_current_writes_nothing() {
    let fixture = Fixture::new();
    let stored = slot("TERMINAL", CAPTURE_ID, PLAIN_META, "older synthetic text");
    let current = CaptureState {
        result: Some(stored.clone()),
        capture_id: Some(CAPTURE_ID.into()),
        capture_revision: 3,
    };
    let older = CaptureState {
        capture_revision: 2,
        ..current.clone()
    };
    let other = CaptureState {
        capture_id: Some("70000000-0000-0000-0000-000000000002".into()),
        ..current.clone()
    };
    let cases = [
        ("older revision", 621, "running", stored.as_str(), older),
        ("another capture", 622, "running", stored.as_str(), other),
        (
            "no capture expected",
            623,
            "running",
            stored.as_str(),
            NO_CAPTURE,
        ),
        ("slot is gone", 624, "running", "synthetic", current.clone()),
        (
            "finished run",
            625,
            "success",
            stored.as_str(),
            current.clone(),
        ),
        (
            "queued run",
            626,
            "queued",
            stored.as_str(),
            current.clone(),
        ),
    ];
    let mut actual = Vec::new();
    for (case, id, status, result, expected) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, status, None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET result = '{result}', capture_id = '{CAPTURE_ID}',
               capture_revision = 3 WHERE id = '{run_id}'"
        ));
        let pool = fixture.armed_pool("gobby-gdaemon-capture-candidate");
        let attempt = capture_run(&fixture, &pool, run_id, &expected, &PLAIN_CAPTURE);
        actual.push((case, attempt));
    }
    let pool = fixture.armed_pool("gobby-gdaemon-capture-candidate");
    let missing = capture_run(&fixture, &pool, RUN, &NO_CAPTURE, &PLAIN_CAPTURE);
    drop(pool);
    fixture.teardown();
    for (case, (outcome, [before, after])) in actual {
        assert_eq!(outcome.expect("judge capture"), None, "{case}");
        assert!(before.is_some(), "{case}");
        assert_eq!(after, before, "{case}");
    }
    let (outcome, rows) = missing;
    assert_eq!(outcome.expect("judge missing run"), None);
    assert_eq!(rows, [None, None]);
}

#[test]
fn capture_is_refused_without_live_fence_authority() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let unarmed = fixture.pool("gobby-gdaemon-capture-unarmed");
    let stale = fixture
        .pool("gobby-gdaemon-capture-stale")
        .with_fence(WriteFence::new(DEPLOYMENT, 2));
    let revoked = fixture.armed_pool("gobby-gdaemon-capture-revoked");
    revoked.revoke_fence();
    let [from_unarmed, from_stale, from_revoked] = [&unarmed, &stale, &revoked]
        .map(|pool| capture_run(&fixture, pool, RUN, &NO_CAPTURE, &PLAIN_CAPTURE));
    drop((unarmed, stale, revoked));
    fixture.teardown();
    assert!(
        matches!(
            from_unarmed.0,
            Err(RunReadError::Transaction(TransactionError::Unfenced))
        ),
        "{:?}",
        from_unarmed.0
    );
    for (outcome, expected) in [
        (
            &from_stale.0,
            StaleAuthority {
                expected: Some(2),
                found: Some(1),
            },
        ),
        (&from_revoked.0, StaleAuthority::revoked()),
    ] {
        assert!(
            matches!(
                outcome,
                Err(RunReadError::Transaction(TransactionError::Stale(found))) if *found == expected
            ),
            "expected {expected:?}: {outcome:?}"
        );
    }
    for (_, [before, after]) in [from_unarmed, from_stale, from_revoked] {
        assert!(before.is_some());
        assert_eq!(after, before);
    }
}

const COUNTED: SandboxViolations = SandboxViolations {
    count: 5,
    truncated: true,
};

/// Run metadata whose sandbox record also holds `extra`.
fn sandboxed(extra: &Value) -> Value {
    let mut metadata = json!({
        "provider_cli_mode": "synthetic",
        "sandbox": {"backend": "synthetic", "enforced": true, "violation_path": "synthetic.log"},
    });
    metadata["sandbox"]
        .as_object_mut()
        .expect("sandbox record")
        .extend(extra.as_object().expect("extra keys").clone());
    metadata
}

/// Stores `metadata` on a seeded run, ends the run on its own pool and returns the outcome
/// with the row before and after.
fn end_with_metadata(
    fixture: &Fixture,
    metadata: &Value,
    request: &EndedSessionRun<'_>,
) -> (EndedRunOutcome, Value, Value) {
    let run_id = request.run_id;
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET resume_metadata_json = '{metadata}' WHERE id = '{run_id}'"
    ));
    runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let before = read_row(&pool, run_id).await.expect("stored run");
        let recorder = Recorder::new(fixture, run_id, false);
        let outcome = terminate_ended_session_run(&pool, &recorder, ignore_transitions(), request)
            .await
            .expect("end run with metadata");
        let after = read_row(&pool, run_id).await.expect("stored run");
        (outcome, before, after)
    })
}

/// The count patch in `src/gobby/storage/agents/_lifecycle.py:79-98`.
#[test]
fn ending_a_run_freezes_the_supplied_violation_count() {
    let fixture = Fixture::new();
    let complete = EndedRunAction::Complete;
    let fail = EndedRunAction::Fail {
        reason: FAIL_REASON,
    };
    let older = json!({"violation_count": 9, "violation_count_truncated": true});
    let cases = [
        (701, complete, json!({}), 3, false),
        (702, fail, json!({"violation_count": 1}), 10_000, true),
        (703, complete, older, 0, false),
    ];
    let mut actual = Vec::new();
    for (id, action, extra, count, truncated) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, "running", None);
        let request = EndedSessionRun {
            action,
            sandbox_violations: Some(SandboxViolations { count, truncated }),
            ..complete_request(run_id)
        };
        let (outcome, _, after) = end_with_metadata(&fixture, &sandboxed(&extra), &request);
        let frozen = json!({"violation_count": count, "violation_count_truncated": truncated});
        actual.push((id, outcome, after, sandboxed(&frozen)));
    }
    fixture.teardown();
    for (id, outcome, after, expected) in actual {
        assert!(
            matches!(outcome, EndedRunOutcome::Terminated { .. }),
            "{id}: {outcome:?}"
        );
        assert_eq!(after["resume_metadata_json"], expected, "{id}");
    }
}

/// `sandbox_record` in `src/gobby/storage/agents/_sandbox_records.py:105-116`: without a log,
/// a stored count that is a whole number is kept, and anything else becomes zero.
#[test]
fn ending_a_run_without_a_log_keeps_a_valid_stored_count() {
    let fixture = Fixture::new();
    let cases = [
        (
            json!({"violation_count": 4, "violation_count_truncated": true}),
            4,
            true,
        ),
        (json!({"violation_count": 4}), 4, false),
        (
            json!({"violation_count": 4, "violation_count_truncated": "true"}),
            4,
            false,
        ),
        (json!({}), 0, false),
        (json!({"violation_count_truncated": true}), 0, false),
        (
            json!({"violation_count": -1, "violation_count_truncated": true}),
            0,
            false,
        ),
        (json!({"violation_count": 1.0}), 0, false),
        (json!({"violation_count": true}), 0, false),
        (json!({"violation_count": "4"}), 0, false),
        (json!({"violation_count": null}), 0, false),
    ];
    let mut actual = Vec::new();
    for (id, (extra, count, truncated)) in (711..).zip(cases) {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, "running", None);
        let request = complete_request(run_id);
        let (_, _, after) = end_with_metadata(&fixture, &sandboxed(&extra), &request);
        let frozen = json!({"violation_count": count, "violation_count_truncated": truncated});
        actual.push((extra, after, sandboxed(&frozen)));
    }
    fixture.teardown();
    for (extra, after, expected) in actual {
        assert_eq!(after["resume_metadata_json"], expected, "{extra}");
    }
}

#[test]
fn ending_a_run_without_a_sandbox_record_keeps_its_metadata() {
    let fixture = Fixture::new();
    let cases = [
        json!(null),
        json!([]),
        json!({"provider_cli_mode": "synthetic"}),
        json!({"sandbox": null}),
        json!({"sandbox": ["synthetic"]}),
        json!({"sandbox": "synthetic"}),
    ];
    let mut actual = Vec::new();
    for (id, metadata) in (731..).zip(cases) {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, "running", None);
        let request = EndedSessionRun {
            sandbox_violations: Some(COUNTED),
            ..complete_request(run_id)
        };
        let (_, _, after) = end_with_metadata(&fixture, &metadata, &request);
        actual.push((metadata, after));
    }
    fixture.teardown();
    for (metadata, after) in actual {
        assert_completed_row(&after);
        assert_eq!(after["resume_metadata_json"], metadata);
    }
}

#[test]
fn a_run_the_entry_does_not_end_keeps_its_sandbox_record() {
    let fixture = Fixture::new();
    let cases = [
        (
            741,
            "success",
            None,
            session_for(Uuid::from_u128(741)),
            EndedRunOutcome::AlreadyTerminal {
                status: RunStatus::Success,
            },
        ),
        (
            742,
            "running",
            Some("fail"),
            session_for(Uuid::from_u128(742)),
            EndedRunOutcome::OwnedByTerminator,
        ),
        (
            743,
            "running",
            None,
            PARENT,
            EndedRunOutcome::SessionNotBound,
        ),
    ];
    let metadata = sandboxed(&json!({"violation_count": 1}));
    let mut actual = Vec::new();
    for (id, status, pending_action, session_id, expected) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, status, pending_action);
        let request = EndedSessionRun {
            session_id,
            sandbox_violations: Some(COUNTED),
            ..complete_request(run_id)
        };
        actual.push((expected, end_with_metadata(&fixture, &metadata, &request)));
    }
    fixture.teardown();
    for (expected, (outcome, before, after)) in actual {
        assert_eq!(outcome, expected);
        assert_eq!(before["resume_metadata_json"], metadata, "{expected:?}");
        assert_eq!(after, before, "{expected:?}");
    }
}

const TERMINAL_ROW: &str = "SELECT to_jsonb(t)::text FROM terminals AS t WHERE id = $1";
const SESSION_ROW: &str = "SELECT to_jsonb(s)::text FROM sessions AS s WHERE id = $1";

fn terminal_for(run_id: Uuid) -> Uuid {
    Uuid::from_u128(run_id.as_u128() + 2000)
}

impl Fixture {
    /// Seeds a native terminal in `state` and makes it the run's terminal. A live or orphaned
    /// one also has an automatic write in quarantine.
    fn seed_terminal(&self, run_id: Uuid, state: &str) {
        let terminal = terminal_for(run_id);
        let (identity, quarantine) = match state {
            "pending" => ("NULL, NULL, NULL", "NULL, NULL"),
            _ => (
                "'{\"synthetic\": true}', 'synthetic-' || $1::text, 'synthetic-epoch'",
                "to_timestamp(42), 'synthetic-action'",
            ),
        };
        let mut client =
            connect_readwrite_without_grant(self.database.url()).expect("seed terminal connection");
        client
            .execute(
                &format!(
                    "INSERT INTO terminals
                       (id, backend, ownership, state, spawn_key, machine_id, project_id,
                        agent_run_id, updated_at, locator, locator_key, host_epoch,
                        automatic_write_quarantined_at, automatic_write_quarantine_action_key)
                     VALUES ($1::text::uuid, 'native', 'gobby', $2, 'spawn-' || $1::text,
                        '60000000-0000-0000-0000-000000000001',
                        '10000000-0000-0000-0000-000000000001', $3, to_timestamp(42),
                        {identity}, {quarantine})"
                ),
                &[&terminal.to_string(), &state, &run_id],
            )
            .expect("seed the run's terminal");
        self.change_binding(&format!(
            "UPDATE agent_runs SET terminal_id = '{terminal}' WHERE id = '{run_id}'"
        ));
    }

    fn stored(&self, statement: &str, id: Uuid) -> Value {
        let mut client =
            connect_readwrite_without_grant(self.database.url()).expect("observer connection");
        let row: String = client
            .query_one(statement, &[&id])
            .expect("stored row")
            .get(0);
        serde_json::from_str(&row).expect("decode stored row")
    }
}

type Ended = (
    Result<EndedRunOutcome, RunReadError>,
    Vec<Delivery>,
    Vec<StatusEffects>,
);

/// Ends the run on its own pool and returns the outcome, deliveries and session transitions.
fn end_run(fixture: &Fixture, request: &EndedSessionRun<'_>) -> Ended {
    let transitions = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&transitions);
    let sink: StatusSink = Arc::new(move |effects| {
        recorded.lock().expect("transition recorder").push(effects);
    });
    let (outcome, deliveries) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-ended-run-candidate");
        let recorder = Recorder::new(fixture, request.run_id, false);
        let outcome = terminate_ended_session_run(&pool, &recorder, sink, request).await;
        (outcome, recorder.finish())
    });
    let transitions = std::mem::take(&mut *transitions.lock().expect("transition recorder"));
    (outcome, deliveries, transitions)
}

/// `src/gobby/storage/agents/_lifecycle.py:62-74`. Only the run's own terminal exits.
#[test]
fn ending_a_run_exits_its_terminal() {
    let fixture = Fixture::new();
    let bystander = Uuid::from_u128(809);
    fixture.seed_run(bystander, "running", None);
    fixture.seed_terminal(bystander, "live");
    let bystander_before = fixture.stored(TERMINAL_ROW, terminal_for(bystander));
    let mut actual = Vec::new();
    for (id, state) in [(801, "pending"), (802, "live")] {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, state);
        let before = fixture.stored(TERMINAL_ROW, terminal_for(run_id));
        let (outcome, _, _) = end_run(&fixture, &complete_request(run_id));
        let after = fixture.stored(TERMINAL_ROW, terminal_for(run_id));
        actual.push((state, outcome, before, after));
    }
    let bystander_after = fixture.stored(TERMINAL_ROW, terminal_for(bystander));
    fixture.teardown();
    for (state, outcome, before, after) in actual {
        assert_eq!(
            outcome.expect("end run"),
            EndedRunOutcome::Terminated {
                status: RunStatus::Success
            },
            "{state}"
        );
        assert_ne!(after["updated_at"], before["updated_at"], "{state}");
        let mut expected = before;
        expected["state"] = json!("exited");
        expected["automatic_write_quarantined_at"] = Value::Null;
        expected["automatic_write_quarantine_action_key"] = Value::Null;
        expected["updated_at"] = after["updated_at"].clone();
        assert_eq!(after, expected, "{state}");
    }
    assert_eq!(bystander_after, bystander_before);
}

/// A held terminal belongs to an in-doubt spawn, and an orphaned one to reconciliation. The run
/// still ends (`src/gobby/storage/agents/_lifecycle.py:59-74`).
#[test]
fn ending_a_run_leaves_a_held_or_settled_terminal() {
    let fixture = Fixture::new();
    let cases = [
        (811, "pending", true),
        (812, "live", true),
        (813, "orphaned", false),
        (814, "exited", false),
    ];
    let mut actual = Vec::new();
    for (id, state, held) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, state);
        let before = fixture.stored(TERMINAL_ROW, terminal_for(run_id));
        let held_terminals = if held {
            vec![terminal_for(run_id)]
        } else {
            Vec::new()
        };
        let request = EndedSessionRun {
            held_terminals: &held_terminals,
            ..complete_request(run_id)
        };
        let (outcome, _, _) = end_run(&fixture, &request);
        let after = fixture.stored(TERMINAL_ROW, terminal_for(run_id));
        actual.push((state, outcome, before, after));
    }
    fixture.teardown();
    for (state, outcome, before, after) in actual {
        assert!(
            matches!(outcome, Ok(EndedRunOutcome::Terminated { .. })),
            "{state}: {outcome:?}"
        );
        assert_eq!(after, before, "{state}");
    }
}

/// `src/gobby/storage/agents/_lifecycle.py:346-380`: every live session that names the run
/// expires. A session end is never a daemon stop, so none becomes idle.
#[test]
fn ending_a_run_expires_its_live_sessions() {
    let fixture = Fixture::new();
    let [second, closed, other] = [822, 823, 824].map(Uuid::from_u128);
    for run_id in [RUN, second, closed, other] {
        fixture.seed_run(run_id, "running", None);
    }
    for (run_id, status) in [(second, "paused"), (closed, "closed")] {
        fixture.change_binding(&format!(
            "UPDATE sessions SET agent_run_id = '{RUN}', status = '{status}' WHERE id = '{}'",
            session_for(run_id)
        ));
    }
    let untouched = [session_for(closed), session_for(other), PARENT];
    let before = untouched.map(|id| fixture.stored(SESSION_ROW, id));
    let (outcome, _, transitions) = end_run(&fixture, &complete_request(RUN));
    let after = untouched.map(|id| fixture.stored(SESSION_ROW, id));
    let expired = [RUN, second]
        .map(|run_id| fixture.stored(SESSION_ROW, session_for(run_id))["status"].take());
    fixture.teardown();
    assert!(
        matches!(outcome, Ok(EndedRunOutcome::Terminated { .. })),
        "{outcome:?}"
    );
    assert_eq!(expired, [json!("expired"), json!("expired")]);
    assert_eq!(after, before);
    let mut reported: Vec<_> = transitions
        .into_iter()
        .map(|effects| {
            let transition = effects.transition.expect("reported transition");
            (effects.session_id, transition.status)
        })
        .collect();
    reported.sort();
    let expected = [RUN, second].map(|run_id| (session_for(run_id), "expired".to_owned()));
    assert_eq!(reported, expected);
}

/// The run, its terminal and its sessions change together or not at all.
#[test]
fn a_failed_session_expiry_rolls_back_the_whole_ending() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    connect_readwrite_without_grant(fixture.database.url())
        .expect("fault connection")
        .batch_execute(
            "CREATE FUNCTION refuse_expiry() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN RAISE EXCEPTION 'synthetic expiry failure'; END $$;
             CREATE TRIGGER refuse_expiry BEFORE UPDATE ON sessions
               FOR EACH ROW WHEN (NEW.status = 'expired') EXECUTE FUNCTION refuse_expiry();",
        )
        .expect("make session expiry fail");
    let rows = [
        (
            "SELECT to_jsonb(run)::text FROM agent_runs AS run WHERE id = $1",
            RUN,
        ),
        (TERMINAL_ROW, terminal_for(RUN)),
        (SESSION_ROW, session_for(RUN)),
    ];
    let before = rows.map(|(statement, id)| fixture.stored(statement, id));
    let (outcome, deliveries, transitions) = end_run(&fixture, &complete_request(RUN));
    let after = rows.map(|(statement, id)| fixture.stored(statement, id));
    fixture.teardown();
    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(after, before);
    assert!(deliveries.is_empty());
    assert!(transitions.is_empty());
}

#[test]
fn a_run_the_entry_does_not_end_keeps_its_terminal_and_session() {
    let fixture = Fixture::new();
    let cases = [
        (841, "success", None, None),
        (842, "running", Some("fail"), None),
        (843, "running", None, Some(PARENT)),
    ];
    let mut actual = Vec::new();
    for (id, status, pending_action, session_id) in cases {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, status, pending_action);
        fixture.seed_terminal(run_id, "live");
        let rows = [
            (TERMINAL_ROW, terminal_for(run_id)),
            (SESSION_ROW, session_for(run_id)),
        ];
        let before = rows.map(|(statement, id)| fixture.stored(statement, id));
        let request = EndedSessionRun {
            session_id: session_id.unwrap_or_else(|| session_for(run_id)),
            ..complete_request(run_id)
        };
        let (outcome, _, transitions) = end_run(&fixture, &request);
        let after = rows.map(|(statement, id)| fixture.stored(statement, id));
        actual.push((id, outcome, before, after, transitions));
    }
    fixture.teardown();
    for (id, outcome, before, after, transitions) in actual {
        assert!(
            !matches!(outcome, Err(_) | Ok(EndedRunOutcome::Terminated { .. })),
            "{id}: {outcome:?}"
        );
        assert_eq!(after, before, "{id}");
        assert!(transitions.is_empty(), "{id}");
    }
}

/// Python's order is run, terminal, session (`src/gobby/storage/agents/_lifecycle.py:45-101`).
/// While another transaction holds the terminal, the entry holds the run and not the session.
#[test]
fn the_terminal_is_locked_between_the_run_and_its_session() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let terminal = terminal_for(RUN);
    let mut holder =
        connect_readwrite_without_grant(fixture.database.url()).expect("holder connection");
    let mut held = holder.transaction().expect("begin holding the terminal");
    let holder_pid: i32 = held
        .query_one(
            "SELECT pg_backend_pid() FROM terminals WHERE id = $1 FOR UPDATE",
            &[&terminal],
        )
        .expect("hold the terminal")
        .get(0);
    let runtime = runtime();
    let candidate = fixture.armed_pool("gobby-gdaemon-ended-run-order-candidate");
    let observer = fixture.pool("gobby-gdaemon-ended-run-order-observer");
    let recorder = Recorder::new(&fixture, RUN, false);
    let (entry, blocked) = runtime.block_on(async {
        let entry = tokio::spawn(async move {
            terminate_ended_session_run(
                &candidate,
                &recorder,
                ignore_transitions(),
                &complete_request(RUN),
            )
            .await
        });
        let blocked = tokio::time::timeout(Duration::from_secs(5), async {
            while !entry.is_finished() {
                let blocked: bool = observer
                    .read_snapshot(async |tx| -> Result<_, TransactionError> {
                        Ok(tx
                            .query_one(
                                "SELECT EXISTS (
                                     SELECT 1 FROM pg_stat_activity
                                     WHERE datname = current_database()
                                       AND $1 = ANY(pg_blocking_pids(pid))
                                 )",
                                &[&holder_pid],
                            )
                            .await?
                            .get(0))
                    })
                    .await
                    .expect("observe whether the entry waits for the terminal");
                if blocked {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        })
        .await
        .unwrap_or(false);
        (entry, blocked)
    });
    let mut prober =
        connect_readwrite_without_grant(fixture.database.url()).expect("prober connection");
    // A skipped row is one that another transaction has locked.
    let [run_free, session_free] =
        [("agent_runs", RUN), ("sessions", session_for(RUN))].map(|(table, id)| {
            !prober
                .query(
                    &format!("SELECT 1 FROM {table} WHERE id = $1 FOR UPDATE SKIP LOCKED"),
                    &[&id],
                )
                .expect("probe a row lock")
                .is_empty()
        });
    held.commit().expect("release the terminal");
    drop((holder, prober));
    let outcome = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), entry)
            .await
            .expect("entry finishes after release")
            .expect("entry task")
    });
    drop(observer);
    drop(runtime);
    let state = fixture.stored(TERMINAL_ROW, terminal)["state"].take();
    fixture.teardown();
    assert_eq!((blocked, run_free, session_free), (true, false, true));
    assert_eq!(
        outcome.expect("end run"),
        EndedRunOutcome::Terminated {
            status: RunStatus::Success
        }
    );
    assert_eq!(state, json!("exited"));
}

const RIVAL_SLOT: &str = "synthetic rival capture";
const TERMINATE_REASON: &str = "synthetic termination";

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopReply {
    /// The terminal goes, and the host confirms it.
    Kills,
    /// The terminal goes, but the host does not confirm it.
    GoesUnconfirmed,
    /// The host withdraws the stop and the terminal stays.
    Stays,
    Fails,
    /// The first stop is dispatched and can still take effect: after a delay the host answers
    /// that its outcome is unknown, and every later stop dispatches nothing and answers the
    /// same. The terminal stays.
    InFlight,
    /// The first stop is withdrawn and the terminal stays; a later one kills it.
    CancelsOnce,
    /// The host never answers a stop.
    NeverAnswers,
}

type Hook = Box<dyn Fn() + Send + Sync>;

/// A terminal that records the effects asked of it.
struct FakeTerminal {
    present: std::sync::atomic::AtomicBool,
    presence_fails: bool,
    output: Result<Option<CapturedOutput>, EffectFailure>,
    gone_after_capture: bool,
    stop: StopReply,
    /// The effect during which another connection runs a statement on the database.
    meanwhile: Option<(&'static str, String, String)>,
    effects: Mutex<Vec<&'static str>>,
    /// The attempt the host holds, or `None` to answer every binding as its own.
    attempt: Option<i32>,
    /// The host call, counted from 0, from which the host holds the next attempt.
    respawn_at: Option<usize>,
    /// Every host call, with the attempt it was bound to.
    calls: Mutex<Vec<(&'static str, Option<TerminalIncarnation>)>>,
    /// The host call during which the test's own code runs, on the host's thread.
    hook: Option<(&'static str, Hook)>,
    /// The deadline each stop was given.
    deadlines: Mutex<Vec<Duration>>,
    stop_gate: Option<(tokio::sync::Notify, tokio::sync::Notify)>,
}

fn host_failure() -> EffectFailure {
    EffectFailure {
        code: "synthetic_host_failure".to_owned(),
        stage: None,
    }
}

fn captured_output(text: &str) -> CapturedOutput {
    CapturedOutput {
        text: text.to_owned(),
        truncated: false,
        dropped_bytes: Some(0),
        total_bytes: None,
    }
}

impl FakeTerminal {
    fn live() -> Self {
        Self {
            present: std::sync::atomic::AtomicBool::new(true),
            presence_fails: false,
            output: Ok(Some(captured_output("synthetic output"))),
            gone_after_capture: false,
            stop: StopReply::Kills,
            meanwhile: None,
            effects: Mutex::new(Vec::new()),
            attempt: None,
            respawn_at: None,
            calls: Mutex::new(Vec::new()),
            hook: None,
            deadlines: Mutex::new(Vec::new()),
            stop_gate: None,
        }
    }

    /// Runs `hook` during `effect`.
    fn hooked(self, effect: &'static str, hook: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            hook: Some((effect, Box::new(hook))),
            ..self
        }
    }

    fn deadlines(&self) -> Vec<Duration> {
        self.deadlines.lock().expect("deadline recorder").clone()
    }

    /// A live terminal whose host holds `attempt`, and from host call `respawn_at` on the
    /// attempt after it.
    fn holding(attempt: i32, respawn_at: Option<usize>) -> Self {
        Self {
            attempt: Some(attempt),
            respawn_at,
            ..Self::live()
        }
    }

    /// Records the call, and says whether the host holds an attempt other than the bound one.
    fn other_attempt(&self, call: &'static str, bound: Option<&TerminalIncarnation>) -> bool {
        let mut calls = self.calls.lock().expect("call recorder");
        calls.push((call, bound.cloned()));
        let respawned = self.respawn_at.is_some_and(|at| calls.len() > at);
        let holding = self.attempt.map(|attempt| attempt + i32::from(respawned));
        matches!((bound, holding), (Some(bound), Some(holding)) if bound.attempt_generation != holding)
    }

    fn calls(&self) -> Vec<(&'static str, Option<TerminalIncarnation>)> {
        self.calls.lock().expect("call recorder").clone()
    }

    fn meanwhile(mut self, fixture: &Fixture, effect: &'static str, statement: String) -> Self {
        self.meanwhile = Some((effect, fixture.database.url().to_owned(), statement));
        self
    }

    fn leave(&self) {
        self.present
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn begin(&self, effect: &'static str) {
        self.effects.lock().expect("effect recorder").push(effect);
        self.rival(effect);
    }

    /// Runs the rival statement when `call` is the one it waits for.
    fn rival(&self, call: &'static str) {
        if let Some((during, hook)) = &self.hook
            && *during == call
        {
            hook();
        }
        let Some((during, url, statement)) = &self.meanwhile else {
            return;
        };
        if *during != call {
            return;
        }
        // The blocking client cannot run on a runtime thread.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut client =
                        connect_readwrite_without_grant(url).expect("rival connection");
                    assert_eq!(client.execute(statement, &[]).expect("rival write"), 1);
                })
                .join()
                .expect("rival writer");
        });
    }

    fn effects(&self) -> Vec<&'static str> {
        self.effects.lock().expect("effect recorder").clone()
    }
}

impl RunTerminal for FakeTerminal {
    fn present<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(async move {
            let other = self.other_attempt("present", bound);
            self.rival("present");
            if self.presence_fails {
                return Err(host_failure());
            }
            if other {
                return Ok(Held::OtherAttempt);
            }
            Ok(Held::Attempt(
                self.present.load(std::sync::atomic::Ordering::SeqCst),
            ))
        })
    }

    fn capture<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(async move {
            let other = self.other_attempt("capture", bound);
            self.begin("capture");
            if other {
                return Ok(Held::OtherAttempt);
            }
            if self.gone_after_capture {
                self.leave();
            }
            self.output.clone().map(Held::Attempt)
        })
    }

    fn stop<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
        deadline: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(async move {
            let other = self.other_attempt("stop", bound);
            self.deadlines
                .lock()
                .expect("deadline recorder")
                .push(deadline);
            let earlier = self.effects().iter().filter(|e| **e == "stop").count();
            if self.stop == StopReply::InFlight && earlier > 0 {
                self.rival("stop");
                return Ok(Held::Attempt(StopOutcome::Uncertain));
            }
            self.begin("stop");
            if other {
                return Ok(Held::OtherAttempt);
            }
            if let Some((entered, release)) = &self.stop_gate {
                entered.notify_one();
                release.notified().await;
            }
            match self.stop {
                StopReply::Kills => {
                    self.leave();
                    Ok(Held::Attempt(StopOutcome::Confirmed))
                }
                StopReply::GoesUnconfirmed => {
                    self.leave();
                    Ok(Held::Attempt(StopOutcome::Uncertain))
                }
                StopReply::Stays => Ok(Held::Attempt(StopOutcome::Cancelled)),
                StopReply::Fails => Err(host_failure()),
                StopReply::InFlight => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(Held::Attempt(StopOutcome::Uncertain))
                }
                StopReply::CancelsOnce if earlier == 0 => Ok(Held::Attempt(StopOutcome::Cancelled)),
                StopReply::CancelsOnce => {
                    self.leave();
                    Ok(Held::Attempt(StopOutcome::Confirmed))
                }
                StopReply::NeverAnswers => std::future::pending().await,
            }
        })
    }
}

fn intent(run_id: Uuid, action: TerminalAction) -> TerminationIntent<'static> {
    TerminationIntent {
        run_id,
        action,
        reason: Some(TERMINATE_REASON),
        result_prefix: None,
    }
}

fn stop_with(
    pool: &Pool,
    terminal: &FakeTerminal,
    intent: &TerminationIntent<'_>,
) -> Result<StoppedTerminal, StopFailure> {
    runtime().block_on(capture_then_stop(pool, terminal, intent))
}

fn terminate(
    fixture: &Fixture,
    terminal: &FakeTerminal,
    request: &RunTermination<'_>,
) -> Result<EndedRun, StopFailure> {
    let pool = fixture.armed_pool("gobby-gdaemon-terminate-candidate");
    runtime().block_on(terminate_run(
        &pool,
        terminal,
        ignore_transitions(),
        request,
    ))
}

fn termination(run_id: Uuid, action: TerminalAction) -> RunTermination<'static> {
    RunTermination {
        intent: intent(run_id, action),
        terminal_reason: None,
        close_details: None,
        counters: [0, 0],
        sandbox_violations: None,
        held_terminals: &[],
    }
}

fn stored_run(fixture: &Fixture, run_id: Uuid) -> Value {
    fixture.stored(READ_ROW, run_id)
}

/// The slot that follows the seeded result, with the id the run was given.
fn result_with_slot(run: &Value, text: &str) -> Value {
    let capture_id = run["capture_id"].as_str().unwrap_or_default();
    json!(format!(
        "{STORED_RESULT}\n\n{}",
        slot("TERMINAL", capture_id, PLAIN_META, text)
    ))
}

#[track_caller]
fn assert_done<T: std::fmt::Debug + PartialEq>(outcome: &Result<T, StopFailure>, expected: &T) {
    assert_eq!(outcome.as_ref().ok(), Some(expected), "{outcome:?}");
}

/// Makes storage refuse an update of `table` when `condition` holds.
fn refuse_updates(fixture: &Fixture, name: &str, table: &str, condition: &str) {
    connect_readwrite_without_grant(fixture.database.url())
        .expect("fault connection")
        .batch_execute(&format!(
            "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN RAISE EXCEPTION 'synthetic storage failure'; END $$;
             CREATE TRIGGER {name} BEFORE UPDATE ON {table}
               FOR EACH ROW WHEN ({condition}) EXECUTE FUNCTION {name}();"
        ))
        .expect("make storage fail");
}

/// `src/gobby/agents/capture.py:508-521`.
#[test]
fn competing_capture_preserves_winner_and_stops_nothing() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let terminal = FakeTerminal::live().meanwhile(
        &fixture,
        "capture",
        format!(
            "UPDATE agent_runs SET result = '{RIVAL_SLOT}', capture_id = '{CAPTURE_ID}',
                 capture_revision = 1
             WHERE id = '{RUN}'"
        ),
    );
    let pool = fixture.armed_pool("gobby-gdaemon-stop-candidate");
    let outcome = stop_with(&pool, &terminal, &intent(RUN, TerminalAction::Fail));
    drop(pool);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(
        matches!(outcome, Err(StopFailure::CaptureConflict)),
        "{outcome:?}"
    );
    assert_eq!(terminal.effects(), ["capture"]);
    assert_eq!(run["result"], json!(RIVAL_SLOT));
    assert_eq!(run["capture_id"], json!(CAPTURE_ID));
    assert_eq!(run["capture_revision"], json!(1));
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], json!("fail"));
}

/// `src/gobby/agents/capture.py:471-482` for the intent and `:500-513` for the capture.
#[test]
fn persist_failure_prevents_stop() {
    let cases = [
        (
            "NEW.pending_terminal_action IS NOT NULL",
            &[][..],
            Value::Null,
        ),
        (
            "NEW.capture_revision <> OLD.capture_revision",
            &["capture"][..],
            json!("fail"),
        ),
    ]
    .map(|(condition, effects, pending)| {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.seed_terminal(RUN, "live");
        refuse_updates(&fixture, "refuse_run_write", "agent_runs", condition);
        let terminal = FakeTerminal::live();
        let pool = fixture.armed_pool("gobby-gdaemon-stop-candidate");
        let outcome = stop_with(&pool, &terminal, &intent(RUN, TerminalAction::Fail));
        drop(pool);
        let run = stored_run(&fixture, RUN);
        fixture.teardown();
        (outcome, terminal.effects(), run, effects, pending)
    });
    for (outcome, seen, run, effects, pending) in cases {
        assert!(
            matches!(
                outcome,
                Err(StopFailure::Storage(RunReadError::Transaction(_)))
            ),
            "{outcome:?}"
        );
        assert_eq!(seen, effects);
        assert_eq!(run["status"], json!("running"));
        assert_eq!(run["result"], json!(STORED_RESULT));
        assert_eq!(run["pending_terminal_action"], pending);
    }
}

/// Rust only: Python has no fence epoch on this path.
#[test]
fn lost_fence_authority_prevents_stop() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let unarmed_terminal = FakeTerminal::live();
    let unarmed = fixture.pool("gobby-gdaemon-stop-unarmed");
    let refused = stop_with(
        &unarmed,
        &unarmed_terminal,
        &intent(RUN, TerminalAction::Fail),
    );
    drop(unarmed);
    let terminal = FakeTerminal::live().meanwhile(
        &fixture,
        "capture",
        "UPDATE deployment_runtime SET fencing_epoch = 2".to_owned(),
    );
    let pool = fixture.armed_pool("gobby-gdaemon-stop-superseded");
    let superseded = stop_with(&pool, &terminal, &intent(RUN, TerminalAction::Fail));
    drop(pool);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(
        matches!(
            refused,
            Err(StopFailure::Storage(RunReadError::Transaction(
                TransactionError::Unfenced
            )))
        ),
        "{refused:?}"
    );
    assert!(unarmed_terminal.effects().is_empty());
    assert!(
        matches!(
            superseded,
            Err(StopFailure::Storage(RunReadError::Transaction(
                TransactionError::Stale(_)
            )))
        ),
        "{superseded:?}"
    );
    assert_eq!(terminal.effects(), ["capture"]);
    assert_eq!(run["result"], json!(STORED_RESULT));
}

/// `src/gobby/agents/capture.py:486-488`. Only a completion with a result skips the capture.
#[test]
fn the_capture_is_stored_before_the_stop_unless_a_completion_has_a_result() {
    let fixture = Fixture::new();
    let second = Uuid::from_u128(RUN.as_u128() + 1);
    let third = Uuid::from_u128(RUN.as_u128() + 2);
    for run_id in [RUN, second, third] {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
    }
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET result = ' ' WHERE id = '{third}'"
    ));
    let pool = fixture.armed_pool("gobby-gdaemon-stop-candidate");
    let outcomes = [
        (RUN, TerminalAction::Complete),
        (second, TerminalAction::Cancel),
        (third, TerminalAction::Complete),
    ]
    .map(|(run_id, action)| {
        let terminal = FakeTerminal::live();
        let outcome = stop_with(&pool, &terminal, &intent(run_id, action));
        (outcome, terminal.effects(), stored_run(&fixture, run_id))
    });
    drop(pool);
    fixture.teardown();
    let [
        (kept, kept_effects, kept_run),
        (cancelled, cancelled_effects, cancelled_run),
        (blank, blank_effects, blank_run),
    ] = outcomes;
    let stopped = |captured: Option<&str>| StoppedTerminal {
        effect: StopEffect::Killed,
        captured: captured.map(str::to_owned),
    };
    assert_done(&kept, &stopped(None));
    assert_eq!(kept_effects, ["stop"]);
    assert_eq!(kept_run["result"], json!(STORED_RESULT));
    assert_eq!(kept_run["capture_id"], Value::Null);
    assert_done(&cancelled, &stopped(Some("synthetic output")));
    assert_eq!(cancelled_effects, ["capture", "stop"]);
    assert_eq!(
        cancelled_run["result"],
        result_with_slot(&cancelled_run, "synthetic output")
    );
    assert_eq!(cancelled_run["capture_revision"], json!(1));
    assert_done(&blank, &stopped(Some("synthetic output")));
    assert_eq!(blank_effects, ["capture", "stop"]);
    for run in [kept_run, cancelled_run, blank_run] {
        assert_eq!(run["status"], json!("running"));
        assert_ne!(run["pending_terminal_action"], Value::Null);
    }
}

/// `src/gobby/agents/capture.py:489-500`.
#[test]
fn a_failed_capture_is_noted_and_the_terminal_still_stops() {
    let fixture = Fixture::new();
    let second = Uuid::from_u128(RUN.as_u128() + 1);
    let pool = fixture.armed_pool("gobby-gdaemon-stop-candidate");
    let cases = [
        (
            RUN,
            Err(host_failure()),
            "[capture failed: synthetic_host_failure]",
        ),
        (
            second,
            Ok(None),
            "[capture failed: capture-pane returned no output]",
        ),
    ]
    .map(|(run_id, output, note)| {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        let terminal = FakeTerminal {
            output,
            ..FakeTerminal::live()
        };
        let outcome = stop_with(&pool, &terminal, &intent(run_id, TerminalAction::Fail));
        (
            outcome,
            terminal.effects(),
            stored_run(&fixture, run_id),
            note,
        )
    });
    drop(pool);
    fixture.teardown();
    for (outcome, effects, run, note) in cases {
        assert_done(
            &outcome,
            &StoppedTerminal {
                effect: StopEffect::Killed,
                captured: Some(note.to_owned()),
            },
        );
        assert_eq!(effects, ["capture", "stop"]);
        assert_eq!(run["result"], result_with_slot(&run, note));
    }
}

/// `src/gobby/agents/capture.py:498-500`. A retry keeps the capture it already has.
#[test]
fn a_failed_capture_of_a_gone_terminal_keeps_the_stored_one() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let stored = format!(
        "{STORED_RESULT}\n\n{}",
        slot("TERMINAL", CAPTURE_ID, PLAIN_META, "first output")
    );
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET result = '{stored}', capture_id = '{CAPTURE_ID}',
             capture_revision = 1
         WHERE id = '{RUN}'"
    ));
    let terminal = FakeTerminal {
        output: Err(host_failure()),
        gone_after_capture: true,
        ..FakeTerminal::live()
    };
    let pool = fixture.armed_pool("gobby-gdaemon-stop-candidate");
    let outcome = stop_with(&pool, &terminal, &intent(RUN, TerminalAction::Fail));
    drop(pool);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(
        matches!(&outcome, Ok(stopped) if stopped.effect == StopEffect::AlreadyAbsent),
        "{outcome:?}"
    );
    assert_eq!(terminal.effects(), ["capture"]);
    assert_eq!(run["result"], json!(stored));
    assert_eq!(run["capture_revision"], json!(1));
}

/// `src/gobby/agents/capture.py:523-546`. Only an absent terminal counts as stopped.
#[test]
fn the_stop_is_judged_by_whether_the_terminal_is_gone() {
    let fixture = Fixture::new();
    let pool = fixture.armed_pool("gobby-gdaemon-stop-candidate");
    let cases = [
        (true, StopReply::GoesUnconfirmed),
        (false, StopReply::Kills),
        (true, StopReply::Stays),
        (true, StopReply::Fails),
    ];
    let mut actual = Vec::new();
    for (run_id, (present, stop)) in (RUN.as_u128()..).map(Uuid::from_u128).zip(cases) {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        let terminal = FakeTerminal {
            present: std::sync::atomic::AtomicBool::new(present),
            stop,
            ..FakeTerminal::live()
        };
        let outcome = stop_with(&pool, &terminal, &intent(run_id, TerminalAction::Complete));
        actual.push((outcome, terminal.effects(), stored_run(&fixture, run_id)));
    }
    let unreadable = FakeTerminal {
        presence_fails: true,
        ..FakeTerminal::live()
    };
    let unknown = stop_with(&pool, &unreadable, &intent(RUN, TerminalAction::Complete));
    drop(pool);
    fixture.teardown();
    let absent = StoppedTerminal {
        effect: StopEffect::AlreadyAbsent,
        captured: None,
    };
    assert!(
        matches!(&actual[0].0, Ok(stopped) if *stopped == absent),
        "{:?}",
        actual[0].0
    );
    assert_eq!(actual[0].1, ["stop"]);
    assert!(
        matches!(&actual[1].0, Ok(stopped) if *stopped == absent),
        "{:?}",
        actual[1].0
    );
    assert!(actual[1].1.is_empty());
    assert!(
        matches!(actual[2].0, Err(StopFailure::Stop(None))),
        "{:?}",
        actual[2].0
    );
    assert!(
        matches!(&actual[3].0, Err(StopFailure::Stop(Some(failure))) if *failure == host_failure()),
        "{:?}",
        actual[3].0
    );
    for (_, _, run) in &actual {
        assert_eq!(run["status"], json!("running"));
        assert_eq!(run["pending_terminal_action"], json!("complete"));
    }
    assert!(
        matches!(&unknown, Err(StopFailure::Presence(failure)) if *failure == host_failure()),
        "{unknown:?}"
    );
    assert!(unreadable.effects().is_empty());
}

/// `_intent_rejected`, `src/gobby/agents/capture.py:269-282`.
#[test]
fn an_inactive_run_is_neither_captured_nor_stopped() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "cancelled", None);
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let outcome = terminate(&fixture, &terminal, &termination(RUN, TerminalAction::Fail));
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(
        matches!(
            outcome,
            Err(StopFailure::NotActive {
                status: RunStatus::Cancelled
            })
        ),
        "{outcome:?}"
    );
    assert!(terminal.effects().is_empty());
    assert_eq!(after, before);
}

/// `_intent_rejected`, `src/gobby/agents/capture.py:269-272`.
#[test]
fn a_missing_run_is_neither_captured_nor_stopped() {
    let fixture = Fixture::new();
    let terminal = FakeTerminal::live();
    let outcome = terminate(&fixture, &terminal, &termination(RUN, TerminalAction::Fail));
    fixture.teardown();
    assert!(matches!(outcome, Err(StopFailure::NotFound)), "{outcome:?}");
    assert!(terminal.effects().is_empty());
}

/// `_default_terminalize` and `_terminal_error`, `src/gobby/agents/capture.py:197-223`, over
/// `complete`, `fail`, `timeout` and `cancel` in `src/gobby/storage/agents/_lifecycle.py`.
#[test]
fn each_action_writes_its_own_ending() {
    let fixture = Fixture::new();
    let output: Vec<String> = (1..=25).map(|line| format!("line {line}")).collect();
    let with_tail = format!(
        "{TERMINATE_REASON}\n\n--- Last 20 lines of terminal output ---\n{}\n\
         [full capture in agent_runs.result]",
        output[5..].join("\n")
    );
    let output = output.join("\n");
    let cases = [
        (
            TerminalAction::Complete,
            RunStatus::Success,
            "success",
            Value::Null,
            Value::Null,
            [0, 0],
        ),
        (
            TerminalAction::Fail,
            RunStatus::Error,
            "error",
            json!(with_tail),
            Value::Null,
            [0, 0],
        ),
        (
            TerminalAction::Timeout,
            RunStatus::Timeout,
            "timeout",
            json!(with_tail),
            Value::Null,
            [0, 0],
        ),
        (
            TerminalAction::Cancel,
            RunStatus::Cancelled,
            "cancelled",
            json!("prior synthetic error"),
            json!("user_cancelled"),
            [1, 2],
        ),
    ];
    let mut actual = Vec::new();
    for (run_id, case) in (RUN.as_u128()..).map(Uuid::from_u128).zip(cases) {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        let terminal = FakeTerminal {
            output: Ok(Some(captured_output(&output))),
            ..FakeTerminal::live()
        };
        let mut request = termination(run_id, case.0);
        if case.0 == TerminalAction::Cancel {
            request.intent.reason = Some("user_cancelled");
        }
        let outcome = terminate(&fixture, &terminal, &request);
        let run = stored_run(&fixture, run_id);
        let states = [
            fixture.stored(TERMINAL_ROW, terminal_for(run_id))["state"].take(),
            fixture.stored(SESSION_ROW, session_for(run_id))["status"].take(),
        ];
        actual.push((case, outcome, run, states));
    }
    fixture.teardown();
    for ((action, status, text, error, reason, counters), outcome, run, states) in actual {
        assert_done(
            &outcome,
            &EndedRun {
                status,
                ended_here: true,
                effect: StopEffect::Killed,
            },
        );
        assert_eq!(run["status"], json!(text));
        assert_eq!(run["error"], error, "{action:?}");
        assert_eq!(run["terminal_reason"], reason, "{action:?}");
        assert_eq!(
            [&run["tool_calls_count"], &run["turns_used"]],
            [&json!(counters[0]), &json!(counters[1])],
            "{action:?}"
        );
        let result = match action {
            TerminalAction::Complete => json!(STORED_RESULT),
            _ => result_with_slot(&run, &output),
        };
        assert_eq!(run["result"], result, "{action:?}");
        for column in [
            "pending_terminal_action",
            "pending_terminal_reason",
            "termination_requested_at",
            "pid",
        ] {
            assert_eq!(run[column], Value::Null, "{action:?}: {column}");
        }
        assert_ne!(run["completed_at"], Value::Null, "{action:?}");
        assert_eq!(states, [json!("exited"), json!("expired")], "{action:?}");
    }
}

/// `src/gobby/storage/agents/_lifecycle.py:62-98`.
#[test]
fn the_ending_keeps_a_held_terminal_and_stores_the_violation_count() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET resume_metadata_json = '{{\"sandbox\": {{}}}}' WHERE id = '{RUN}'"
    ));
    let held = [terminal_for(RUN)];
    let outcome = terminate(
        &fixture,
        &FakeTerminal::live(),
        &RunTermination {
            sandbox_violations: Some(COUNTED),
            held_terminals: &held,
            ..termination(RUN, TerminalAction::Fail)
        },
    );
    let run = stored_run(&fixture, RUN);
    let state = fixture.stored(TERMINAL_ROW, terminal_for(RUN))["state"].take();
    fixture.teardown();
    assert_done(
        &outcome,
        &EndedRun {
            status: RunStatus::Error,
            ended_here: true,
            effect: StopEffect::Killed,
        },
    );
    assert_eq!(state, json!("live"));
    assert_eq!(
        run["resume_metadata_json"]["sandbox"],
        json!({
            "violation_count": COUNTED.count,
            "violation_count_truncated": COUNTED.truncated,
        })
    );
}

/// `src/gobby/agents/capture.py:563-571`. The first ending wins. The host stop holds the run
/// row, so the other ending lands just before it.
#[test]
fn a_run_ended_during_the_stop_keeps_that_ending() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let terminal = FakeTerminal::live().meanwhile(
        &fixture,
        "present",
        format!(
            "UPDATE agent_runs SET status = 'cancelled', error = NULL,
                 pending_terminal_action = NULL, pending_terminal_reason = NULL,
                 termination_requested_at = NULL, pid = NULL, completed_at = to_timestamp(42)
             WHERE id = '{RUN}'"
        ),
    );
    let outcome = terminate(
        &fixture,
        &terminal,
        &termination(RUN, TerminalAction::Complete),
    );
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_done(
        &outcome,
        &EndedRun {
            status: RunStatus::Cancelled,
            ended_here: false,
            effect: StopEffect::Killed,
        },
    );
    assert_eq!(run["status"], json!("cancelled"));
    assert_eq!(run["error"], Value::Null);
    assert_eq!(run["completed_at"], json!("1970-01-01T00:00:42+00:00"));
}

/// `src/gobby/agents/capture.py:548-562`. The stored intent lets a later pass end the run.
#[test]
fn a_failed_ending_keeps_the_intent_of_the_stopped_run() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    refuse_updates(
        &fixture,
        "refuse_expiry",
        "sessions",
        "NEW.status = 'expired'",
    );
    let terminal = FakeTerminal::live();
    let outcome = terminate(&fixture, &terminal, &termination(RUN, TerminalAction::Fail));
    let run = stored_run(&fixture, RUN);
    let state = fixture.stored(TERMINAL_ROW, terminal_for(RUN))["state"].take();
    fixture.teardown();
    assert!(
        matches!(outcome, Err(StopFailure::Ending(_))),
        "{outcome:?}"
    );
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], json!("fail"));
    assert_eq!(state, json!("live"));
}

/// `src/gobby/agents/capture.py:508-546`. Each failure returns before the terminal transition.
#[test]
fn a_run_does_not_end_while_its_terminal_may_remain() {
    let fixture = Fixture::new();
    let cases = [
        FakeTerminal {
            stop: StopReply::Stays,
            ..FakeTerminal::live()
        },
        FakeTerminal {
            stop: StopReply::Fails,
            ..FakeTerminal::live()
        },
        FakeTerminal {
            presence_fails: true,
            ..FakeTerminal::live()
        },
        FakeTerminal::live().meanwhile(
            &fixture,
            "capture",
            format!(
                "UPDATE agent_runs SET capture_id = '{CAPTURE_ID}', capture_revision = 1
                 WHERE id = '{}'",
                Uuid::from_u128(RUN.as_u128() + 3)
            ),
        ),
    ];
    let mut actual = Vec::new();
    for (run_id, terminal) in (RUN.as_u128()..).map(Uuid::from_u128).zip(cases) {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        let outcome = terminate(
            &fixture,
            &terminal,
            &termination(run_id, TerminalAction::Fail),
        );
        let states = [
            stored_run(&fixture, run_id)["status"].take(),
            stored_run(&fixture, run_id)["pending_terminal_action"].take(),
            fixture.stored(TERMINAL_ROW, terminal_for(run_id))["state"].take(),
            fixture.stored(SESSION_ROW, session_for(run_id))["status"].take(),
        ];
        actual.push((outcome, states));
    }
    fixture.teardown();
    let outcomes: Vec<_> = actual.iter().map(|(outcome, _)| outcome).collect();
    assert!(
        matches!(
            outcomes[..],
            [
                Err(StopFailure::Stop(None)),
                Err(StopFailure::Stop(Some(_))),
                Err(StopFailure::Presence(_)),
                Err(StopFailure::CaptureConflict),
            ]
        ),
        "{outcomes:?}"
    );
    for (outcome, states) in actual {
        assert_eq!(
            states,
            [
                json!("running"),
                json!("fail"),
                json!("live"),
                json!("active")
            ],
            "{outcome:?}"
        );
    }
}

/// `src/gobby/storage/agents/_lifecycle.py:346-391`, over every live status in
/// `src/gobby/storage/sessions/_constants.py:43-52`. Parked sessions resume after the restart.
#[test]
fn a_daemon_stop_parks_the_runs_sessions() {
    let fixture = Fixture::new();
    let cases = [
        ("active", "idle"),
        ("waiting", "idle"),
        ("idle", "idle"),
        ("awaiting_input", "idle"),
        ("awaiting_approval", "idle"),
        ("awaiting_handoff", "idle"),
        ("paused", "paused"),
        ("interrupted", "interrupted"),
    ];
    let mut sessions = Vec::new();
    for (run_id, (before, after)) in (RUN.as_u128()..).map(Uuid::from_u128).zip(cases) {
        fixture.seed_run(run_id, "running", None);
        fixture.change_binding(&format!(
            "UPDATE sessions SET agent_run_id = '{RUN}', status = '{before}' WHERE id = '{}'",
            session_for(run_id)
        ));
        sessions.push((session_for(run_id), before, after));
    }
    fixture.seed_terminal(RUN, "live");
    let mut request = termination(RUN, TerminalAction::Cancel);
    request.intent.reason = Some("daemon_stop");
    let outcome = terminate(&fixture, &FakeTerminal::live(), &request);
    let run = stored_run(&fixture, RUN);
    let statuses: Vec<_> = sessions
        .into_iter()
        .map(|(session, before, after)| {
            let stored = fixture.stored(SESSION_ROW, session)["status"].take();
            (before, after, stored)
        })
        .collect();
    fixture.teardown();
    assert_done(
        &outcome,
        &EndedRun {
            status: RunStatus::Cancelled,
            ended_here: true,
            effect: StopEffect::Killed,
        },
    );
    assert_eq!(run["terminal_reason"], json!("daemon_stop"));
    for (before, after, stored) in statuses {
        assert_eq!(stored, json!(after), "{before}");
    }
}

const NO_ACTIVITY: &str = "Agent completed with no activity (0 tool calls, 0 turns)";

fn interrupted(
    run_id: Uuid,
    action: Option<TerminalAction>,
    reason: Option<&str>,
) -> TerminationCandidate {
    TerminationCandidate {
        run_id,
        terminal_id: Some(terminal_for(run_id)),
        child_session_id: Some(session_for(run_id)),
        started_at: None,
        action,
        reason: reason.map(str::to_owned),
        requested_at: None,
        counters: [1, 2],
    }
}

/// The time `to_timestamp(seconds)` stores.
fn stamped(seconds: u64) -> Option<std::time::SystemTime> {
    Some(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
}

fn candidates(fixture: &Fixture, limit: i64) -> Vec<TerminationCandidate> {
    let pool = fixture.pool("gobby-gdaemon-candidate-reader");
    let machine = "60000000-0000-0000-0000-000000000001";
    runtime()
        .block_on(termination_candidates(
            &pool,
            machine.parse().expect("fixture machine"),
            limit,
        ))
        .expect("read candidates")
}

/// Retries the run and returns the outcome with the completions handed off.
fn retry(
    fixture: &Fixture,
    terminal: &FakeTerminal,
    candidate: &TerminationCandidate,
    counters: [i32; 2],
    admission_closed: bool,
) -> (Result<Option<EndedRun>, StopFailure>, Vec<Delivery>) {
    runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-retry-candidate");
        let recorder = Recorder::new(fixture, candidate.run_id, admission_closed);
        let request = TerminationRetry {
            candidate,
            counters,
            close_details: None,
            sandbox_violations: None,
            held_terminals: &[],
        };
        let outcome =
            retry_termination(&pool, terminal, &recorder, ignore_transitions(), &request).await;
        (outcome, recorder.finish())
    })
}

/// Starts a new pending attempt on the run's terminal, as `bump_attempt_generation` in
/// `src/gobby/storage/terminal_settlement.py` does for a same-row retry.
fn retried_attempt() -> String {
    format!(
        "UPDATE terminals SET state = 'pending', attempt_generation = attempt_generation + 1,
             locator = NULL, locator_key = NULL, host_epoch = NULL
         WHERE id = '{}'",
        terminal_for(RUN)
    )
}

/// Lands [`retried_attempt`] once a stored intent has named its attempt, after the terminal was
/// read under the lock.
fn retry_the_attempt_after_the_intent(fixture: &Fixture) {
    connect_readwrite_without_grant(fixture.database.url())
        .expect("retry connection")
        .batch_execute(&format!(
            "CREATE FUNCTION retry_attempt() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN {}; RETURN NULL; END $$;
             CREATE TRIGGER retry_attempt AFTER UPDATE ON agent_runs FOR EACH ROW
               WHEN (OLD.resume_metadata_json -> 'terminal_intent_attempt' IS NULL
                     AND NEW.resume_metadata_json -> 'terminal_intent_attempt' IS NOT NULL)
               EXECUTE FUNCTION retry_attempt();",
            retried_attempt()
        ))
        .expect("retry the attempt after the intent");
}

/// The intent a retry stores itself, for a run whose session ended, is for the attempt that
/// retry admitted.
#[test]
fn a_retry_of_a_cut_short_retry_leaves_a_replacement() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.change_binding(&format!(
        "UPDATE sessions SET status = 'expired' WHERE id = '{}'",
        session_for(RUN)
    ));
    let selected = candidates(&fixture, 10);
    assert_eq!(selected[0].action, None);
    let stuck = FakeTerminal {
        stop: StopReply::Fails,
        ..FakeTerminal::live()
    };
    let (outcome, _) = retry(&fixture, &stuck, &selected[0], [0, 0], false);
    assert!(matches!(outcome, Err(StopFailure::Stop(_))), "{outcome:?}");
    assert_a_retry_leaves_a_replacement(&fixture, TerminalAction::Fail);
    fixture.teardown();
}

/// An intent names its attempt beside whatever metadata an older release stored, read as
/// `normalize_resume_metadata` in `src/gobby/agents/resume_metadata.py` reads it.
#[test]
fn an_intent_beside_old_metadata_leaves_a_replacement() {
    let fixture = Fixture::new();
    let kept = json!({"provider_cli_mode": "synthetic"});
    let cases = [
        (json!(kept.to_string()), kept.clone()),
        (kept.clone(), kept),
        (json!("synthetic"), json!({})),
        (json!(["synthetic"]), json!({})),
        (json!(7), json!({})),
        (json!(null), json!({})),
    ];
    let stuck = FakeTerminal {
        stop: StopReply::Fails,
        ..FakeTerminal::live()
    };
    let (mut named, mut wanted) = (Vec::new(), Vec::new());
    for (id, (metadata, expected)) in (751..).zip(cases) {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET resume_metadata_json = '{metadata}' WHERE id = '{run_id}'"
        ));
        let outcome = terminate(
            &fixture,
            &stuck,
            &termination(run_id, TerminalAction::Cancel),
        );
        assert!(matches!(outcome, Err(StopFailure::Stop(_))), "{outcome:?}");
        let mut stored = stored_run(&fixture, run_id)["resume_metadata_json"].take();
        let marker = stored
            .as_object_mut()
            .and_then(|stored| stored.remove("terminal_intent_attempt"));
        named.push((metadata.clone(), marker.is_some(), stored));
        wanted.push((metadata, true, expected));
        fixture.change_binding(&format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
            terminal_for(run_id)
        ));
    }
    let mut retried = Vec::new();
    for candidate in candidates(&fixture, 10) {
        let terminal = FakeTerminal::live();
        let (outcome, _) = retry(&fixture, &terminal, &candidate, [0, 0], false);
        let run = stored_run(&fixture, candidate.run_id);
        retried.push((
            matches!(outcome, Ok(None)),
            terminal.calls().is_empty(),
            run["status"].clone(),
            run["pending_terminal_action"].clone(),
        ));
    }
    fixture.teardown();
    assert_eq!(named, wanted);
    assert_eq!(
        retried,
        vec![(true, true, json!("running"), Value::Null); named.len()]
    );
}

/// Replaces the terminal attempt [`RUN`] was on when its intent was stored, then retries.
#[track_caller]
fn assert_a_retry_leaves_a_replacement(fixture: &Fixture, stored: TerminalAction) {
    fixture.change_binding(&format!(
        "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
        terminal_for(RUN)
    ));
    assert_a_retry_withdraws(fixture, stored);
}

/// Retries [`RUN`], whose attempt was replaced since its intent was stored. The intent must be
/// withdrawn, and the replacement neither asked nor ended.
#[track_caller]
fn assert_a_retry_withdraws(fixture: &Fixture, stored: TerminalAction) {
    let selected = candidates(fixture, 10);
    assert_eq!(
        selected.iter().map(|run| run.action).collect::<Vec<_>>(),
        [Some(stored)]
    );
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(fixture, &terminal, &selected[0], [0, 0], false);
    let run = stored_run(fixture, RUN);
    assert_done(&outcome, &None);
    assert!(terminal.calls().is_empty(), "{:?}", terminal.calls());
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], Value::Null);
}

fn existing_delivery(run_id: Uuid, status: &str, verb: &str) -> Delivery {
    Delivery {
        handoff: CompletionHandoff::Existing {
            run_id,
            message: Some(format!("Agent {run_id} {verb}")),
        },
        stored_status: Some(status.to_owned()),
    }
}

fn with_output(reason: &str) -> Value {
    json!(format!(
        "{reason}\n\n--- Last 20 lines of terminal output ---\nsynthetic output\n\
         [full capture in agent_runs.result]"
    ))
}

/// `src/gobby/agents/lifecycle_reconciliation.py:65-216`. The first stop fails, a retry ends the
/// run, and a late second retry finds it ended.
#[test]
fn interrupted_stop_retries_to_one_terminal_and_delivery() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let stuck = FakeTerminal {
        stop: StopReply::Stays,
        ..FakeTerminal::live()
    };
    let interruption = terminate(&fixture, &stuck, &termination(RUN, TerminalAction::Timeout));
    let listed = candidates(&fixture, 100);
    // The interrupted stop stamped its request time from the database clock.
    let candidate = TerminationCandidate {
        requested_at: listed.first().and_then(|listed| listed.requested_at),
        ..interrupted(RUN, Some(TerminalAction::Timeout), Some(TERMINATE_REASON))
    };
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    let ended = stored_run(&fixture, RUN);
    let states = [
        fixture.stored(TERMINAL_ROW, terminal_for(RUN))["state"].take(),
        fixture.stored(SESSION_ROW, session_for(RUN))["status"].take(),
    ];
    let late_terminal = FakeTerminal::live();
    let (late, late_deliveries) = retry(&fixture, &late_terminal, &candidate, [9, 9], false);
    let after = stored_run(&fixture, RUN);
    let left = candidates(&fixture, 100);
    fixture.teardown();
    assert!(
        matches!(interruption, Err(StopFailure::Stop(None))),
        "{interruption:?}"
    );
    assert_done(
        &outcome,
        &Some(EndedRun {
            status: RunStatus::Timeout,
            ended_here: true,
            effect: StopEffect::Killed,
        }),
    );
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    assert_eq!(deliveries, [existing_delivery(RUN, "timeout", "failed")]);
    assert_eq!(ended["status"], json!("timeout"));
    assert_eq!(ended["error"], with_output(TERMINATE_REASON));
    assert_eq!(ended["tool_calls_count"], json!(3));
    assert_eq!(ended["turns_used"], json!(4));
    assert_eq!(states, [json!("exited"), json!("expired")]);
    assert!(
        matches!(
            late,
            Err(StopFailure::NotActive {
                status: RunStatus::Timeout
            })
        ),
        "{late:?}"
    );
    assert!(late_terminal.effects().is_empty());
    assert!(late_deliveries.is_empty(), "{late_deliveries:?}");
    assert_eq!(after, ended);
    assert_eq!(listed, [candidate]);
    assert!(left.is_empty(), "{left:?}");
}

/// `src/gobby/agents/agent_cleanup.py:403-411`. Python notifies only for its own transition.
#[test]
fn a_retry_hands_off_only_an_ending_it_stored() {
    let fixture = Fixture::new();
    let second = Uuid::from_u128(RUN.as_u128() + 1);
    for (run_id, action) in [(RUN, "complete"), (second, "fail")] {
        fixture.seed_run(run_id, "running", Some(action));
        fixture.seed_terminal(run_id, "live");
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET pending_terminal_reason = '{TERMINATE_REASON}'
             WHERE id = '{run_id}'"
        ));
    }
    // A completion with its result stored takes no capture, and an admitted stop holds the
    // run row, so the rival ending lands at the presence check before the stop.
    let ended_elsewhere = FakeTerminal::live().meanwhile(
        &fixture,
        "present",
        format!(
            "UPDATE agent_runs SET status = 'success', pending_terminal_action = NULL,
                 completed_at = to_timestamp(42)
             WHERE id = '{RUN}'"
        ),
    );
    let captured_elsewhere = FakeTerminal::live().meanwhile(
        &fixture,
        "capture",
        format!(
            "UPDATE agent_runs SET capture_id = '{CAPTURE_ID}', capture_revision = 1
             WHERE id = '{second}'"
        ),
    );
    let fail = Some(TerminalAction::Fail);
    let (lost, lost_deliveries) = retry(
        &fixture,
        &ended_elsewhere,
        &interrupted(RUN, Some(TerminalAction::Complete), Some(TERMINATE_REASON)),
        [1, 2],
        false,
    );
    let (conflict, conflict_deliveries) = retry(
        &fixture,
        &captured_elsewhere,
        &interrupted(second, fail, Some(TERMINATE_REASON)),
        [1, 2],
        false,
    );
    let run = stored_run(&fixture, second);
    fixture.teardown();
    assert_eq!(ended_elsewhere.effects(), ["stop"]);
    assert_done(
        &lost,
        &Some(EndedRun {
            status: RunStatus::Success,
            ended_here: false,
            effect: StopEffect::Killed,
        }),
    );
    assert!(lost_deliveries.is_empty(), "{lost_deliveries:?}");
    assert!(
        matches!(conflict, Err(StopFailure::CaptureConflict)),
        "{conflict:?}"
    );
    assert!(conflict_deliveries.is_empty(), "{conflict_deliveries:?}");
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], json!("fail"));
}

/// `src/gobby/agents/lifecycle_reconciliation.py:115-156`. Without a recorded action, a run with
/// no activity failed and any other run completed.
#[test]
fn a_retry_picks_the_ending_from_the_intent_or_the_activity() {
    let fixture = Fixture::new();
    let unnamed = with_output("Agent termination requested");
    let idle = with_output(NO_ACTIVITY);
    let cancelled = json!("prior synthetic error");
    let cases = [
        (None, [0, 0], "error", idle.clone(), Value::Null, "failed"),
        (
            None,
            [0, 1],
            "success",
            Value::Null,
            Value::Null,
            "completed",
        ),
        (
            None,
            [1, 0],
            "success",
            Value::Null,
            Value::Null,
            "completed",
        ),
        (
            Some(TerminalAction::Complete),
            [0, 0],
            "success",
            Value::Null,
            Value::Null,
            "completed",
        ),
        (
            Some(TerminalAction::Fail),
            [3, 4],
            "error",
            idle,
            Value::Null,
            "failed",
        ),
        (
            Some(TerminalAction::Timeout),
            [3, 4],
            "timeout",
            unnamed,
            Value::Null,
            "failed",
        ),
        (
            Some(TerminalAction::Cancel),
            [3, 4],
            "cancelled",
            cancelled,
            json!("user_cancelled"),
            "cancelled",
        ),
    ];
    let mut actual = Vec::new();
    for (run_id, case) in (RUN.as_u128()..).map(Uuid::from_u128).zip(cases) {
        // Each run is one the candidate read returns: its intent is stored, or its session ended.
        fixture.seed_run(run_id, "running", case.0.map(TerminalAction::as_str));
        fixture.seed_terminal(run_id, "live");
        if case.0.is_none() {
            let session = session_for(run_id);
            fixture.change_binding(&format!(
                "UPDATE sessions SET status = 'expired' WHERE id = '{session}'"
            ));
        }
        let (outcome, deliveries) = retry(
            &fixture,
            &FakeTerminal::live(),
            &interrupted(run_id, case.0, None),
            case.1,
            false,
        );
        actual.push((
            run_id,
            case,
            outcome,
            deliveries,
            stored_run(&fixture, run_id),
        ));
    }
    fixture.teardown();
    for (run_id, case, outcome, deliveries, run) in actual {
        let (action, counters, status, error, reason, verb) = case;
        assert!(
            matches!(
                outcome,
                Ok(Some(EndedRun {
                    ended_here: true,
                    ..
                }))
            ),
            "{action:?}: {outcome:?}"
        );
        assert_eq!(deliveries, [existing_delivery(run_id, status, verb)]);
        assert_eq!(run["status"], json!(status), "{action:?}");
        assert_eq!(run["error"], error, "{action:?}");
        assert_eq!(run["terminal_reason"], reason, "{action:?}");
        // A cancelled run keeps its stored counts.
        let stored = if status == "cancelled" {
            [1, 2]
        } else {
            counters
        };
        assert_eq!(
            [&run["tool_calls_count"], &run["turns_used"]],
            [&json!(stored[0]), &json!(stored[1])],
            "{action:?}"
        );
    }
}

/// A closing daemon refuses hand-offs. The run is already ended by then.
#[test]
fn a_refused_hand_off_leaves_the_retried_run_ended() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", Some("complete"));
    fixture.seed_terminal(RUN, "live");
    let (outcome, deliveries) = retry(
        &fixture,
        &FakeTerminal::live(),
        &interrupted(RUN, Some(TerminalAction::Complete), None),
        [1, 2],
        true,
    );
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_done(
        &outcome,
        &Some(EndedRun {
            status: RunStatus::Success,
            ended_here: true,
            effect: StopEffect::Killed,
        }),
    );
    assert_eq!(deliveries, [existing_delivery(RUN, "success", "completed")]);
    assert_eq!(run["status"], json!("success"));
}

/// `list_termination_candidates`, `src/gobby/storage/agents/_termination.py:116-150`.
#[test]
fn candidates_are_this_machines_unfinished_terminations() {
    let fixture = Fixture::new();
    let run = |offset: u128| Uuid::from_u128(RUN.as_u128() + offset);
    let [late, early, child_gone, linked_gone] = [run(0), run(1), run(2), run(3)];
    let [exited, attached, finished, foreign] = [run(4), run(5), run(6), run(7)];
    fixture.seed_run(late, "running", Some("fail"));
    fixture.seed_run(early, "pending", Some("cancel"));
    fixture.seed_run(child_gone, "running", None);
    fixture.seed_run(linked_gone, "pending", None);
    fixture.seed_run(exited, "running", None);
    fixture.seed_run(attached, "running", None);
    fixture.seed_run(finished, "success", Some("complete"));
    fixture.seed_run(foreign, "running", Some("fail"));
    for (run_id, state) in [
        (child_gone, "live"),
        (linked_gone, "pending"),
        (exited, "exited"),
        (attached, "live"),
        (finished, "live"),
    ] {
        fixture.seed_terminal(run_id, state);
    }
    // One session is found only from its run, the other only from the session row.
    for (session, change) in [
        (
            session_for(child_gone),
            "status = 'expired', agent_run_id = NULL",
        ),
        (session_for(linked_gone), "status = 'deleted'"),
        (session_for(exited), "status = 'expired'"),
        (session_for(finished), "status = 'expired'"),
    ] {
        fixture.change_binding(&format!(
            "UPDATE sessions SET {change} WHERE id = '{session}'"
        ));
    }
    let other_machine = "60000000-0000-0000-0000-000000000002";
    fixture.change_binding(&format!(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES
           ('{other_machine}', 'other-machine', '50000000-0000-0000-0000-000000000001')"
    ));
    for (run_id, change) in [
        (
            late,
            "termination_requested_at = to_timestamp(20), updated_at = to_timestamp(1),
             pending_terminal_reason = 'synthetic termination'"
                .to_owned(),
        ),
        (
            early,
            "termination_requested_at = to_timestamp(10), updated_at = to_timestamp(9)".to_owned(),
        ),
        (child_gone, "updated_at = to_timestamp(3)".to_owned()),
        (
            linked_gone,
            "updated_at = to_timestamp(2), child_session_id = NULL, tool_calls_count = NULL,
             turns_used = NULL"
                .to_owned(),
        ),
        (foreign, format!("machine_id = '{other_machine}'")),
    ] {
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET {change} WHERE id = '{run_id}'"
        ));
    }
    let all = candidates(&fixture, 100);
    let first = candidates(&fixture, 2);
    fixture.teardown();
    let expected = [
        TerminationCandidate {
            terminal_id: None,
            requested_at: stamped(10),
            ..interrupted(early, Some(TerminalAction::Cancel), None)
        },
        TerminationCandidate {
            terminal_id: None,
            requested_at: stamped(20),
            ..interrupted(late, Some(TerminalAction::Fail), Some(TERMINATE_REASON))
        },
        TerminationCandidate {
            child_session_id: None,
            counters: [0, 0],
            ..interrupted(linked_gone, None, None)
        },
        interrupted(child_gone, None, None),
    ];
    assert_eq!(all, expected);
    assert_eq!(first, expected[..2]);
}

const REMEDIATION: &str =
    "Commit or revert attributed dirty paths before treating this run as complete.";
const CLOSE_DETAILS: &str =
    "Task completion: task=#7; closed_at=2026-01-01T00:00:00+00:00; commit_sha=<none>";
const TASK: Uuid = Uuid::from_u128(901);

fn composed(run_id: Uuid, status: &str) -> ComposedResult {
    ComposedResult {
        status: status.to_owned(),
        run_id,
        dirty_paths: None,
        terminal_reason: None,
        incomplete_step: None,
        remediation: None,
        signoff_message: None,
        error: None,
    }
}

fn paths(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

/// What a waiter's side sees, in order, each with the run's committed status at that moment.
#[derive(Debug, PartialEq, Eq)]
enum TailStep {
    Release {
        task_id: Uuid,
        owner: Uuid,
        stored_status: Option<String>,
    },
    HandOff(Delivery),
}

/// Records the claim release and the hand-off of one run.
struct Tail {
    observer: Pool,
    run_id: Uuid,
    steps: Mutex<Vec<TailStep>>,
    release_fails: bool,
    admission_closed: bool,
}

impl Tail {
    async fn stored_status(&self) -> Option<String> {
        read_row(&self.observer, self.run_id)
            .await
            .and_then(|row| row["status"].as_str().map(str::to_owned))
    }

    fn push(&self, step: TailStep) {
        self.steps.lock().expect("tail recorder").push(step);
    }
}

impl ClaimRelease for Tail {
    fn release_claim(&self, task_id: Uuid, owner: Uuid) -> BoxFut<'_, Result<(), EffectFailure>> {
        Box::pin(async move {
            let stored_status = self.stored_status().await;
            self.push(TailStep::Release {
                task_id,
                owner,
                stored_status,
            });
            if self.release_fails {
                Err(host_failure())
            } else {
                Ok(())
            }
        })
    }
}

impl CompletionDelivery for Tail {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            let stored_status = self.stored_status().await;
            self.push(TailStep::HandOff(Delivery {
                handoff,
                stored_status,
            }));
            if self.admission_closed {
                Err(CompletionRefusal::AdmissionClosed)
            } else {
                Ok(())
            }
        })
    }
}

impl Fixture {
    /// Gives the run a task. Each call needs its own task id.
    fn seed_task(&self, run_id: Uuid, task_id: Uuid) {
        self.change_binding(&format!(
            "INSERT INTO tasks (id, project_id, title, seq_num) VALUES
               ('{task_id}', '10000000-0000-0000-0000-000000000001', 'Synthetic task', {})",
            task_id.as_u128()
        ));
        self.change_binding(&format!(
            "UPDATE agent_runs SET task_id = '{task_id}' WHERE id = '{run_id}'"
        ));
    }
}

fn structured(run_id: Uuid, exit: ExitFacts<'_>) -> StructuredEnd<'_> {
    StructuredEnd {
        run_id,
        exit,
        close_details: None,
        counters: [7, 3],
        sandbox_violations: None,
        held_terminals: &[],
    }
}

type StructuredOutcome = (Result<EndedRun, StopFailure>, Vec<TailStep>);

/// Ends the run on an armed pool. `refused` is whether the release fails and whether delivery
/// admission is closed.
fn end_structured(
    fixture: &Fixture,
    terminal: Option<&FakeTerminal>,
    request: &StructuredEnd<'_>,
    refused: [bool; 2],
) -> StructuredOutcome {
    runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-structured-end-candidate");
        let [release_fails, admission_closed] = refused;
        let tail = Tail {
            observer: fixture.pool("gobby-gdaemon-structured-end-observer"),
            run_id: request.run_id,
            steps: Mutex::new(Vec::new()),
            release_fails,
            admission_closed,
        };
        let outcome = end_structured_run(
            &pool,
            terminal.map(|terminal| terminal as &dyn RunTerminal),
            &tail,
            &tail,
            ignore_transitions(),
            request,
        )
        .await;
        (outcome, tail.steps.into_inner().expect("tail recorder"))
    })
}

fn released(run_id: Uuid, task_id: Uuid) -> TailStep {
    TailStep::Release {
        task_id,
        owner: session_for(run_id),
        stored_status: Some("success".to_owned()),
    }
}

/// The composed completion, handed off while the run holds `stored_status`.
fn handed_off(result: ComposedResult, message: String, stored_status: &str) -> TailStep {
    TailStep::HandOff(Delivery {
        handoff: CompletionHandoff::Composed {
            run_id: result.run_id,
            result: Some(result),
            message,
        },
        stored_status: Some(stored_status.to_owned()),
    })
}

fn clean_message(run_id: Uuid) -> String {
    format!("Agent {run_id} completed; dirty_paths=[]")
}

/// A clean exit's facts and the result its waiters get.
fn clean_exit(run_id: Uuid) -> (ExitFacts<'static>, ComposedResult) {
    let facts = ExitFacts {
        dirty_paths: Some(&[]),
        ..ExitFacts::default()
    };
    let result = ComposedResult {
        dirty_paths: Some(Vec::new()),
        ..composed(run_id, "success")
    };
    (facts, result)
}

const ENDED_HERE: EndedRun = EndedRun {
    status: RunStatus::Success,
    ended_here: true,
    effect: StopEffect::Killed,
};

/// `agent_exit_public_status` and `build_agent_exit_notification` in
/// `src/gobby/agents/run_completion.py:151-208`.
#[test]
fn exit_facts_compose_the_waiters_result() {
    let dirty = paths(&["src/a b.py", "docs/caf\u{e9}\"\u{1f600}\u{7f}.md"]);
    let dirty_json = r#"["src/a b.py","docs/caf\u00e9\"\ud83d\ude00\u007f.md"]"#;
    let exits = [
        (
            "a blocker outranks an early exit and dirty paths",
            ExitFacts {
                blocker_handed_off: true,
                early_exit_step: Some("review"),
                dirty_paths: Some(&dirty),
                signoff: Some("approved"),
            },
            ComposedResult {
                dirty_paths: Some(dirty.clone()),
                terminal_reason: Some("task_blocker".to_owned()),
                signoff_message: Some("approved".to_owned()),
                ..composed(RUN, "blocked")
            },
            format!("Agent {RUN} completed; dirty_paths={dirty_json}"),
        ),
        (
            "an early exit names its step",
            ExitFacts {
                early_exit_step: Some("review"),
                dirty_paths: Some(&dirty),
                ..ExitFacts::default()
            },
            ComposedResult {
                dirty_paths: Some(dirty.clone()),
                terminal_reason: Some("early_exit".to_owned()),
                incomplete_step: Some("review".to_owned()),
                ..composed(RUN, "incomplete")
            },
            format!("Agent {RUN} completed; dirty_paths={dirty_json}"),
        ),
        (
            "dirty paths alone ask for remediation",
            ExitFacts {
                early_exit_step: Some(""),
                dirty_paths: Some(&dirty),
                ..ExitFacts::default()
            },
            ComposedResult {
                dirty_paths: Some(dirty.clone()),
                remediation: Some(REMEDIATION.to_owned()),
                ..composed(RUN, "incomplete")
            },
            format!(
                "Agent {RUN} left attributed dirty paths; {REMEDIATION} dirty_paths={dirty_json}"
            ),
        ),
        (
            "a clean run",
            ExitFacts {
                dirty_paths: Some(&[]),
                signoff: Some(""),
                ..ExitFacts::default()
            },
            ComposedResult {
                dirty_paths: Some(Vec::new()),
                ..composed(RUN, "success")
            },
            clean_message(RUN),
        ),
        (
            "unread paths",
            ExitFacts::default(),
            composed(RUN, "success"),
            format!("Agent {RUN} completed; dirty_paths=null"),
        ),
    ];
    for (name, facts, result, message) in exits {
        assert_eq!(compose_exit(RUN, &facts), (result, message), "{name}");
    }
}

/// `_complete_self_terminated_run` in `src/gobby/mcp_proxy/tools/agents_termination.py:84-233`.
/// The two runs carry every field between them.
#[test]
fn structured_end_delivers_full_result() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let second = Uuid::from_u128(402);
    let signoff = Some("approved with notes");
    let early = ExitFacts {
        early_exit_step: Some("review"),
        dirty_paths: Some(&dirty),
        signoff,
        ..ExitFacts::default()
    };
    let unfinished = ExitFacts {
        early_exit_step: None,
        ..early
    };
    let mut actual = Vec::new();
    for (run_id, facts) in [(RUN, early), (second, unfinished)] {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        let terminal = FakeTerminal::live();
        let ended = end_structured(
            &fixture,
            Some(&terminal),
            &structured(run_id, facts),
            [false, false],
        );
        let states = [
            fixture.stored(TERMINAL_ROW, terminal_for(run_id))["state"].take(),
            fixture.stored(SESSION_ROW, session_for(run_id))["status"].take(),
        ];
        actual.push((ended, stored_run(&fixture, run_id), states));
    }
    fixture.teardown();
    let results = [
        (
            ComposedResult {
                dirty_paths: Some(dirty.clone()),
                terminal_reason: Some("early_exit".to_owned()),
                incomplete_step: Some("review".to_owned()),
                signoff_message: signoff.map(str::to_owned),
                ..composed(RUN, "incomplete")
            },
            format!("Agent {RUN} completed; dirty_paths=[\"src/left.py\"]"),
        ),
        (
            ComposedResult {
                dirty_paths: Some(dirty.clone()),
                remediation: Some(REMEDIATION.to_owned()),
                signoff_message: signoff.map(str::to_owned),
                ..composed(second, "incomplete")
            },
            format!(
                "Agent {second} left attributed dirty paths; {REMEDIATION} \
                 dirty_paths=[\"src/left.py\"]"
            ),
        ),
    ];
    for (((outcome, steps), run, states), (result, message)) in actual.into_iter().zip(results) {
        assert_done(&outcome, &ENDED_HERE);
        assert_eq!(steps, [handed_off(result, message, "success")]);
        assert_eq!(run["status"], json!("success"));
        assert_eq!(run["error"], Value::Null);
        assert_eq!(run["result"], json!(STORED_RESULT));
        assert_eq!(
            [&run["tool_calls_count"], &run["turns_used"]],
            [&json!(7), &json!(3)]
        );
        assert_eq!(states, [json!("exited"), json!("expired")]);
    }
}

/// `src/gobby/mcp_proxy/tools/agents_termination.py:123-133` stores the composed reason.
#[test]
fn a_structured_end_stores_the_composed_reason() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let exits = [
        (
            ExitFacts {
                blocker_handed_off: true,
                ..ExitFacts::default()
            },
            json!("task_blocker"),
        ),
        (
            ExitFacts {
                early_exit_step: Some("review"),
                ..ExitFacts::default()
            },
            json!("early_exit"),
        ),
        (
            ExitFacts {
                dirty_paths: Some(&dirty),
                ..ExitFacts::default()
            },
            Value::Null,
        ),
        (clean_exit(RUN).0, Value::Null),
    ];
    let mut actual = Vec::new();
    for (run_id, (facts, reason)) in (RUN.as_u128()..).map(Uuid::from_u128).zip(exits) {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET terminal_reason = 'early_exit' WHERE id = '{run_id}'"
        ));
        let (outcome, _) = end_structured(
            &fixture,
            Some(&FakeTerminal::live()),
            &structured(run_id, facts),
            [false, false],
        );
        actual.push((reason, outcome, stored_run(&fixture, run_id)));
    }
    fixture.teardown();
    for (reason, outcome, run) in actual {
        assert_done(&outcome, &ENDED_HERE);
        assert_eq!(run["terminal_reason"], reason);
    }
}

/// `src/gobby/agents/run_completion.py:391-417`: the commit, then the claim release, then the
/// hand-off. Refusing the hand-off undoes nothing.
#[test]
fn completion_follows_commit_even_when_parent_fails() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.seed_task(RUN, TASK);
    let (facts, result) = clean_exit(RUN);
    let (outcome, steps) = end_structured(
        &fixture,
        Some(&FakeTerminal::live()),
        &structured(RUN, facts),
        [false, true],
    );
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_done(&outcome, &ENDED_HERE);
    assert_eq!(
        steps,
        [
            released(RUN, TASK),
            handed_off(result, clean_message(RUN), "success"),
        ]
    );
    assert_eq!(run["status"], json!("success"));
}

/// Python delivers nothing when the release raises (`src/gobby/agents/run_completion.py:391-408`).
/// Here the waiters still hear of the ended run.
#[test]
fn a_failed_claim_release_still_hands_off() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.seed_task(RUN, TASK);
    let (facts, result) = clean_exit(RUN);
    let (outcome, steps) = end_structured(
        &fixture,
        Some(&FakeTerminal::live()),
        &structured(RUN, facts),
        [true, false],
    );
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_done(&outcome, &ENDED_HERE);
    assert_eq!(
        steps,
        [
            released(RUN, TASK),
            handed_off(result, clean_message(RUN), "success"),
        ]
    );
    assert_eq!(run["status"], json!("success"));
}

/// `src/gobby/agents/run_completion.py:391-398`.
#[test]
fn only_a_clean_success_with_a_task_and_a_session_releases_the_claim() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let clean = clean_exit(RUN).0;
    let unbind = "child_session_id = NULL";
    let cases = [
        ("clean", clean, None, true),
        (
            "blocked",
            ExitFacts {
                blocker_handed_off: true,
                ..clean
            },
            None,
            false,
        ),
        (
            "early exit",
            ExitFacts {
                early_exit_step: Some("review"),
                ..clean
            },
            None,
            false,
        ),
        (
            "dirty paths",
            ExitFacts {
                dirty_paths: Some(&dirty),
                ..clean
            },
            None,
            false,
        ),
        ("no task", clean, Some("task_id = NULL"), false),
        ("no child session", clean, Some(unbind), false),
    ];
    let mut actual = Vec::new();
    for (offset, (name, facts, change, releases)) in (0_u128..).zip(cases) {
        let run_id = Uuid::from_u128(RUN.as_u128() + offset);
        let task_id = Uuid::from_u128(TASK.as_u128() + offset);
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        fixture.seed_task(run_id, task_id);
        if let Some(change) = change {
            fixture.change_binding(&format!(
                "UPDATE agent_runs SET {change} WHERE id = '{run_id}'"
            ));
        }
        let (outcome, steps) = end_structured(
            &fixture,
            Some(&FakeTerminal::live()),
            &structured(run_id, facts),
            [false, false],
        );
        let expected = releases.then(|| released(run_id, task_id));
        actual.push((name, outcome, steps, expected));
    }
    fixture.teardown();
    for (name, outcome, mut steps, release) in actual {
        assert_done(&outcome, &ENDED_HERE);
        assert!(matches!(steps.pop(), Some(TailStep::HandOff(_))), "{name}");
        assert_eq!(steps, Vec::from_iter(release), "{name}");
    }
}

/// `src/gobby/agents/run_completion.py:378-398`: the stored ending decides the status, the error
/// and the claim, and every composed field stays. The host stop holds the run row, so the other
/// ending lands just before it.
#[test]
fn an_ending_stored_during_the_stop_is_still_handed_off() {
    let fixture = Fixture::new();
    let [second, third] = [402, 403].map(Uuid::from_u128);
    let rivals = [
        (RUN, RunStatus::Success, "success", "NULL, error = NULL"),
        (
            second,
            RunStatus::Success,
            "success",
            "'task_completed', error = NULL",
        ),
        (
            third,
            RunStatus::Timeout,
            "timeout",
            "NULL, error = 'rival synthetic error'",
        ),
    ];
    let mut actual = Vec::new();
    for (offset, (run_id, status, text, reason)) in (0_u128..).zip(rivals) {
        let task_id = Uuid::from_u128(TASK.as_u128() + offset);
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        fixture.seed_task(run_id, task_id);
        let terminal = FakeTerminal::live().meanwhile(
            &fixture,
            "present",
            format!(
                "UPDATE agent_runs SET status = '{text}', terminal_reason = {reason},
                     pending_terminal_action = NULL, pending_terminal_reason = NULL,
                     termination_requested_at = NULL, pid = NULL, completed_at = to_timestamp(42)
                 WHERE id = '{run_id}'"
            ),
        );
        let facts = ExitFacts {
            signoff: Some("approved"),
            ..clean_exit(run_id).0
        };
        let ended = end_structured(
            &fixture,
            Some(&terminal),
            &structured(run_id, facts),
            [false, false],
        );
        actual.push((status, ended, stored_run(&fixture, run_id)));
    }
    fixture.teardown();
    let signed = |run_id| ComposedResult {
        signoff_message: Some("approved".to_owned()),
        ..clean_exit(run_id).1
    };
    let failed = ComposedResult {
        status: "timeout".to_owned(),
        error: Some("rival synthetic error".to_owned()),
        ..signed(third)
    };
    let expected = [
        vec![
            released(RUN, TASK),
            handed_off(signed(RUN), clean_message(RUN), "success"),
        ],
        vec![handed_off(signed(second), clean_message(second), "success")],
        vec![handed_off(failed, clean_message(third), "timeout")],
    ];
    for ((status, (outcome, steps), run), expected) in actual.into_iter().zip(expected) {
        assert_done(
            &outcome,
            &EndedRun {
                status,
                ended_here: false,
                effect: StopEffect::Killed,
            },
        );
        assert_eq!(steps, expected);
        assert_eq!(run["completed_at"], json!("1970-01-01T00:00:42+00:00"));
    }
}

/// `src/gobby/agents/capture.py:269-282` refuses the intent of a run that has ended.
#[test]
fn a_run_that_has_ended_is_not_ended_again_through_its_terminal() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "error", None);
    fixture.seed_task(RUN, TASK);
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let (outcome, steps) = end_structured(
        &fixture,
        Some(&terminal),
        &structured(RUN, clean_exit(RUN).0),
        [false, false],
    );
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(
        matches!(
            outcome,
            Err(StopFailure::NotActive {
                status: RunStatus::Error
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(steps, []);
    assert!(terminal.effects().is_empty());
    assert_eq!(after, before);
}

/// `src/gobby/mcp_proxy/tools/agents_termination.py:198-212`: the same ending, release and
/// hand-off, with no intent and no capture. A run that has ended is handed off as stored.
#[test]
fn a_run_without_a_terminal_ends_and_is_handed_off() {
    let fixture = Fixture::new();
    let second = Uuid::from_u128(402);
    let mut actual = Vec::new();
    for (run_id, task_id, status) in [
        (RUN, TASK, "running"),
        (second, Uuid::from_u128(902), "error"),
    ] {
        fixture.seed_run(run_id, status, None);
        fixture.seed_task(run_id, task_id);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET result = NULL WHERE id = '{run_id}'"
        ));
        let request = StructuredEnd {
            close_details: Some(CLOSE_DETAILS),
            ..structured(run_id, clean_exit(run_id).0)
        };
        let ended = end_structured(&fixture, None, &request, [false, false]);
        actual.push((ended, stored_run(&fixture, run_id)));
    }
    fixture.teardown();
    let [
        ((outcome, steps), run),
        ((late_outcome, late_steps), late_run),
    ] = <[_; 2]>::try_from(actual).expect("two runs");
    assert_done(
        &outcome,
        &EndedRun {
            effect: StopEffect::AlreadyAbsent,
            ..ENDED_HERE
        },
    );
    assert_eq!(
        steps,
        [
            released(RUN, TASK),
            handed_off(clean_exit(RUN).1, clean_message(RUN), "success"),
        ]
    );
    assert_eq!(run["status"], json!("success"));
    assert_eq!(run["result"], json!(CLOSE_DETAILS));
    assert_eq!(run["capture_id"], Value::Null);
    assert_done(
        &late_outcome,
        &EndedRun {
            status: RunStatus::Error,
            ended_here: false,
            effect: StopEffect::AlreadyAbsent,
        },
    );
    let stored = ComposedResult {
        status: "error".to_owned(),
        error: Some("prior synthetic error".to_owned()),
        ..clean_exit(second).1
    };
    assert_eq!(
        late_steps,
        [handed_off(stored, clean_message(second), "error")]
    );
    assert_eq!(late_run["result"], Value::Null);
}

/// A missing run has nothing to hand off, with or without a terminal.
#[test]
fn a_missing_run_is_not_handed_off() {
    let fixture = Fixture::new();
    let request = structured(RUN, clean_exit(RUN).0);
    let terminal = FakeTerminal::live();
    let actual = [Some(&terminal), None]
        .map(|terminal| end_structured(&fixture, terminal, &request, [false, false]));
    fixture.teardown();
    for (outcome, steps) in actual {
        assert!(matches!(outcome, Err(StopFailure::NotFound)), "{outcome:?}");
        assert_eq!(steps, []);
    }
    assert!(terminal.effects().is_empty());
}

/// `closed_task_run_completion_result` in `src/gobby/agents/run_completion.py:221-264`.
#[test]
fn close_details_end_a_completed_runs_result_once() {
    let fixture = Fixture::new();
    let appended = format!("{STORED_RESULT}\n\n{CLOSE_DETAILS}");
    let cases = [
        (format!("{STORED_RESULT} \n\t\n"), appended.clone()),
        (format!("{appended}\n"), appended.clone()),
        (STORED_RESULT.to_owned(), appended.clone()),
        // Python's `rstrip` strips the information separators too.
        (format!("{STORED_RESULT}\x1c\x1d\x1e\x1f"), appended.clone()),
    ];
    let mut actual = Vec::new();
    for (run_id, (stored, expected)) in (RUN.as_u128()..).map(Uuid::from_u128).zip(cases) {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET result = '{stored}' WHERE id = '{run_id}'"
        ));
        let request = RunTermination {
            close_details: Some(CLOSE_DETAILS),
            ..termination(run_id, TerminalAction::Complete)
        };
        let outcome = terminate(&fixture, &FakeTerminal::live(), &request);
        actual.push((expected, outcome, stored_run(&fixture, run_id)));
    }
    fixture.teardown();
    for (expected, outcome, run) in actual {
        assert_done(&outcome, &ENDED_HERE);
        assert_eq!(run["result"], json!(expected));
    }
}

/// `src/gobby/agents/runner_queries.py:123-138` reads the result after the capture, so the
/// details follow the captured output.
#[test]
fn close_details_follow_the_output_captured_at_the_stop() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET result = NULL WHERE id = '{RUN}'"
    ));
    let request = RunTermination {
        close_details: Some(CLOSE_DETAILS),
        ..termination(RUN, TerminalAction::Complete)
    };
    let outcome = terminate(&fixture, &FakeTerminal::live(), &request);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_done(&outcome, &ENDED_HERE);
    let captured = slot(
        "TERMINAL",
        run["capture_id"].as_str().expect("capture id"),
        PLAIN_META,
        "synthetic output",
    );
    assert_eq!(
        run["result"],
        json!(format!("{captured}\n\n{CLOSE_DETAILS}"))
    );
}

/// Python adds the details only where it completes a run (`src/gobby/agents/agent_cleanup.py:279-284`
/// and `:544-551`).
#[test]
fn only_a_completed_run_gets_close_details() {
    let fixture = Fixture::new();
    let actions = [
        (TerminalAction::Fail, RunStatus::Error),
        (TerminalAction::Timeout, RunStatus::Timeout),
        (TerminalAction::Cancel, RunStatus::Cancelled),
    ];
    let mut actual = Vec::new();
    for (run_id, (action, status)) in (RUN.as_u128()..).map(Uuid::from_u128).zip(actions) {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        let request = RunTermination {
            close_details: Some(CLOSE_DETAILS),
            ..termination(run_id, action)
        };
        let outcome = terminate(&fixture, &FakeTerminal::live(), &request);
        actual.push((status, outcome, stored_run(&fixture, run_id)));
    }
    fixture.teardown();
    for (status, outcome, run) in actual {
        assert_done(
            &outcome,
            &EndedRun {
                status,
                ..ENDED_HERE
            },
        );
        assert_eq!(run["result"], result_with_slot(&run, "synthetic output"));
    }
}

/// `src/gobby/agents/lifecycle_reconciliation.py:133-138` completes through
/// `src/gobby/agents/agent_cleanup.py:279-284`.
#[test]
fn a_retried_completion_gets_close_details() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", Some("complete"));
    fixture.seed_terminal(RUN, "live");
    let candidate = interrupted(RUN, Some(TerminalAction::Complete), None);
    let (outcome, deliveries) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-retry-candidate");
        let recorder = Recorder::new(&fixture, RUN, false);
        let request = TerminationRetry {
            candidate: &candidate,
            counters: [1, 2],
            close_details: Some(CLOSE_DETAILS),
            sandbox_violations: None,
            held_terminals: &[],
        };
        let terminal = FakeTerminal::live();
        let outcome =
            retry_termination(&pool, &terminal, &recorder, ignore_transitions(), &request).await;
        (outcome, recorder.finish())
    });
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_done(&outcome, &Some(ENDED_HERE));
    assert_eq!(deliveries, [existing_delivery(RUN, "success", "completed")]);
    assert_eq!(
        run["result"],
        json!(format!("{STORED_RESULT}\n\n{CLOSE_DETAILS}"))
    );
}

/// Python ends only a pending or running run (`src/gobby/agents/runner_queries.py:127`) and
/// hands off only an ended one (`src/gobby/agents/run_completion.py:379`).
#[test]
fn a_queued_run_is_neither_ended_nor_handed_off() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "queued", None);
    fixture.seed_task(RUN, TASK);
    let before = stored_run(&fixture, RUN);
    let request = structured(RUN, clean_exit(RUN).0);
    let terminal = FakeTerminal::live();
    let actual = [Some(&terminal), None]
        .map(|terminal| end_structured(&fixture, terminal, &request, [false, false]));
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    for (outcome, steps) in actual {
        assert!(
            matches!(
                outcome,
                Err(StopFailure::NotActive {
                    status: RunStatus::Queued
                })
            ),
            "{outcome:?}"
        );
        assert_eq!(steps, []);
    }
    assert!(terminal.effects().is_empty());
    assert_eq!(after, before);
}

/// The rival does not wait for a lock, so a row still locked during an effect fails its write.
/// The host stop holds the run row and no session.
#[test]
fn serial_worker_entered_after_agent_and_session_locks_release() {
    for (effect, run_lock) in [("capture", "FOR UPDATE NOWAIT"), ("stop", "")] {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.seed_terminal(RUN, "live");
        let terminal = FakeTerminal::live().meanwhile(
            &fixture,
            effect,
            format!(
                "WITH run AS (
                     SELECT child_session_id FROM agent_runs WHERE id = '{RUN}' {run_lock}
                 ), child AS (
                     SELECT id FROM sessions WHERE id = (SELECT child_session_id FROM run)
                     FOR UPDATE NOWAIT
                 )
                 UPDATE sessions SET summary_markdown = '{effect}' FROM child WHERE sessions.id = child.id"
            ),
        );
        let outcome = terminate(&fixture, &terminal, &termination(RUN, TerminalAction::Fail));
        let session = fixture.stored(SESSION_ROW, session_for(RUN));
        fixture.teardown();
        assert_done(
            &outcome,
            &EndedRun {
                status: RunStatus::Error,
                ended_here: true,
                effect: StopEffect::Killed,
            },
        );
        assert_eq!(terminal.effects(), ["capture", "stop"], "{effect}");
        assert_eq!(session["summary_markdown"], json!(effect));
    }
}

fn run_outcomes(fixture: &Fixture, run_ids: &[Uuid]) -> Vec<DurableCompletion> {
    runtime().block_on(async {
        let pool = fixture.pool("gobby-gdaemon-run-outcome");
        let mut outcomes = Vec::new();
        for run_id in run_ids {
            outcomes.push(
                get_run_outcome(&pool, *run_id)
                    .await
                    .expect("read the run's outcome"),
            );
        }
        outcomes
    })
}

/// Python's waiters get `notify_result` (`src/gobby/agents/run_completion.py:184-199`). The row
/// keeps it, because the dirty paths are stored nowhere else.
#[test]
fn a_structured_ending_stores_its_waiters_result() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let [second, third, fourth] = [402, 403, 404].map(Uuid::from_u128);
    let cases = [
        (
            RUN,
            ExitFacts {
                dirty_paths: Some(&dirty),
                signoff: Some("approved with notes"),
                ..ExitFacts::default()
            },
            "NULL",
            json!({"completion": {
                "status": "incomplete",
                "run_id": RUN.to_string(),
                "dirty_paths": ["src/left.py"],
                "remediation": REMEDIATION,
                "signoff_message": "approved with notes",
            }}),
        ),
        (
            second,
            ExitFacts {
                early_exit_step: Some("review"),
                dirty_paths: Some(&dirty),
                ..ExitFacts::default()
            },
            "'null'",
            json!({"completion": {
                "status": "incomplete",
                "run_id": second.to_string(),
                "dirty_paths": ["src/left.py"],
                "terminal_reason": "early_exit",
                "incomplete_step": "review",
            }}),
        ),
        (
            third,
            ExitFacts {
                blocker_handed_off: true,
                ..ExitFacts::default()
            },
            r#"'{"synthetic": true}'"#,
            json!({"synthetic": true, "completion": {
                "status": "blocked",
                "run_id": third.to_string(),
                "dirty_paths": null,
                "terminal_reason": "task_blocker",
            }}),
        ),
        (
            fourth,
            clean_exit(fourth).0,
            r#"'{"sandbox": {}}'"#,
            json!({
                "sandbox": {"violation_count": 0, "violation_count_truncated": false},
                "completion": {
                    "status": "success",
                    "run_id": fourth.to_string(),
                    "dirty_paths": [],
                },
            }),
        ),
    ];
    let mut actual = Vec::new();
    for (run_id, facts, metadata, expected) in cases {
        fixture.seed_run(run_id, "running", None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET resume_metadata_json = {metadata} WHERE id = '{run_id}'"
        ));
        let (outcome, _) =
            end_structured(&fixture, None, &structured(run_id, facts), [false, false]);
        actual.push((outcome, stored_run(&fixture, run_id), expected));
    }
    fixture.teardown();
    for (outcome, run, expected) in actual {
        assert_done(
            &outcome,
            &EndedRun {
                effect: StopEffect::AlreadyAbsent,
                ..ENDED_HERE
            },
        );
        assert_eq!(run["resume_metadata_json"], expected);
    }
}

/// A wait that reads the row must not take unfinished work for a success.
#[test]
fn a_wait_gets_the_result_its_runs_ending_stored() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    fixture.seed_run(RUN, "running", None);
    let facts = ExitFacts {
        dirty_paths: Some(&dirty),
        ..ExitFacts::default()
    };
    let (outcome, _) = end_structured(&fixture, None, &structured(RUN, facts), [false, false]);
    let wait = || {
        runtime().block_on(async {
            let pool = fixture.pool("gobby-gdaemon-run-outcome-wait");
            CompletionWaiter::default()
                .wait(RUN, Some(Duration::from_secs(4)), &RunOutcomes(&pool))
                .await
        })
    };
    let ended = wait();
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET status = 'timeout', error = 'later synthetic error'
         WHERE id = '{RUN}'"
    ));
    let replaced = wait();
    fixture.teardown();
    assert_done(
        &outcome,
        &EndedRun {
            effect: StopEffect::AlreadyAbsent,
            ..ENDED_HERE
        },
    );
    let mut expected = json!({
        "status": "incomplete",
        "run_id": RUN.to_string(),
        "dirty_paths": ["src/left.py"],
        "remediation": REMEDIATION,
    });
    assert_eq!(ended, Ok(expected.clone()));
    expected["status"] = json!("timeout");
    expected["error"] = json!("later synthetic error");
    assert_eq!(replaced, Ok(expected));
}

/// Python merges its own keys into the same column after a run ends
/// (`src/gobby/storage/agents/_runtime.py:98-106`).
#[test]
fn a_later_metadata_merge_keeps_the_stored_result() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let (outcome, _) = end_structured(
        &fixture,
        None,
        &structured(RUN, clean_exit(RUN).0),
        [false, false],
    );
    fixture.change_binding(&format!(
        "UPDATE agent_runs
         SET resume_metadata_json =
                 COALESCE(resume_metadata_json, '{{}}'::jsonb) || '{{\"synthetic\": 1}}'::jsonb
         WHERE id = '{RUN}'"
    ));
    let run = stored_run(&fixture, RUN);
    let outcomes = run_outcomes(&fixture, &[RUN]);
    fixture.teardown();
    assert_done(
        &outcome,
        &EndedRun {
            effect: StopEffect::AlreadyAbsent,
            ..ENDED_HERE
        },
    );
    let result = json!({
        "status": "success",
        "run_id": RUN.to_string(),
        "dirty_paths": [],
    });
    assert_eq!(
        run["resume_metadata_json"],
        json!({"synthetic": 1, "completion": result})
    );
    assert_eq!(outcomes, [DurableCompletion::Settled(result)]);
}

/// A run that ended another way has no stored result, so its row answers: Python maps the reason
/// in `agent_exit_public_status` (`src/gobby/agents/run_completion.py:156-171`).
#[test]
fn a_run_without_a_stored_result_answers_from_its_row() {
    let fixture = Fixture::new();
    let copied = format!(r#"{{"completion": {{"status": "blocked", "run_id": "{PARENT}"}}}}"#);
    let requested = r#"{"daemon_stop_orphan_reap_requested_at": "2026-01-01"}"#;
    let cases = [
        ("queued", "", "", None),
        ("pending", "", "", None),
        ("running", "", "", None),
        ("cancelled", "daemon_stop", "", None),
        ("cancelled", "daemon_stop", requested, Some("cancelled")),
        ("cancelled", "", "", Some("cancelled")),
        ("error", "", "", Some("error")),
        ("timeout", "", "", Some("timeout")),
        ("success", "", "", Some("success")),
        ("success", "task_blocker", "", Some("blocked")),
        ("success", "early_exit", "", Some("incomplete")),
        ("success", "task_completed", "", Some("success")),
        // A resumed run starts with a copy of the original's metadata.
        ("success", "", &copied, Some("success")),
    ];
    let mut run_ids = Vec::new();
    for (id, (status, reason, metadata, _)) in (RUN.as_u128()..).zip(cases) {
        let run_id = Uuid::from_u128(id);
        fixture.seed_run(run_id, status, None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET terminal_reason = NULLIF('{reason}', ''),
                 resume_metadata_json = NULLIF('{metadata}', '')::jsonb
             WHERE id = '{run_id}'"
        ));
        run_ids.push(run_id);
    }
    let missing = Uuid::from_u128(999);
    run_ids.push(missing);
    let mut outcomes = run_outcomes(&fixture, &run_ids);
    fixture.teardown();
    assert_eq!(outcomes.pop(), Some(DurableCompletion::Missing));
    for ((outcome, run_id), (status, reason, metadata, answer)) in
        outcomes.into_iter().zip(run_ids).zip(cases)
    {
        let expected = answer.map_or(DurableCompletion::Pending, |answer| {
            let mut result = json!({"status": answer, "run_id": run_id.to_string()});
            if status != "success" {
                result["error"] = json!("prior synthetic error");
            }
            DurableCompletion::Settled(result)
        });
        assert_eq!(outcome, expected, "{status} {reason} {metadata}");
    }
}

#[test]
fn a_structured_ending_replaces_metadata_python_cannot_read() {
    let result = json!({
        "status": "success",
        "run_id": RUN.to_string(),
        "dirty_paths": [],
    });
    for (stored, kept) in [
        ("'[1]'", json!({})),
        ("'7'", json!({})),
        ("to_jsonb('{\"kept\": 1}'::text)", json!({"kept": 1})),
        ("to_jsonb('{\"lost\": \"\\u0000\"}'::text)", json!({})),
    ] {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET resume_metadata_json = {stored}::jsonb WHERE id = '{RUN}'"
        ));
        let (outcome, _) = end_structured(
            &fixture,
            None,
            &structured(RUN, clean_exit(RUN).0),
            [false, false],
        );
        let run = stored_run(&fixture, RUN);
        let outcomes = run_outcomes(&fixture, &[RUN]);
        fixture.teardown();
        assert_done(
            &outcome,
            &EndedRun {
                effect: StopEffect::AlreadyAbsent,
                ..ENDED_HERE
            },
        );
        let mut expected = kept;
        expected["completion"] = result.clone();
        assert_eq!(run["resume_metadata_json"], expected, "{stored}");
        assert_eq!(
            outcomes,
            [DurableCompletion::Settled(result.clone())],
            "{stored}"
        );
    }
}
