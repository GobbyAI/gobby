//! Stopping and killing an admitted run, as `stop_agent_run` and `terminate_agent_run` in
//! `src/gobby/mcp_proxy/tools/agent_cancellation.py` do for a managed terminal.

use chrono::{TimeDelta, Utc};
use gobby_agents::messaging::admission::{DefinitionFacts, DefinitionSource};
use gobby_agents::node_cancel::Reach;
use gobby_agents::run_process::Processes;
use gobby_agents::runs::store::HubRuns;
use gobby_agents::runs::{AgentRunRow, RunRowRead};
use gobby_agents::termination_authority::{STOP_ANY_SEAT, not_owned_refusal};
use gobby_agents::termination_execution::{
    Executed, Execution, KillMode, Refusal, Stopped, kill_run, stop_run,
};
use gobby_agents::termination_requests::{AdmittedKill, KillSignal, KillStatus};
use gobby_agents::watchdog_recovery::provider::{ProviderAction, ProviderObservation, Seat};
use gobby_agents::watchdog_recovery::{Action, CompletedTurnRecovery, NativeRecovery, Observation};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::tail_cursor::read_watchdog;
use gobby_sessions::transcripts::paths::TranscriptFolders;

use super::*;

#[path = "process_stops.rs"]
mod process_stops;
#[path = "stops.rs"]
mod stops;
#[path = "watchdog_writes.rs"]
mod watchdog_writes;

use process_stops::NO_PROCESSES;
pub(super) use process_stops::Untouched;

const MACHINE: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0001);
const SEAT: Uuid = Uuid::from_u128(302);
const ROLE: &str = "synthetic-seat";
const STORE_DOWN: &str = "definition store is down";
const SELF_REPORTED: &str = "Agent self-reported error";
const ATTEMPT: i32 = 3;

/// What the store answers for every role.
#[derive(Clone, Copy)]
enum Definitions {
    Plain,
    StopsAnySeat,
    Down,
}

impl DefinitionSource for Definitions {
    fn enabled<'a>(
        &'a self,
        _role: &'a str,
        _project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async move {
            let capabilities = match self {
                Self::Plain => Vec::new(),
                Self::StopsAnySeat => vec![STOP_ANY_SEAT.to_owned()],
                Self::Down => {
                    return Err(DomainError::new(DomainErrorClass::Internal, STORE_DOWN));
                }
            };
            Ok(Some(DefinitionFacts {
                capabilities,
                message_sender_capabilities: Vec::new(),
            }))
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Tool {
    Stop,
    Kill(KillStatus),
    /// `kill_agent` with `debug=true`.
    Debug,
    /// `kill_agent` with this signal.
    Signal(KillSignal),
}

const CANCEL: Tool = Tool::Kill(KillStatus::Cancelled);
const FAIL: Tool = Tool::Kill(KillStatus::Error);

/// A call by the spawner, on the run's own machine, through an open delivery.
struct Call<'a> {
    terminal: &'a FakeTerminal,
    tool: Tool,
    reach: Option<Reach<'a>>,
    /// By default a table that fails the test when it is touched.
    processes: Processes<'a>,
    caller: Option<Uuid>,
    definitions: Definitions,
    machine_id: Uuid,
    admission_closed: bool,
    /// Whether a kill also ends the run.
    stop: bool,
}

impl<'a> Call<'a> {
    fn new(terminal: &'a FakeTerminal, tool: Tool) -> Self {
        Self {
            terminal,
            tool,
            reach: None,
            processes: NO_PROCESSES,
            caller: Some(PARENT),
            definitions: Definitions::Plain,
            machine_id: MACHINE,
            admission_closed: false,
            stop: true,
        }
    }

    /// Runs the tool on `run`, the row its request was admitted with.
    fn on(&self, fixture: &Fixture, run: &AgentRunRow) -> (Executed, Vec<Delivery>) {
        let (stopped, deliveries) = self.stopped(fixture, run);
        let outcome = stopped.map(|answer| answer.map(|stopped| stopped.ended));
        (outcome, deliveries)
    }

