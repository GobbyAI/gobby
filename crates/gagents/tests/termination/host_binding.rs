//! A retry and the two run endings bind every host call to the terminal attempt they read under
//! the terminal row's lock. A spawn retry moves the attempt on the same run, so the run's start
//! time still owns the intent and the attempt fences only the host's effects. The host epoch only
//! routes the host's stop and is never a reason to refuse one.

use super::*;

const ATTEMPT: i32 = 3;
const EPOCH: &str = "synthetic-epoch";

/// Seeds a running run with a stored fail intent and a terminal in `state` at `ATTEMPT`, and
/// returns the candidate the read would select for it.
fn seed_attempt(fixture: &Fixture, run_id: Uuid, state: &str) -> TerminationCandidate {
    fixture.seed_run(run_id, "running", Some("fail"));
    fixture.seed_terminal(run_id, state);
    fixture.change_binding(&format!(
        "UPDATE agent_runs
           SET pending_terminal_reason = '{TERMINATE_REASON}',
               termination_requested_at = to_timestamp(20)
         WHERE id = '{run_id}'"
    ));
    set_attempt(fixture, run_id, ATTEMPT);
    TerminationCandidate {
        requested_at: stamped(20),
        ..interrupted(run_id, Some(TerminalAction::Fail), Some(TERMINATE_REASON))
    }
}

fn set_attempt(fixture: &Fixture, run_id: Uuid, attempt: i32) {
    fixture.change_binding(&format!(
        "UPDATE terminals SET attempt_generation = {attempt} WHERE id = '{}'",
        terminal_for(run_id)
    ));
}

fn bound(run_id: Uuid, attempt: i32, epoch: Option<&str>) -> Option<TerminalIncarnation> {
    Some(TerminalIncarnation {
        terminal_id: terminal_for(run_id),
        attempt_generation: attempt,
        host_epoch: epoch.map(str::to_owned),
    })
}

/// The host calls of a stop that captures, then stops a terminal that goes.
fn capture_and_stop(
    at: Option<TerminalIncarnation>,
) -> Vec<(&'static str, Option<TerminalIncarnation>)> {
    ["present", "capture", "present", "present", "stop"]
        .into_iter()
        .map(|call| (call, at.clone()))
        .collect()
}

#[test]
fn a_retry_binds_every_host_call_to_the_attempt_it_admitted() {
    let fixture = Fixture::new();
    let candidate = seed_attempt(&fixture, RUN, "live");
    let terminal = FakeTerminal::holding(ATTEMPT, None);
    let (outcome, _) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    fixture.teardown();
    assert_eq!(
        terminal.calls(),
        capture_and_stop(bound(RUN, ATTEMPT, Some(EPOCH)))
    );
    assert!(
        matches!(
            outcome,
            Ok(Some(EndedRun {
                ended_here: true,
                ..
            }))
        ),
        "{outcome:?}"
    );
}

/// Each host call in turn finds the host holding the next attempt. Whatever was stored
/// before it stays, nothing after it is asked, and the run keeps its intent.
#[test]
fn a_retry_whose_host_holds_another_attempt_at_any_call_ends_nothing() {
    let fixture = Fixture::new();
    let mut actual = Vec::new();
    for at in 0..6_usize {
        let run_id = Uuid::from_u128(RUN.as_u128() + 10 * (at as u128 + 1));
        let candidate = seed_attempt(&fixture, run_id, "live");
        let terminal = FakeTerminal {
            stop: StopReply::GoesUnconfirmed,
            ..FakeTerminal::holding(ATTEMPT, Some(at))
        };
        let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
        let run = stored_run(&fixture, run_id);
        actual.push((at, outcome, deliveries, terminal.effects(), run));
    }
    fixture.teardown();
    for (at, outcome, deliveries, effects, run) in actual {
        let asked: &[&str] = match at {
            0 => &[],
            1..=3 => &["capture"],
            _ => &["capture", "stop"],
        };
        assert_eq!(effects, asked, "host call {at}");
        assert!(matches!(outcome, Ok(None)), "host call {at}: {outcome:?}");
        assert!(deliveries.is_empty(), "host call {at}: {deliveries:?}");
        assert_eq!(run["status"], json!("running"), "host call {at}");
        assert_eq!(
            run["pending_terminal_action"],
            json!("fail"),
            "host call {at}"
        );
        assert_eq!(run["capture_id"].is_null(), at < 3, "host call {at}");
    }
}

