//! A retry ends only the run it selected. The run id names the run and its start time is
//! written once, so a child session that moved is the same run. Only a candidate selected
//! because its session ended asks again whether that session ended.

use super::*;

const RIVAL_REASON: &str = "synthetic rival reason";

/// Seeds a running run with a live terminal and a stored fail intent, and returns the
/// candidate the read would select for it.
fn seed_intent(fixture: &Fixture, run_id: Uuid) -> TerminationCandidate {
    fixture.seed_run(run_id, "running", Some("fail"));
    fixture.seed_terminal(run_id, "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs
           SET pending_terminal_reason = '{TERMINATE_REASON}',
               termination_requested_at = to_timestamp(20)
         WHERE id = '{run_id}'"
    ));
    TerminationCandidate {
        requested_at: stamped(20),
        ..interrupted(run_id, Some(TerminalAction::Fail), Some(TERMINATE_REASON))
    }
}

/// A live terminal that no run holds, for rebinding `run_id` to it.
fn spare_terminal(fixture: &Fixture, run_id: Uuid) -> Uuid {
    let spare = Uuid::from_u128(run_id.as_u128() + 50);
    fixture.seed_run(spare, "success", None);
    fixture.seed_terminal(spare, "live");
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET terminal_id = NULL WHERE id = '{spare}'"
    ));
    terminal_for(spare)
}

/// Moves the run's lineage to a live successor session, as a handoff does.
fn move_child(fixture: &Fixture, run_id: Uuid) {
    let session = session_for(run_id);
    let successor = Uuid::from_u128(run_id.as_u128() + 3000);
    fixture.change_binding(&format!(
        "UPDATE sessions SET status = 'expired', agent_run_id = NULL WHERE id = '{session}'"
    ));
    fixture.change_binding(&format!(
        "INSERT INTO sessions
           (id, external_id, machine_id, source, project_id, seq_num, status, agent_run_id)
         VALUES ('{successor}', 'successor-{run_id}', '60000000-0000-0000-0000-000000000001',
            'codex', '10000000-0000-0000-0000-000000000001', {}, 'active', '{run_id}')",
        successor.as_u128()
    ));
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET child_session_id = '{successor}' WHERE id = '{run_id}'"
    ));
}

#[test]
fn a_run_whose_terminal_was_rebound_after_selection_is_not_retried() {
    let fixture = Fixture::new();
    let candidate = seed_intent(&fixture, RUN);
    let spare = spare_terminal(&fixture, RUN);
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET terminal_id = '{spare}' WHERE id = '{RUN}'"
    ));
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    assert!(terminal.effects().is_empty());
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(after, before);
}

#[test]
fn a_run_selected_for_its_ended_session_whose_child_moved_on_is_not_retried() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let session = session_for(RUN);
    fixture.change_binding(&format!(
        "UPDATE sessions SET status = 'expired' WHERE id = '{session}'"
    ));
    let listed = candidates(&fixture, 100);
    let candidate = interrupted(RUN, None, None);
    move_child(&fixture, RUN);
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(listed, [candidate]);
    assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    assert!(terminal.effects().is_empty());
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(after, before);
}

#[test]
fn a_run_whose_intent_was_rewritten_after_selection_keeps_the_rewritten_intent() {
    let fixture = Fixture::new();
    let second = Uuid::from_u128(RUN.as_u128() + 1);
    let rewrites = [
        (RUN, "pending_terminal_action = 'cancel'".to_owned()),
        (
            second,
            format!("pending_terminal_reason = '{RIVAL_REASON}'"),
        ),
    ];
    let mut actual = Vec::new();
    for (run_id, rewrite) in rewrites {
        let candidate = seed_intent(&fixture, run_id);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET {rewrite}, termination_requested_at = to_timestamp(30)
             WHERE id = '{run_id}'"
        ));
        let before = stored_run(&fixture, run_id);
        let terminal = FakeTerminal::live();
        let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
        let after = stored_run(&fixture, run_id);
        actual.push((
            run_id,
            outcome,
            terminal.effects(),
            deliveries,
            before,
            after,
        ));
    }
    fixture.teardown();
    for (run_id, outcome, effects, deliveries, before, after) in actual {
        assert!(matches!(outcome, Ok(None)), "{run_id}: {outcome:?}");
        assert!(effects.is_empty(), "{run_id}: {effects:?}");
        assert!(deliveries.is_empty(), "{run_id}: {deliveries:?}");
        assert_eq!(after, before, "{run_id}");
    }
}