    /// As [`Self::on`], with what became of the run's process.
    fn stopped(&self, fixture: &Fixture, run: &AgentRunRow) -> (Stopped, Vec<Delivery>) {
        let pool = fixture.armed_pool("gobby-gdaemon-execution-candidate");
        let recorder = Recorder::new(fixture, run.id, self.admission_closed);
        let sessions = ignore_transitions();
        let execution = Execution {
            pool: &pool,
            definitions: &self.definitions,
            terminal: self.terminal,
            delivery: &recorder,
            sessions: &sessions,
            machine_id: self.machine_id,
            held_terminals: &[],
        };
        let (signal, status, debug) = match self.tool {
            Tool::Stop | Tool::Debug => (KillSignal::Term, KillStatus::Cancelled, true),
            Tool::Kill(status) => (KillSignal::Term, status, false),
            Tool::Signal(signal) => (signal, KillStatus::Cancelled, false),
        };
        let kill = AdmittedKill {
            run: run.clone(),
            signal,
            status,
        };
        let outcome = runtime().block_on(async {
            if matches!(self.tool, Tool::Stop) {
                stop_run(execution, self.reach, self.processes, self.caller, run).await
            } else {
                let (reach, processes) = (self.reach, self.processes);
                let mode = KillMode {
                    debug,
                    stop: self.stop,
                };
                kill_run(execution, reach, processes, self.caller, &kill, mode).await
            }
        });
        (outcome, recorder.finish())
    }
}

/// The run row as the request checks read it.
fn admitted(fixture: &Fixture, run_id: Uuid) -> AgentRunRow {
    let pool = fixture.pool("gobby-gdaemon-execution-observer");
    runtime()
        .block_on(pool.read_snapshot(async |tx| HubRuns.run_row(tx, run_id).await))
        .expect("read the admitted run")
        .expect("the admitted run")
}

/// A run with a terminal in `state`.
fn seeded(status: &str, state: &str) -> (Fixture, AgentRunRow) {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, status, None);
    fixture.seed_terminal(RUN, state);
    let run = admitted(&fixture, RUN);
    (fixture, run)
}

/// A spawned seat outside the run's spawner chain.
fn seed_seat(fixture: &Fixture) {
    fixture.change_binding(&format!(
        "INSERT INTO sessions
           (id, external_id, machine_id, source, project_id, seq_num, status, agent_depth)
         VALUES ('{SEAT}', 'execution-seat', '{MACHINE}', 'codex',
                 '10000000-0000-0000-0000-000000000001', 2, 'active', 1)"
    ));
    fixture.change_binding(&format!(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ('{SEAT}', '{{\"_agent_type\": \"{ROLE}\"}}')"
    ));
}

fn update_run(assignment: &str) -> String {
    format!("UPDATE agent_runs SET {assignment} WHERE id = '{RUN}'")
}

fn ended(status: RunStatus, effect: StopEffect) -> EndedRun {
    EndedRun {
        status,
        ended_here: true,
        effect,
    }
}

fn existing(status: &str, message: Option<&str>) -> Vec<Delivery> {
    vec![Delivery {
        handoff: CompletionHandoff::Existing {
            run_id: RUN,
            message: message.map(str::to_owned),
        },
        stored_status: Some(status.into()),
    }]
}

#[track_caller]
fn assert_ended(outcome: &Executed, expected: EndedRun) {
    assert!(
        matches!(outcome, Ok(Ok(ended)) if *ended == expected),
        "{outcome:?}"
    );
}

/// The call is refused, and neither the host, the run nor its waiters saw it.
#[track_caller]
fn refusal_without_effects(fixture: &Fixture, call: &Call<'_>, run: &AgentRunRow) -> Refusal {
    let before = stored_run(fixture, RUN);
    let (outcome, deliveries) = call.on(fixture, run);
    let Ok(Err(refusal)) = outcome else {
        panic!("{:?}: {outcome:?}", call.tool);
    };
    assert_eq!(call.terminal.effects(), Vec::<&str>::new());
    assert_eq!(stored_run(fixture, RUN), before);
    assert_eq!(deliveries, []);
    refusal
}

/// The host stops nothing, the run stays as it was, and no waiter wakes.
#[track_caller]
fn attempt_without_effects(
    fixture: &Fixture,
    terminal: &FakeTerminal,
    tool: Tool,
    run: &AgentRunRow,
) -> Executed {
    let before = stored_run(fixture, RUN);
    let (outcome, deliveries) = Call::new(terminal, tool).on(fixture, run);
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert_eq!(stored_run(fixture, RUN), before);
    assert_eq!(deliveries, []);
    outcome
}

#[test]
fn a_stop_or_kill_cancels_the_run_once_and_delivers_it() {
    for status in ["pending", "running"] {
        for tool in [Tool::Stop, CANCEL] {
            let (fixture, run) = seeded(status, "live");
            let terminal = FakeTerminal::live();
            let (outcome, deliveries) = Call::new(&terminal, tool).on(&fixture, &run);
            assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
            assert_eq!(terminal.effects(), ["capture", "stop"]);
            let row = stored_run(&fixture, RUN);
            assert_eq!(row["status"], "cancelled");
            assert_eq!(row["terminal_reason"], "user_cancelled");
            assert_eq!(row["result"], result_with_slot(&row, "synthetic output"));
            assert_eq!(row["tool_calls_count"], 1);
            assert_eq!(row["turns_used"], 2);
            assert_eq!(deliveries, existing("cancelled", None), "{tool:?}");
            fixture.teardown();
        }
    }
}