#[test]
fn a_spawn_retry_before_admission_is_the_attempt_the_retry_binds() {
    let fixture = Fixture::new();
    let candidate = seed_attempt(&fixture, RUN, "live");
    set_attempt(&fixture, RUN, ATTEMPT + 1);
    let terminal = FakeTerminal::holding(ATTEMPT + 1, None);
    let (outcome, _) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    fixture.teardown();
    assert_eq!(
        terminal.calls(),
        capture_and_stop(bound(RUN, ATTEMPT + 1, Some(EPOCH)))
    );
    assert!(
        matches!(
            outcome,
            Ok(Some(EndedRun {
                ended_here: true,
                ..
            }))
        ),
        "{outcome:?}"
    );
}

#[test]
fn a_missing_host_epoch_is_passed_through_and_never_refused() {
    let fixture = Fixture::new();
    let candidate = seed_attempt(&fixture, RUN, "pending");
    let terminal = FakeTerminal::holding(ATTEMPT, None);
    let (outcome, _) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    fixture.teardown();
    assert_eq!(
        terminal.calls(),
        capture_and_stop(bound(RUN, ATTEMPT, None))
    );
    assert!(
        matches!(
            outcome,
            Ok(Some(EndedRun {
                ended_here: true,
                effect: StopEffect::Killed,
                ..
            }))
        ),
        "{outcome:?}"
    );
}

/// A Complete over a stored result takes no capture, so its last fenced read before the
/// stop is a check of the run it admitted.
#[test]
fn a_child_that_appears_before_an_uncaptured_stop_stops_nothing() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET child_session_id = NULL WHERE id = '{RUN}'"
    ));
    let session = session_for(RUN);
    fixture.change_binding(&format!(
        "UPDATE sessions SET status = 'expired' WHERE id = '{session}'"
    ));
    let linked = TerminationCandidate {
        child_session_id: None,
        ..interrupted(RUN, None, None)
    };
    let terminal = FakeTerminal::live().meanwhile(
        &fixture,
        "present",
        format!("UPDATE agent_runs SET child_session_id = '{session}' WHERE id = '{RUN}'"),
    );
    let (outcome, deliveries) = retry(&fixture, &terminal, &linked, [3, 4], false);
    let run = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(run["status"], json!("running"));
}

type EndingOutcome = (Result<EndedRun, StopFailure>, Vec<TailStep>);

/// Ends `RUN` as completed through one of the two entries.
type Entry = fn(&Fixture, &FakeTerminal) -> EndingOutcome;

fn by_request(fixture: &Fixture, terminal: &FakeTerminal) -> EndingOutcome {
    let request = termination(RUN, TerminalAction::Complete);
    (terminate(fixture, terminal, &request), Vec::new())
}

fn by_its_own_agent(fixture: &Fixture, terminal: &FakeTerminal) -> EndingOutcome {
    let request = structured(RUN, clean_exit(RUN).0);
    end_structured(fixture, Some(terminal), &request, [false, false])
}

const ENTRIES: [(&str, Entry); 2] = [
    ("by request", by_request),
    ("by its own agent", by_its_own_agent),
];

/// A running run with a live terminal at `ATTEMPT`. Its stored result means that a completion
/// takes no capture.
fn seed_bound() -> Fixture {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    set_attempt(&fixture, RUN, ATTEMPT);
    fixture
}