#[test]
fn a_run_whose_terminal_was_rebound_during_capture_keeps_its_intent() {
    let fixture = Fixture::new();
    let candidate = seed_intent(&fixture, RUN);
    let spare = spare_terminal(&fixture, RUN);
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live().meanwhile(
        &fixture,
        "capture",
        format!("UPDATE agent_runs SET terminal_id = '{spare}' WHERE id = '{RUN}'"),
    );
    let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    assert_eq!(terminal.effects(), ["capture"]);
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(after["status"], json!("running"));
    for field in [
        "pending_terminal_action",
        "pending_terminal_reason",
        "termination_requested_at",
    ] {
        assert_eq!(after[field], before[field], "{field}");
    }
}

/// Ruling 9b88e733: a moved child alone does not make a recorded intent another run's.
#[test]
fn a_run_with_a_recorded_intent_whose_child_moved_is_still_retried() {
    let fixture = Fixture::new();
    let candidate = seed_intent(&fixture, RUN);
    move_child(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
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
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    assert_eq!(deliveries, [existing_delivery(RUN, "error", "failed")]);
    assert_eq!(after["status"], json!("error"));
}

/// Retries the candidate after `change`, and asserts that the run was left untouched.
#[track_caller]
fn assert_not_retried_after(fixture: Fixture, candidate: &TerminationCandidate, change: &str) {
    fixture.change_binding(change);
    let before = stored_run(&fixture, candidate.run_id);
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(&fixture, &terminal, candidate, [3, 4], false);
    let after = stored_run(&fixture, candidate.run_id);
    fixture.teardown();
    assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    assert!(terminal.effects().is_empty());
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(after, before);
}

#[test]
fn a_run_whose_intent_was_requested_again_after_selection_is_not_retried() {
    let fixture = Fixture::new();
    let candidate = seed_intent(&fixture, RUN);
    assert_not_retried_after(
        fixture,
        &candidate,
        &format!(
            "UPDATE agent_runs SET termination_requested_at = to_timestamp(30) WHERE id = '{RUN}'"
        ),
    );
}

#[test]
fn a_run_whose_intent_was_released_after_selection_is_not_retried() {
    let fixture = Fixture::new();
    let candidate = seed_intent(&fixture, RUN);
    assert_not_retried_after(
        fixture,
        &candidate,
        &format!(
            "UPDATE agent_runs
               SET pending_terminal_action = NULL, pending_terminal_reason = NULL,
                   termination_requested_at = NULL
             WHERE id = '{RUN}'"
        ),
    );
}

#[test]
fn a_run_restarted_after_selection_is_not_retried() {
    let fixture = Fixture::new();
    let candidate = seed_intent(&fixture, RUN);
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET started_at = to_timestamp(5) WHERE id = '{RUN}'"
    ));
    let candidate = TerminationCandidate {
        started_at: stamped(5),
        ..candidate
    };
    assert_not_retried_after(
        fixture,
        &candidate,
        &format!("UPDATE agent_runs SET started_at = to_timestamp(6) WHERE id = '{RUN}'"),
    );
}

#[test]
fn a_run_requested_again_or_restarted_during_capture_is_not_ended() {
    let fixture = Fixture::new();
    let second = Uuid::from_u128(RUN.as_u128() + 1);
    let changes = [
        (RUN, "termination_requested_at = to_timestamp(30)"),
        (second, "started_at = to_timestamp(6)"),
    ];
    let mut actual = Vec::new();
    for (run_id, change) in changes {
        let candidate = seed_intent(&fixture, run_id);
        let terminal = FakeTerminal::live().meanwhile(
            &fixture,
            "capture",
            format!("UPDATE agent_runs SET {change} WHERE id = '{run_id}'"),
        );
        let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
        let after = stored_run(&fixture, run_id);
        actual.push((run_id, outcome, terminal.effects(), deliveries, after));
    }
    fixture.teardown();
    for (run_id, outcome, effects, deliveries, after) in actual {
        assert!(matches!(outcome, Ok(None)), "{run_id}: {outcome:?}");
        assert_eq!(effects, ["capture"], "{run_id}");
        assert!(deliveries.is_empty(), "{run_id}: {deliveries:?}");
        assert_eq!(after["status"], json!("running"), "{run_id}");
        assert_eq!(after["pending_terminal_action"], json!("fail"), "{run_id}");
    }
}