#[test]
fn a_kill_reported_as_an_error_fails_the_run_with_its_output() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = Call::new(&terminal, FAIL).on(&fixture, &run);
    assert_ended(&outcome, ended(RunStatus::Error, StopEffect::Killed));
    let row = stored_run(&fixture, RUN);
    assert_eq!(row["status"], "error");
    let error = row["error"].as_str().unwrap_or_default();
    assert!(
        error.starts_with(SELF_REPORTED) && error.contains("synthetic output"),
        "{error}"
    );
    assert_eq!(row["tool_calls_count"], 1);
    assert_eq!(row["turns_used"], 2);
    let message = format!("Agent {RUN} failed");
    assert_eq!(deliveries, existing("error", Some(&message)));
    fixture.teardown();
}

#[test]
fn every_host_call_is_bound_to_the_locked_attempt() {
    let (fixture, run) = seeded("running", "live");
    fixture.change_binding(&format!(
        "UPDATE terminals SET attempt_generation = {ATTEMPT} WHERE id = '{}'",
        terminal_for(RUN)
    ));
    let terminal = FakeTerminal::holding(ATTEMPT, None);
    let (outcome, _) = Call::new(&terminal, Tool::Stop).on(&fixture, &run);
    assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
    let bound = Some(TerminalIncarnation {
        terminal_id: terminal_for(RUN),
        attempt_generation: ATTEMPT,
        host_epoch: Some("synthetic-epoch".into()),
    });
    let calls = terminal.calls();
    assert!(calls.iter().all(|call| call.1 == bound), "{calls:?}");
    fixture.teardown();
}

#[test]
fn a_run_whose_terminal_exited_ends_without_a_host_call() {
    let (fixture, run) = seeded("running", "exited");
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = Call::new(&terminal, Tool::Stop).on(&fixture, &run);
    assert_ended(
        &outcome,
        ended(RunStatus::Cancelled, StopEffect::AlreadyAbsent),
    );
    assert_eq!(terminal.calls(), []);
    let row = stored_run(&fixture, RUN);
    assert_eq!(row["status"], "cancelled");
    assert_eq!(row["result"], STORED_RESULT);
    assert_eq!(deliveries, existing("cancelled", None));
    fixture.teardown();
}

#[test]
fn a_terminal_the_host_already_lost_still_ends_the_run() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    terminal.leave();
    let (outcome, deliveries) = Call::new(&terminal, CANCEL).on(&fixture, &run);
    assert_ended(
        &outcome,
        ended(RunStatus::Cancelled, StopEffect::AlreadyAbsent),
    );
    assert_eq!(terminal.effects(), ["capture"]);
    assert_eq!(deliveries, existing("cancelled", None));
    fixture.teardown();
}

#[test]
fn a_kill_of_a_finished_run_answers_and_delivers_its_stored_ending() {
    let (fixture, run) = seeded("success", "exited");
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = Call::new(&terminal, CANCEL).on(&fixture, &run);
    assert_ended(
        &outcome,
        EndedRun {
            status: RunStatus::Success,
            ended_here: false,
            effect: StopEffect::AlreadyAbsent,
        },
    );
    assert_eq!(terminal.calls(), []);
    assert_eq!(stored_run(&fixture, RUN), before);
    assert_eq!(deliveries, existing("success", None));
    fixture.teardown();
}

#[test]
fn a_run_that_changed_since_it_was_admitted_is_not_stopped() {
    for change in [
        "terminal_id = NULL",
        "started_at = to_timestamp(99)",
        "child_session_id = NULL",
    ] {
        for tool in [Tool::Stop, FAIL] {
            let (fixture, run) = seeded("running", "live");
            fixture.change_binding(&update_run(change));
            let outcome = attempt_without_effects(&fixture, &FakeTerminal::live(), tool, &run);
            assert!(
                matches!(outcome, Err(StopFailure::CaptureConflict)),
                "{outcome:?}"
            );
            fixture.teardown();
        }
    }
}

#[test]
fn a_terminal_that_is_not_bound_to_the_run_is_not_stopped() {
    let (fixture, run) = seeded("running", "live");
    fixture.change_binding(&format!(
        "UPDATE terminals SET agent_run_id = NULL WHERE id = '{}'",
        terminal_for(RUN)
    ));
    let outcome = attempt_without_effects(&fixture, &FakeTerminal::live(), Tool::Stop, &run);
    assert!(
        matches!(outcome, Err(StopFailure::CaptureConflict)),
        "{outcome:?}"
    );
    fixture.teardown();
}

#[test]
fn a_run_that_changes_during_the_capture_is_not_stopped() {
    for change in [
        "started_at = to_timestamp(99)",
        "child_session_id = NULL",
        "termination_requested_at = to_timestamp(99)",
    ] {
        let (fixture, run) = seeded("running", "live");
        let terminal = FakeTerminal::live().meanwhile(&fixture, "capture", update_run(change));
        let (outcome, deliveries) = Call::new(&terminal, Tool::Stop).on(&fixture, &run);
        assert!(
            matches!(outcome, Err(StopFailure::CaptureConflict)),
            "{change}: {outcome:?}"
        );
        assert_eq!(terminal.effects(), ["capture"], "{change}");
        assert_eq!(stored_run(&fixture, RUN)["status"], "running", "{change}");
        assert_eq!(deliveries, [], "{change}");
        fixture.teardown();
    }
}

