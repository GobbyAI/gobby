//! Stopping and killing an admitted run, as `stop_agent_run` and `terminate_agent_run` in
//! `src/gobby/mcp_proxy/tools/agent_cancellation.py` do for a managed terminal.

use gobby_agents::messaging::admission::{DefinitionFacts, DefinitionSource};
use gobby_agents::runs::store::HubRuns;
use gobby_agents::runs::{AgentRunRow, RunRowRead};
use gobby_agents::termination_authority::{STOP_ANY_SEAT, not_owned_refusal};
use gobby_agents::termination_execution::{
    Executed, Execution, NotPorted, Refusal, kill_run, stop_run,
};
use gobby_agents::termination_requests::{AdmittedKill, KillSignal, KillStatus};
use gobby_core::domain_error::{DomainError, DomainErrorClass};

use super::*;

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
}

const CANCEL: Tool = Tool::Kill(KillStatus::Cancelled);
const FAIL: Tool = Tool::Kill(KillStatus::Error);

/// A call by the spawner, on the run's own machine, through an open delivery.
struct Call<'a> {
    terminal: &'a FakeTerminal,
    tool: Tool,
    caller: Option<Uuid>,
    definitions: Definitions,
    machine_id: Uuid,
    admission_closed: bool,
}

impl<'a> Call<'a> {
    fn new(terminal: &'a FakeTerminal, tool: Tool) -> Self {
        Self {
            terminal,
            tool,
            caller: Some(PARENT),
            definitions: Definitions::Plain,
            machine_id: MACHINE,
            admission_closed: false,
        }
    }

    /// Runs the tool on `run`, the row its request was admitted with.
    fn on(&self, fixture: &Fixture, run: &AgentRunRow) -> (Executed, Vec<Delivery>) {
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
        let kill = |status| AdmittedKill {
            run: run.clone(),
            signal: KillSignal::Term,
            status,
        };
        let outcome = runtime().block_on(async {
            match self.tool {
                Tool::Stop => stop_run(execution, self.caller, run).await,
                Tool::Kill(status) => kill_run(execution, self.caller, &kill(status), false).await,
                Tool::Debug => {
                    kill_run(execution, self.caller, &kill(KillStatus::Cancelled), true).await
                }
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
fn assert_refused(fixture: &Fixture, call: &Call<'_>, run: &AgentRunRow, expected: Refusal) {
    let before = stored_run(fixture, RUN);
    let (outcome, deliveries) = call.on(fixture, run);
    assert!(
        matches!(&outcome, Ok(Err(refusal)) if *refusal == expected),
        "{:?}: {outcome:?}",
        call.tool
    );
    assert_eq!(call.terminal.effects(), Vec::<&str>::new());
    assert_eq!(stored_run(fixture, RUN), before);
    assert_eq!(deliveries, []);
}

/// The host stops nothing, the run stays as it was, and no waiter wakes.
#[track_caller]
fn assert_conflict(fixture: &Fixture, terminal: &FakeTerminal, tool: Tool, run: &AgentRunRow) {
    let before = stored_run(fixture, RUN);
    let (outcome, deliveries) = Call::new(terminal, tool).on(fixture, run);
    assert!(
        matches!(outcome, Err(StopFailure::CaptureConflict)),
        "{tool:?}: {outcome:?}"
    );
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert_eq!(stored_run(fixture, RUN), before);
    assert_eq!(deliveries, []);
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
            assert_conflict(&fixture, &FakeTerminal::live(), tool, &run);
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
    assert_conflict(&fixture, &FakeTerminal::live(), Tool::Stop, &run);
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
        assert_refused(&fixture, &call, &run, Refusal::NotOwned);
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
        assert_refused(&fixture, &call, &run, Refusal::NotActive { status });
        // The same when the run ended after the request was admitted.
        let stale = AgentRunRow {
            status: RunStatus::Running,
            ..run
        };
        assert_refused(&fixture, &call, &stale, Refusal::NotActive { status });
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
        assert_refused(&fixture, &call, &gone, Refusal::NotFound);
    }
    fixture.teardown();
}

#[test]
fn a_run_on_another_machine_is_refused_as_not_ported() {
    let (fixture, run) = seeded("running", "live");
    for tool in [Tool::Stop, CANCEL, FAIL] {
        let terminal = FakeTerminal::live();
        let call = Call {
            machine_id: Uuid::from_u128(7),
            ..Call::new(&terminal, tool)
        };
        let expected = Refusal::NotPorted(NotPorted::OtherMachine);
        assert_refused(&fixture, &call, &run, expected);
    }
    fixture.teardown();
}

#[test]
fn a_stop_that_needs_a_process_signal_is_refused_as_not_ported() {
    let expected = Refusal::NotPorted(NotPorted::ProcessSignal);
    let terminal = FakeTerminal::live();
    let (fixture, run) = seeded("running", "live");
    assert_refused(&fixture, &Call::new(&terminal, Tool::Debug), &run, expected);
    fixture.teardown();

    // A run whose terminal row cannot be stopped through the host.
    let (fixture, run) = seeded("running", "orphaned");
    for tool in [Tool::Stop, CANCEL] {
        assert_refused(&fixture, &Call::new(&terminal, tool), &run, expected);
    }
    fixture.teardown();

    // A finished run whose terminal still runs.
    let (fixture, run) = seeded("success", "live");
    assert_refused(&fixture, &Call::new(&terminal, CANCEL), &run, expected);
    fixture.teardown();

    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let run = admitted(&fixture, RUN);
    for tool in [Tool::Stop, CANCEL] {
        assert_refused(&fixture, &Call::new(&terminal, tool), &run, expected);
    }
    fixture.teardown();
}

#[test]
fn a_kill_of_a_run_parked_by_a_daemon_stop_is_refused_as_not_ported() {
    let (fixture, _) = seeded("cancelled", "exited");
    fixture.change_binding(&update_run("terminal_reason = 'daemon_stop'"));
    let run = admitted(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let call = Call::new(&terminal, CANCEL);
    let expected = Refusal::NotPorted(NotPorted::ParkedRun);
    assert_refused(&fixture, &call, &run, expected);

    // Once recovery takes the run over, it is an ordinary finished run.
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
fn a_run_ending_itself_as_a_success_is_refused_as_not_ported() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let call = Call {
        caller: Some(session_for(RUN)),
        ..Call::new(&terminal, Tool::Kill(KillStatus::Success))
    };
    let expected = Refusal::NotPorted(NotPorted::SelfCompletion);
    assert_refused(&fixture, &call, &run, expected);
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
    for (case, error) in [
        (
            NotPorted::ProcessSignal,
            "Stopping an agent by process signal is not ported yet",
        ),
        (
            NotPorted::ParkedRun,
            "Killing an agent parked by a daemon stop is not ported yet",
        ),
        (
            NotPorted::OtherMachine,
            "Stopping an agent on another machine is not ported yet",
        ),
        (
            NotPorted::SelfCompletion,
            "Ending an agent's own run as a success is not ported yet",
        ),
    ] {
        assert_eq!(
            Refusal::NotPorted(case).answer(RUN),
            json!({"success": false, "error": error, "error_code": "not_ported"})
        );
    }
}