#[test]
fn a_run_whose_selected_intent_is_unchanged_is_retried() {
    let fixture = Fixture::new();
    let candidate = seed_intent(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    fixture.teardown();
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
    assert_eq!(terminal.effects(), ["capture", "stop"]);
    assert_eq!(deliveries, [existing_delivery(RUN, "error", "failed")]);
}

/// Detaches the run's child, leaving the run linked from its session.
fn detach_child(fixture: &Fixture, run_id: Uuid) {
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET child_session_id = NULL WHERE id = '{run_id}'"
    ));
}

/// A candidate with no child is bound to having none; a recorded intent is not bound to it.
#[test]
fn a_child_that_appears_during_capture_stops_only_a_run_selected_without_one() {
    let fixture = Fixture::new();
    let second = Uuid::from_u128(RUN.as_u128() + 1);
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    detach_child(&fixture, RUN);
    let session = session_for(RUN);
    fixture.change_binding(&format!(
        "UPDATE sessions SET status = 'expired' WHERE id = '{session}'"
    ));
    let listed = candidates(&fixture, 100);
    let linked = TerminationCandidate {
        child_session_id: None,
        ..interrupted(RUN, None, None)
    };
    let recorded = TerminationCandidate {
        child_session_id: None,
        ..seed_intent(&fixture, second)
    };
    detach_child(&fixture, second);
    let mut actual = Vec::new();
    for candidate in [&linked, &recorded] {
        let run_id = candidate.run_id;
        let terminal = FakeTerminal::live().meanwhile(
            &fixture,
            "capture",
            format!(
                "UPDATE agent_runs SET child_session_id = '{}' WHERE id = '{run_id}'",
                session_for(run_id)
            ),
        );
        let (outcome, _) = retry(&fixture, &terminal, candidate, [3, 4], false);
        actual.push((run_id, outcome, terminal.effects()));
    }
    fixture.teardown();
    assert_eq!(listed, [linked]);
    let [
        (_, linked_outcome, linked_effects),
        (_, recorded_outcome, recorded_effects),
    ] = <[_; 2]>::try_from(actual).expect("two retries");
    assert!(matches!(linked_outcome, Ok(None)), "{linked_outcome:?}");
    assert_eq!(linked_effects, ["capture"]);
    assert!(
        matches!(
            recorded_outcome,
            Ok(Some(EndedRun {
                ended_here: true,
                ..
            }))
        ),
        "{recorded_outcome:?}"
    );
    assert_eq!(recorded_effects, ["capture", "stop"]);
}

/// A lineage move leaves the old session's link to the run, so the run is selected again with
/// its live successor as its child.
#[test]
fn a_run_reselected_through_a_stale_link_after_its_child_moved_is_not_retried() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let session = session_for(RUN);
    let successor = Uuid::from_u128(RUN.as_u128() + 3000);
    fixture.change_binding(&format!(
        "UPDATE sessions SET status = 'expired' WHERE id = '{session}'"
    ));
    fixture.change_binding(&format!(
        "INSERT INTO sessions
           (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{successor}', 'successor-{RUN}', '60000000-0000-0000-0000-000000000001',
            'codex', '10000000-0000-0000-0000-000000000001', {}, 'active')",
        successor.as_u128()
    ));
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET child_session_id = '{successor}' WHERE id = '{RUN}'"
    ));
    let listed = candidates(&fixture, 100);
    let candidate = TerminationCandidate {
        child_session_id: Some(successor),
        ..interrupted(RUN, None, None)
    };
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let (outcome, deliveries) = retry(&fixture, &terminal, &candidate, [3, 4], false);
    let after = stored_run(&fixture, RUN);
    fixture.teardown();
    assert_eq!(listed, [candidate]);
    assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    assert!(terminal.effects().is_empty());
    assert!(deliveries.is_empty(), "{deliveries:?}");
    assert_eq!(after, before);
}