fn finish_from_watchdog(
    fixture: &Fixture,
    run: &AgentRunRow,
    terminal: &FakeTerminal,
    parked: bool,
    still_eligible: impl AsyncFnMut() -> bool,
) -> (Option<Action>, Vec<Delivery>) {
    let pool = fixture.armed_pool("gobby-gdaemon-watchdog-capture-fence");
    let recorder = Recorder::new(fixture, run.id, false);
    let sessions = ignore_transitions();
    let pulse = ActivityPulse::default();
    fixture.change_binding(&format!(
        "UPDATE sessions SET updated_at = to_timestamp(1) WHERE id = '{}'",
        session_for(run.id)
    ));
    let watchdog = NativeRecovery {
        execution: Execution {
            pool: &pool,
            definitions: &Definitions::Plain,
            terminal,
            delivery: &recorder,
            sessions: &sessions,
            machine_id: MACHINE,
            held_terminals: &[],
        },
        pulse: &pulse,
        run,
    };
    let now = Utc::now();
    let observation = Observation {
        status: run.status,
        parked,
        focused: false,
        live_turn: false,
        composer: None,
        remote: false,
        interactive_without_idle_ttl: false,
        transcript: "fixture.jsonl",
        completion_line: 10,
        completed_at: now - TimeDelta::minutes(10),
        workflow_fingerprint: Some("fixture-step"),
        work_finished: true,
        task_or_workflow_bound: true,
        requires_gobby_mcp: false,
        gobby_startup_failed: false,
        successful_mcp_call: None,
        now,
        awake_elapsed: Duration::from_secs(600),
        idle_timeout: Duration::from_secs(120),
        max_reprompt_attempts: 1,
    };
    let mut recovery = CompletedTurnRecovery::default();
    let outcome = runtime().block_on(watchdog.recover(
        &mut recovery,
        observation,
        still_eligible,
        async || panic!("finished work must never reprompt"),
    ));
    (outcome, recorder.finish())
}

#[test]
fn watchdog_withdraws_its_unissued_stop_if_eligibility_changes_during_capture() {
    let (fixture, run) = seeded("running", "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET result = NULL WHERE id = '{}'",
        run.id
    ));
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) =
        finish_from_watchdog(&fixture, &run, &terminal, false, async || {
            !terminal.effects().contains(&"capture")
        });
    assert_eq!(outcome, None, "the capture made the stop ineligible");
    assert_eq!(terminal.effects(), ["capture"]);
    assert!(deliveries.is_empty());
    let row = stored_run(&fixture, run.id);
    assert_eq!(row["status"], "running");
    assert_eq!(row["pending_terminal_action"], Value::Null);
    assert_eq!(row["pending_terminal_reason"], Value::Null);
    assert_eq!(row["termination_requested_at"], Value::Null);
    let later_candidates = runtime()
        .block_on(termination_candidates(
            &fixture.pool("gobby-gdaemon-watchdog-following-reconciliation"),
            MACHINE,
            10,
        ))
        .expect("read the next reconciliation batch");
    assert!(
        later_candidates.is_empty(),
        "refusal must leave no deferred stop"
    );

    let (outcome, deliveries) =
        finish_from_watchdog(&fixture, &run, &terminal, false, async || true);
    assert_eq!(
        outcome,
        Some(Action::Complete),
        "a fresh eligible attempt can complete"
    );
    assert_eq!(stored_run(&fixture, run.id)["status"], "success");
    assert_eq!(deliveries, existing("success", None));
    fixture.teardown();
}

