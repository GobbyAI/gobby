//! A retry binds every host call to the terminal attempt it read under the terminal row's
//! lock. A spawn retry moves the attempt on the same run, so the run's start time still owns
//! the intent and the attempt fences only the host's effects. The host epoch only routes the
//! host's stop and is never a reason to refuse one.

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

/// Callers that read no terminal row stop unbound. Each is an activation condition.
#[test]
fn a_stop_outside_admission_is_unbound() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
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
    assert_eq!(terminal.calls(), capture_and_stop(None));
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
