//! Killing a run that a daemon stop parked, and a kill that does not end its run, as
//! `kill_agent` in `src/gobby/agents/kill.py` and its caller in
//! `src/gobby/mcp_proxy/tools/agent_cancellation.py` do.

use super::*;

const REQUESTED: &str = "daemon_stop_orphan_reap_requested_at";
const CONSUMED: &str = "daemon_stop_resume_consumed_at";

/// A parked run, with a terminal in `state` or without one.
fn parked(state: Option<&str>) -> (Fixture, AgentRunRow) {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "cancelled", None);
    if let Some(state) = state {
        fixture.seed_terminal(RUN, state);
    }
    fixture.change_binding(&update_run(
        "terminal_reason = 'daemon_stop', resume_metadata_json = '{\"kept\": 1}'",
    ));
    let run = admitted(&fixture, RUN);
    (fixture, run)
}

/// The run without what a reap request writes, and whether its reap was requested.
fn split(mut row: Value) -> (Value, bool) {
    let requested = row["resume_metadata_json"]
        .as_object_mut()
        .and_then(|metadata| metadata.remove(REQUESTED))
        .is_some_and(|at| at.is_string());
    row["updated_at"] = Value::Null;
    (row, requested)
}

/// The kill answers the stored ending and `process`, and only asked for the run's reap, which
/// delivers the ending later.
#[track_caller]
fn assert_requested(
    fixture: &Fixture,
    call: &Call<'_>,
    run: &AgentRunRow,
    process: Option<ProcessStop>,
) {
    let (before, _) = split(stored_run(fixture, RUN));
    let (outcome, deliveries) = call.stopped(fixture, run);
    let effect = match process {
        Some(ProcessStop::Signalled { .. }) => StopEffect::Killed,
        _ => StopEffect::AlreadyAbsent,
    };
    let expected = StoppedRun {
        ended: EndedRun {
            status: RunStatus::Cancelled,
            ended_here: false,
            effect,
        },
        process,
    };
    assert!(
        matches!(&outcome, Ok(Ok(stopped)) if *stopped == expected),
        "{outcome:?}"
    );
    assert_eq!(split(stored_run(fixture, RUN)), (before, true));
    assert_eq!(deliveries, []);
    assert_eq!(call.terminal.calls(), []);
}

#[test]
fn a_kill_of_a_parked_run_requests_its_reap_and_keeps_its_ending() {
    for stop in [true, false] {
        for tool in [CANCEL, FAIL] {
            let (fixture, run) = parked(Some("exited"));
            let terminal = FakeTerminal::live();
            let call = Call {
                stop,
                ..Call::new(&terminal, tool)
            };
            assert_requested(&fixture, &call, &run, None);
            fixture.teardown();
        }
    }
}

#[test]
fn a_kill_of_a_parked_run_stops_the_process_it_left_first() {
    let term = signalled(PID, KillSignal::Term, FoundVia::Run);
    for stop in [true, false] {
        for state in [None, Some("live"), Some("orphaned")] {
            let (fixture, run) = parked(state);
            let terminal = FakeTerminal::live();
            let processes = FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]);
            let call = Call {
                stop,
                ..processes.call(&terminal, CANCEL)
            };
            assert_requested(&fixture, &call, &run, Some(term));
            assert_eq!(processes.sent(), [(PID, KillSignal::Term)], "{state:?}");
            fixture.teardown();
        }
    }

    // A kill that finds no process still ends the recovery window.
    let (fixture, _) = parked(None);
    fixture.change_binding(&update_run("pid = NULL"));
    let run = admitted(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let processes = FakeProcesses::new(&fixture, &[]);
    let call = processes.call(&terminal, CANCEL);
    assert_requested(&fixture, &call, &run, Some(ProcessStop::NoTarget));
    fixture.teardown();
}

#[test]
fn a_parked_run_whose_process_was_not_stopped_is_not_reaped() {
    let found_via = FoundVia::Run;
    let denied = Fake {
        outcome: SignalOutcome::Denied,
        ..Fake::reads_as(OWN)
    };
    for (process, expected) in [
        (
            Fake::ending_on(&[]),
            Refusal::ProcessAlive {
                pid: PID,
                found_via,
            },
        ),
        (
            Fake::reads_as(ProcessIdentity::Mismatched),
            Refusal::ProcessMismatch {
                pid: PID,
                found_via,
                after_term: false,
            },
        ),
        (denied, Refusal::ProcessDenied { pid: PID }),
    ] {
        let (fixture, run) = parked(None);
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses::new(&fixture, &[(PID, process)]);
        let call = processes.call(&terminal, CANCEL);
        assert_eq!(refusal_without_effects(&fixture, &call, &run), expected);
        fixture.teardown();
    }
}

#[test]
fn a_parked_run_resumed_while_its_process_was_signalled_is_not_reaped() {
    let (fixture, run) = parked(None);
    let terminal = FakeTerminal::live();
    let processes = FakeProcesses {
        meanwhile: update_run(&format!(
            "resume_metadata_json = '{{\"{CONSUMED}\": \"2026-01-01T00:00:00+00:00\"}}'"
        )),
        ..FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))])
    };
    let (outcome, deliveries) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
    assert!(
        matches!(outcome, Err(StopFailure::CaptureConflict)),
        "{outcome:?}"
    );
    let row = stored_run(&fixture, RUN);
    assert_eq!(
        row["resume_metadata_json"],
        json!({CONSUMED: "2026-01-01T00:00:00+00:00"})
    );
    assert_eq!(deliveries, []);
    fixture.teardown();
}

#[test]
fn a_kill_without_a_stop_signals_the_process_and_stores_no_ending() {
    for tool in [CANCEL, FAIL, Tool::Debug] {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        let run = admitted(&fixture, RUN);
        let before = stored_run(&fixture, RUN);
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]);
        let call = Call {
            stop: false,
            ..processes.call(&terminal, tool)
        };
        let (outcome, deliveries) = call.stopped(&fixture, &run);
        let expected = StoppedRun {
            ended: EndedRun {
                status: RunStatus::Running,
                ended_here: false,
                effect: StopEffect::Killed,
            },
            process: Some(signalled(PID, KillSignal::Term, FoundVia::Run)),
        };
        assert!(
            matches!(&outcome, Ok(Ok(stopped)) if *stopped == expected),
            "{tool:?}: {outcome:?}"
        );
        assert_eq!(processes.sent(), [(PID, KillSignal::Term)]);
        assert_eq!(stored_run(&fixture, RUN), before);
        assert_eq!(deliveries, []);
        fixture.teardown();
    }
}

/// Closing the terminal is what ends the run, so Python stores the ending there as well.
#[test]
fn a_kill_without_a_stop_that_closes_the_terminal_ends_the_run() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let call = Call {
        stop: false,
        ..Call::new(&terminal, CANCEL)
    };
    let (outcome, _) = call.on(&fixture, &run);
    assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
    let row = stored_run(&fixture, RUN);
    assert_eq!(row["status"], "cancelled");
    assert_eq!(row["terminal_reason"], "user_cancelled");
    assert!(!split(row).1);
    fixture.teardown();
}