#[test]
fn watchdog_owns_its_intent_through_the_dispatch_deadline_then_withdraws_it() {
    let (fixture, run) = seeded("running", "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET result = NULL WHERE id = '{}'",
        run.id
    ));
    let terminal = FakeTerminal::live();
    let reconciliation = fixture.armed_pool("gobby-gdaemon-watchdog-rival");
    let recorder = Recorder::new(&fixture, run.id, false);
    let sessions = ignore_transitions();
    let mut after_capture = 0;
    let (outcome, deliveries) =
        finish_from_watchdog(&fixture, &run, &terminal, false, async || {
            if terminal.effects().contains(&"capture") {
                after_capture += 1;
                if after_capture == 1 {
                    let candidates = termination_candidates(&reconciliation, MACHINE, 10)
                        .await
                        .expect("read the recorded watchdog intent");
                    assert_eq!(candidates.len(), 1);
                    assert_eq!(candidates[0].run_id, run.id);
                    let retry = TerminationRetry {
                        candidate: &candidates[0],
                        counters: candidates[0].counters,
                        close_details: None,
                        sandbox_violations: None,
                        held_terminals: &[],
                    };
                    assert!(
                        retry_termination(
                            &reconciliation,
                            &terminal,
                            &recorder,
                            sessions.clone(),
                            &retry,
                        )
                        .await
                        .expect("reconciliation must defer to the watchdog")
                        .is_none()
                    );
                } else {
                    // The 750 ms dispatch window expires during the last eligibility check.
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_millis(900)).await;
                    tokio::time::resume();
                }
            }
            true
        });
    assert_eq!(after_capture, 2, "reach the guard inside the stop fence");
    assert_eq!(outcome, None);
    assert_eq!(terminal.effects(), ["capture"]);
    assert!(deliveries.is_empty());
    assert!(recorder.finish().is_empty());
    let row = stored_run(&fixture, run.id);
    assert_eq!(row["status"], "running");
    assert_eq!(row["pending_terminal_action"], Value::Null);
    assert_eq!(row["pending_terminal_reason"], Value::Null);
    assert_eq!(row["termination_requested_at"], Value::Null);
    assert!(
        runtime()
            .block_on(termination_candidates(&reconciliation, MACHINE, 10))
            .expect("read the next reconciliation batch")
            .is_empty()
    );
    fixture.teardown();
}

#[test]
fn watchdog_leaves_an_existing_operator_stop_for_reconciliation() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let pool = fixture.armed_pool("gobby-gdaemon-watchdog-existing-operator-stop");
    let (recorded, [_, before]) = record(&fixture, &pool, &cancel_intent(run.id));
    assert!(matches!(recorded, Ok(IntentOutcome::Recorded(_))));
    let before = before.expect("run with an operator intent");

    let (outcome, deliveries) =
        finish_from_watchdog(&fixture, &run, &terminal, false, async || true);
    assert_eq!(outcome, None);
    assert!(deliveries.is_empty());
    assert!(terminal.effects().is_empty());
    assert_eq!(stored_run(&fixture, run.id), before);
    let later_candidates = runtime()
        .block_on(termination_candidates(&pool, MACHINE, 10))
        .expect("read the next reconciliation batch");
    assert_eq!(later_candidates.len(), 1);
    let (ended, _) = retry(&fixture, &terminal, &later_candidates[0], [1, 2], false);
    assert_eq!(ended.unwrap().unwrap().status, RunStatus::Cancelled);
    assert_eq!(stored_run(&fixture, run.id)["status"], "cancelled");
    fixture.teardown();
}

#[test]
fn watchdog_completes_idle_work_without_a_terminal_and_refuses_parked_or_ended_runs() {
    for (status, parked, expected) in [
        ("running", false, Some(Action::Complete)),
        ("running", true, None),
        ("success", false, None),
    ] {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, status, None);
        let run = admitted(&fixture, RUN);
        let terminal = FakeTerminal::live();

        let (outcome, deliveries) =
            finish_from_watchdog(&fixture, &run, &terminal, parked, async || true);
        assert_eq!(outcome, expected, "status={status}, parked={parked}");
        assert!(terminal.effects().is_empty());
        if expected.is_some() {
            assert_eq!(stored_run(&fixture, run.id)["status"], "success");
            assert_eq!(deliveries, existing("success", None));
        } else {
            assert_eq!(stored_run(&fixture, run.id)["status"], status);
            assert!(deliveries.is_empty());
        }
        fixture.teardown();
    }
}