#[test]
fn a_captured_stop_binds_every_host_call_to_the_attempt_it_locked() {
    let fixture = seed_bound();
    let terminal = FakeTerminal::holding(ATTEMPT, None);
    let pool = fixture.armed_pool("gobby-gdaemon-stop-candidate");
    let outcome = stop_with(&pool, &terminal, &intent(RUN, TerminalAction::Fail));
    drop(pool);
    fixture.teardown();
    assert!(
        matches!(
            outcome,
            Ok(StoppedTerminal {
                effect: StopEffect::Killed,
                ..
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(
        terminal.calls(),
        capture_and_stop(bound(RUN, ATTEMPT, Some(EPOCH)))
    );
}

#[test]
fn an_ending_binds_every_host_call_to_the_attempt_it_locked() {
    for (entry, end) in ENTRIES {
        let fixture = seed_bound();
        let terminal = FakeTerminal::holding(ATTEMPT, None);
        let (outcome, _) = end(&fixture, &terminal);
        fixture.teardown();
        assert_done(&outcome, &ENDED_HERE);
        let at = bound(RUN, ATTEMPT, Some(EPOCH));
        assert_eq!(
            terminal.calls(),
            ["present", "present", "stop"].map(|call| (call, at.clone())),
            "{entry}"
        );
    }
}

/// Each host call in turn finds the host holding the next attempt.
#[test]
fn an_ending_whose_host_holds_another_attempt_ends_nothing() {
    for (entry, end) in ENTRIES {
        for (at, asked) in [&[][..], &[], &["stop"]].into_iter().enumerate() {
            let fixture = seed_bound();
            let terminal = FakeTerminal::holding(ATTEMPT, Some(at));
            let (outcome, steps) = end(&fixture, &terminal);
            let run = stored_run(&fixture, RUN);
            fixture.teardown();
            assert!(
                matches!(outcome, Err(StopFailure::OtherAttempt)),
                "{entry}, host call {at}: {outcome:?}"
            );
            assert_eq!(terminal.effects(), asked, "{entry}, host call {at}");
            assert_eq!(steps, [], "{entry}, host call {at}");
            assert_eq!(run["status"], json!("running"), "{entry}, host call {at}");
        }
    }
}

#[test]
fn an_ending_never_touches_a_terminal_that_is_not_the_runs_own() {
    let other_run = Uuid::from_u128(RUN.as_u128() + 1);
    let other_machine = "60000000-0000-0000-0000-000000000002";
    let owners = [
        ("no run", "agent_run_id = NULL".to_owned()),
        ("another run", format!("agent_run_id = '{other_run}'")),
        ("another machine", format!("machine_id = '{other_machine}'")),
    ];
    for (entry, end) in ENTRIES {
        for (owner, change) in &owners {
            let fixture = seed_bound();
            fixture.seed_run(other_run, "running", None);
            fixture.change_binding(&format!(
                "INSERT INTO machines (id, hostname, owner_user_id) VALUES
                   ('{other_machine}', 'other', '50000000-0000-0000-0000-000000000001')"
            ));
            fixture.change_binding(&format!(
                "UPDATE terminals SET {change} WHERE id = '{}'",
                terminal_for(RUN)
            ));
            let before = stored_run(&fixture, RUN);
            let terminal = FakeTerminal::live();
            let (outcome, steps) = end(&fixture, &terminal);
            let after = stored_run(&fixture, RUN);
            fixture.teardown();
            assert!(
                matches!(outcome, Err(StopFailure::OtherAttempt)),
                "{entry}, {owner}: {outcome:?}"
            );
            assert_eq!(terminal.calls(), Vec::new(), "{entry}, {owner}");
            assert_eq!(steps, [], "{entry}, {owner}");
            assert_eq!(after, before, "{entry}, {owner}");
        }
    }
}

#[test]
fn a_retry_of_a_cut_short_ending_leaves_a_replacement() {
    for (entry, end) in ENTRIES {
        let fixture = seed_bound();
        let stuck = FakeTerminal {
            stop: StopReply::Fails,
            ..FakeTerminal::live()
        };
        let (outcome, steps) = end(&fixture, &stuck);
        assert!(
            matches!(outcome, Err(StopFailure::Stop(Some(_)))),
            "{entry}: {outcome:?}"
        );
        assert_eq!(steps, [], "{entry}");
        assert_a_retry_leaves_a_replacement(&fixture, TerminalAction::Complete);
        fixture.teardown();
    }
}

#[test]
fn an_attempt_that_replaces_the_stopped_one_is_not_ended() {
    for (entry, end) in ENTRIES {
        let fixture = seed_bound();
        let terminal =
            FakeTerminal::holding(ATTEMPT, None).meanwhile(&fixture, "stop", retried_attempt());
        let (outcome, steps) = end(&fixture, &terminal);
        let run = stored_run(&fixture, RUN);
        let row = fixture.stored(TERMINAL_ROW, terminal_for(RUN));
        fixture.teardown();
        assert!(
            matches!(outcome, Err(StopFailure::CaptureConflict)),
            "{entry}: {outcome:?}"
        );
        assert_eq!(terminal.effects(), ["stop"], "{entry}");
        assert_eq!(steps, [], "{entry}");
        assert_eq!(run["status"], json!("running"), "{entry}");
        assert_eq!(row["state"], json!("pending"), "{entry}");
        assert_eq!(row["attempt_generation"], json!(ATTEMPT + 1), "{entry}");
    }
}

#[test]
fn a_run_restarted_before_the_stop_is_neither_stopped_nor_ended() {
    for (entry, end) in ENTRIES {
        let fixture = seed_bound();
        let terminal = FakeTerminal::live().meanwhile(
            &fixture,
            "present",
            format!("UPDATE agent_runs SET started_at = to_timestamp(99) WHERE id = '{RUN}'"),
        );
        let (outcome, steps) = end(&fixture, &terminal);
        let run = stored_run(&fixture, RUN);
        fixture.teardown();
        assert!(
            matches!(outcome, Err(StopFailure::CaptureConflict)),
            "{entry}: {outcome:?}"
        );
        assert_eq!(terminal.effects(), Vec::<&str>::new(), "{entry}");
        assert_eq!(steps, [], "{entry}");
        assert_eq!(run["status"], json!("running"), "{entry}");
    }
}

/// The caller still passes a host. The run has no attempt to bind, so it ends without one.
#[test]
fn an_ending_of_a_run_with_no_terminal_makes_no_host_call() {
    for (entry, end) in ENTRIES {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        let terminal = FakeTerminal::live();
        let (outcome, _) = end(&fixture, &terminal);
        fixture.teardown();
        assert_done(
            &outcome,
            &EndedRun {
                effect: StopEffect::AlreadyAbsent,
                ..ENDED_HERE
            },
        );
        assert_eq!(terminal.calls(), Vec::new(), "{entry}");
    }
}

/// A run with no terminal has no attempt to bind, so its retry asks no host anything and
/// still ends the run.
#[test]
fn a_retry_of_a_run_with_no_terminal_makes_no_host_call() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", Some("fail"));
    fixture.change_binding(&format!(
        "UPDATE agent_runs
           SET pending_terminal_reason = '{TERMINATE_REASON}',
               termination_requested_at = to_timestamp(20)
         WHERE id = '{RUN}'"
    ));
    let candidate = TerminationCandidate {
        terminal_id: None,
        requested_at: stamped(20),
        ..interrupted(RUN, Some(TerminalAction::Fail), Some(TERMINATE_REASON))
    };
    let terminal = FakeTerminal::live();
    let (outcome, _) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    fixture.teardown();
    assert_eq!(terminal.calls(), Vec::new());
    assert!(
        matches!(
            outcome,
            Ok(Some(EndedRun {
                ended_here: true,
                ..
            }))
        ),
        "{outcome:?}"
    );
}