#[test]
fn watchdog_fails_only_the_verified_pending_provider_attempt_and_persists_classification() {
    let (fixture, _) = seeded("pending", "live");
    let home = tempfile::TempDir::new().expect("fixture transcript home");
    let path = home.path().join(".claude/projects/project/startup.jsonl");
    std::fs::create_dir_all(path.parent().expect("fixture transcript folder")).unwrap();
    let stamp = Utc::now();
    let rows = [
        json!({"type": "user", "timestamp": stamp, "message": {"role": "user", "content": "start"}}),
        json!({"type": "assistant", "timestamp": stamp, "isApiErrorMessage": true,
               "apiErrorStatus": 502, "message": {"role": "assistant",
               "content": [{"type": "text", "text": "private fixture transcript diagnostic"}]}}),
        json!({"type": "system", "subtype": "turn_duration", "timestamp": stamp,
               "durationMs": 150, "messageCount": 2}),
    ];
    let jsonl = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, format!("{jsonl}\n")).unwrap();

    let start = stamp - TimeDelta::seconds(1);
    let session = session_for(RUN);
    let terminal_id = terminal_for(RUN);
    {
        let mut client = connect_readwrite_without_grant(fixture.database.url()).unwrap();
        client
            .execute(
                "UPDATE sessions SET source = 'claude', transcript_path = $2 WHERE id = $1",
                &[&session, &path.to_str().unwrap()],
            )
            .unwrap();
        client
            .execute(
                "UPDATE agent_runs SET provider = 'claude', created_at = $2 WHERE id = $1",
                &[&RUN, &start],
            )
            .unwrap();
        client.execute(
            "UPDATE terminals SET session_id = $2, attempt_generation = $3, attempt_started_at = $4 WHERE id = $1",
            &[&terminal_id, &session, &ATTEMPT, &start],
        ).unwrap();
    }
    let run = admitted(&fixture, RUN);
    let pool = fixture.armed_pool("gobby-gdaemon-watchdog-startup-fence");
    let recorder = Recorder::new(&fixture, RUN, false);
    let sessions = ignore_transitions();
    let terminal = FakeTerminal::live();
    let pulse = ActivityPulse::default();
    let watchdog = NativeRecovery {
        execution: Execution {
            pool: &pool,
            definitions: &Definitions::Plain,
            terminal: &terminal,
            delivery: &recorder,
            sessions: &sessions,
            machine_id: MACHINE,
            held_terminals: &[],
        },
        pulse: &pulse,
        run: &run,
    };
    let rt = runtime();
    let snapshot = rt
        .block_on(read_watchdog(
            &TranscriptFolders::new(home.path(), None),
            "claude",
            &path,
        ))
        .expect("read the verified fixture transcript");
    let observed = ProviderObservation {
        seat: Seat::Spawned {
            status: RunStatus::Pending,
        },
        source: "claude",
        transcript: &path,
        snapshot: Some(&snapshot),
        pane_capacity: false,
        pane_active: false,
        parked: false,
        focused: false,
        live_turn: false,
        composer: None,
        stale: false,
        work_finished: false,
        now: stamp,
        attempt_not_before: start,
        max_reprompt_attempts: 1,
        reasoning_settle: None,
    };
    let current = TerminalIncarnation {
        terminal_id,
        attempt_generation: ATTEMPT,
        host_epoch: Some("synthetic-epoch".into()),
    };
    let superseded = TerminalIncarnation {
        attempt_generation: ATTEMPT - 1,
        ..current.clone()
    };
    assert_eq!(
        rt.block_on(watchdog.recover_startup_provider(&superseded, observed, async || true))
            .unwrap(),
        None
    );
    assert!(terminal.effects().is_empty());
    assert_eq!(stored_run(&fixture, RUN)["status"], "pending");

    let mut intent_seen = false;
    assert_eq!(
        rt.block_on(
            watchdog.recover_startup_provider(&current, observed, async || {
                if !intent_seen && terminal.effects().contains(&"capture") {
                    let candidates = termination_candidates(&pool, MACHINE, 10)
                        .await
                        .expect("read the startup intent before any stop");
                    assert_eq!(candidates.len(), 1);
                    assert_eq!(candidates[0].run_id, RUN);
                    assert_eq!(
                        candidates[0].reason.as_deref(),
                        Some("Claude provider error: server_error (HTTP 502)")
                    );
                    intent_seen = true;
                }
                true
            })
        )
        .unwrap(),
        Some(ProviderAction::FailProvider)
    );
    assert!(intent_seen);
    let row = stored_run(&fixture, RUN);
    assert_eq!(row["status"], "error");
    assert_eq!(
        row["error"],
        "Claude provider error: server_error (HTTP 502)"
    );
    assert_eq!(row["terminal_reason"], "provider_error");
    assert_eq!(
        recorder.finish(),
        existing("error", Some(&format!("Agent {RUN} failed")))
    );
    fixture.teardown();
}

#[test]
fn authority_is_checked_again_before_anything_is_stored() {
    for tool in [Tool::Stop, CANCEL] {
        let (fixture, run) = seeded("running", "live");
        seed_seat(&fixture);
        let terminal = FakeTerminal::live();
        let mut call = Call {
            caller: Some(SEAT),
            ..Call::new(&terminal, tool)
        };
        assert_eq!(
            refusal_without_effects(&fixture, &call, &run),
            Refusal::NotOwned
        );
        call.definitions = Definitions::StopsAnySeat;
        let (outcome, _) = call.on(&fixture, &run);
        assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
        fixture.teardown();
    }
}

/// Whether a statement from `application` waits on a lock within three seconds.
fn waits_on_a_lock(url: &str, application: &str) -> bool {
    let mut client = connect_readwrite_without_grant(url).expect("observer connection");
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        let waiting: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = $1
                   AND wait_event_type = 'Lock'",
                &[&application],
            )
            .expect("lock wait read")
            .get(0);
        if waiting > 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn authority_revoked_while_the_run_is_locked_stops_nothing() {
    let (fixture, run) = seeded("running", "live");
    seed_seat(&fixture);
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let call = Call {
        caller: Some(SEAT),
        definitions: Definitions::StopsAnySeat,
        ..Call::new(&terminal, Tool::Stop)
    };
    let url = fixture.database.url().to_owned();
    let mut holder = connect_readwrite_without_grant(&url).expect("holder connection");
    let mut lock = holder.transaction().expect("holder transaction");
    lock.execute("SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE", &[&RUN])
        .expect("hold the run row");
    let (waited, (outcome, deliveries)) = std::thread::scope(|scope| {
        let stop = scope.spawn(|| call.on(&fixture, &run));
        let waited = waits_on_a_lock(&url, "gobby-gdaemon-execution-candidate");
        // The seat loses its role, and with it the definition that let it stop any seat.
        fixture.change_binding(&format!(
            "UPDATE session_variables SET variables = '{{}}' WHERE session_id = '{SEAT}'"
        ));
        lock.commit().expect("release the run row");
        (waited, stop.join().expect("the stop"))
    });
    assert!(matches!(outcome, Ok(Err(Refusal::NotOwned))), "{outcome:?}");
    assert!(waited, "the stop never waited on the run row");
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert_eq!(stored_run(&fixture, RUN), before);
    assert_eq!(deliveries, []);
    fixture.teardown();
}

#[test]
fn a_failed_authority_lookup_stops_nothing() {
    let (fixture, run) = seeded("running", "live");
    seed_seat(&fixture);
    let before = stored_run(&fixture, RUN);
    for tool in [Tool::Stop, CANCEL] {
        let terminal = FakeTerminal::live();
        let call = Call {
            caller: Some(SEAT),
            definitions: Definitions::Down,
            ..Call::new(&terminal, tool)
        };
        let (outcome, deliveries) = call.on(&fixture, &run);
        assert!(
            matches!(&outcome, Err(StopFailure::Storage(error))
                if error.to_string().contains(STORE_DOWN)),
            "{outcome:?}"
        );
        assert_eq!(terminal.calls(), []);
        assert_eq!(stored_run(&fixture, RUN), before);
        assert_eq!(deliveries, []);
    }
    fixture.teardown();
}

#[test]
fn a_stop_refuses_a_run_that_is_not_active() {
    for (stored, status) in [
        ("success", RunStatus::Success),
        ("error", RunStatus::Error),
        ("timeout", RunStatus::Timeout),
        ("cancelled", RunStatus::Cancelled),
    ] {
        let (fixture, run) = seeded(stored, "exited");
        let terminal = FakeTerminal::live();
        let call = Call::new(&terminal, Tool::Stop);
        assert_eq!(
            refusal_without_effects(&fixture, &call, &run),
            Refusal::NotActive { status }
        );
        // The same when the run ended after the request was admitted.
        let stale = AgentRunRow {
            status: RunStatus::Running,
            ..run
        };
        assert_eq!(
            refusal_without_effects(&fixture, &call, &stale),
            Refusal::NotActive { status }
        );
        fixture.teardown();
    }
}

#[test]
fn a_run_that_is_gone_is_reported_as_missing() {
    let (fixture, run) = seeded("running", "live");
    let gone = AgentRunRow {
        id: Uuid::from_u128(499),
        ..run
    };
    for tool in [Tool::Stop, CANCEL] {
        let terminal = FakeTerminal::live();
        let call = Call::new(&terminal, tool);
        assert_eq!(
            refusal_without_effects(&fixture, &call, &gone),
            Refusal::NotFound
        );
    }
    fixture.teardown();
}

#[test]
fn a_parked_run_that_recovery_took_over_is_an_ordinary_finished_run() {
    let (fixture, _) = seeded("cancelled", "exited");
    fixture.change_binding(&update_run("terminal_reason = 'daemon_stop'"));
    let terminal = FakeTerminal::live();
    let call = Call::new(&terminal, CANCEL);
    for marker in [
        "daemon_stop_resume_consumed_at",
        "daemon_stop_orphan_reap_started_at",
        "daemon_stop_orphan_reaped_at",
    ] {
        fixture.change_binding(&update_run(&format!(
            "resume_metadata_json = '{{\"{marker}\": \"2026-01-01T00:00:00+00:00\"}}'"
        )));
        let (outcome, _) = call.on(&fixture, &admitted(&fixture, RUN));
        assert!(
            matches!(&outcome, Ok(Ok(ended)) if ended.status == RunStatus::Cancelled
                && !ended.ended_here),
            "{marker}: {outcome:?}"
        );
    }
    fixture.teardown();
}

#[test]
fn a_kill_never_ends_a_run_as_a_success() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let call = Call {
        caller: Some(session_for(RUN)),
        ..Call::new(&terminal, Tool::Kill(KillStatus::Success))
    };
    let refusal = refusal_without_effects(&fixture, &call, &run);
    assert_eq!(refusal, Refusal::SuccessOfAnother);
    fixture.teardown();
}

#[test]
fn a_host_that_keeps_the_terminal_leaves_the_run_and_its_intent() {
    for (tool, action, reason) in [
        (Tool::Stop, "cancel", "user_cancelled"),
        (CANCEL, "cancel", "user_cancelled"),
        (FAIL, "fail", SELF_REPORTED),
    ] {
        let (fixture, run) = seeded("running", "live");
        let terminal = FakeTerminal {
            stop: StopReply::Stays,
            ..FakeTerminal::live()
        };
        let (outcome, deliveries) = Call::new(&terminal, tool).on(&fixture, &run);
        assert!(
            matches!(outcome, Err(StopFailure::Stop(None))),
            "{tool:?}: {outcome:?}"
        );
        let row = stored_run(&fixture, RUN);
        assert_eq!(row["status"], "running");
        assert_eq!(row["pending_terminal_action"], action);
        assert_eq!(row["pending_terminal_reason"], reason);
        assert_eq!(deliveries, []);
        fixture.teardown();
    }
}

/// The intent of a stop that was cut short is for the attempt the stop was asked for.
#[test]
fn a_retry_of_a_cut_short_stop_leaves_a_replacement() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal {
        stop: StopReply::Stays,
        ..FakeTerminal::live()
    };
    let (outcome, _) = Call::new(&terminal, Tool::Stop).on(&fixture, &run);
    assert!(
        matches!(outcome, Err(StopFailure::Stop(None))),
        "{outcome:?}"
    );
    assert_a_retry_leaves_a_replacement(&fixture, TerminalAction::Cancel);
    fixture.teardown();
}

/// The ending is bound to the attempt that was stopped, not to one that takes its place.
#[test]
fn an_attempt_that_appears_during_a_stop_is_not_ended() {
    let (fixture, run) = seeded("running", "live");
    let respawn = format!(
        "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
        terminal_for(RUN)
    );
    let terminal = FakeTerminal::live().meanwhile(&fixture, "stop", respawn);
    let (outcome, deliveries) = Call::new(&terminal, Tool::Stop).on(&fixture, &run);
    assert!(
        matches!(outcome, Err(StopFailure::CaptureConflict)),
        "{outcome:?}"
    );
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    assert_eq!(stored_run(&fixture, RUN)["status"], "running");
    let row = fixture.stored(TERMINAL_ROW, terminal_for(RUN));
    assert_eq!(row["state"], "live");
    assert_eq!(deliveries, []);
    fixture.teardown();
}

/// With the terminal exited under the lock there is no host call, and an attempt that
/// replaces it before the ending is stored is not exited by that ending or by a later retry.
#[test]
fn an_attempt_that_replaces_an_exited_terminal_is_not_ended() {
    for (tool, action) in [
        (Tool::Stop, TerminalAction::Cancel),
        (CANCEL, TerminalAction::Cancel),
        (FAIL, TerminalAction::Fail),
    ] {
        let (fixture, run) = seeded("running", "exited");
        retry_the_attempt_after_the_intent(&fixture);
        let terminal = FakeTerminal::live();
        let (outcome, deliveries) = Call::new(&terminal, tool).on(&fixture, &run);
        assert!(
            matches!(outcome, Err(StopFailure::CaptureConflict)),
            "{tool:?}: {outcome:?}"
        );
        assert!(terminal.calls().is_empty(), "{:?}", terminal.calls());
        assert_eq!(stored_run(&fixture, RUN)["status"], "running");
        assert_eq!(deliveries, []);
        assert_a_retry_withdraws(&fixture, action);
        let row = fixture.stored(TERMINAL_ROW, terminal_for(RUN));
        assert_eq!(row["state"], "pending");
        fixture.teardown();
    }
}

#[test]
fn a_delivery_refused_while_the_daemon_stops_keeps_the_ending() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let call = Call {
        admission_closed: true,
        ..Call::new(&terminal, Tool::Stop)
    };
    let (outcome, deliveries) = call.on(&fixture, &run);
    assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
    assert_eq!(stored_run(&fixture, RUN)["status"], "cancelled");
    assert_eq!(deliveries, existing("cancelled", None));
    fixture.teardown();
}

#[test]
fn refusals_answer_in_the_tools_words() {
    let plain = |error: String| json!({"success": false, "error": error});
    assert_eq!(
        Refusal::NotFound.answer(RUN),
        plain(format!("Agent run {RUN} not found"))
    );
    assert_eq!(
        Refusal::NotOwned.answer(RUN),
        not_owned_refusal(&RUN.to_string())
    );
    let status = RunStatus::Success;
    assert_eq!(
        Refusal::NotActive { status }.answer(RUN),
        plain("Cannot stop agent in status: success".into())
    );
    assert_eq!(
        Refusal::SuccessOfAnother.answer(RUN),
        plain("status='success' is only allowed for self-termination".into())
    );
}
