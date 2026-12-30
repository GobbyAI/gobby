//! Runs that already hold a termination intent: the first pass leaves them to the intent's
//! owner, and a later one carries out what is stored.

use super::*;

/// Store an intent as another owner would have, some time ago.
async fn intend(world: &World<'_>, run: Uuid, action: Option<&str>) {
    let (action, reason) = action.map_or_else(
        || ("NULL".to_owned(), "NULL"),
        |action| (format!("'{action}'"), "'the stored reason'"),
    );
    execute(
        world.pool,
        &format!(
            "UPDATE agent_runs
             SET pending_terminal_action = {action}, pending_terminal_reason = {reason},
                 termination_requested_at = '2026-12-01 00:00:00+00'
             WHERE id = '{run}'"
        ),
    )
    .await;
}

/// Whether the sweep stored the intent or found one that names no attempt, the first attempt it
/// tries to stop is the only one the intent is for.
#[test]
fn a_cut_short_stop_leaves_a_replacement() {
    fixture(async |world| {
        let own = world.run(1, expired()).await;
        let found = world.run(2, healthy()).await;
        let mut panes = Vec::new();
        for run in [own, found] {
            let pane = Pane::new(Presence::Here).refusing_to_stop();
            panes.push(world.terminal(run, pane).await);
        }
        intend(world, found, Some("cancel")).await;
        let mut sweep = UnhealthySweep::default();

        world.pass(&mut sweep).await;
        world.pass(&mut sweep).await;
        let tried = [panes[0].stops(), panes[1].stops()];
        let kept = [
            world.stored(own).await.action,
            world.stored(found).await.action,
        ];
        // The replacement has no timeout left to exceed, so only the stored intent could end it.
        execute(
            world.pool,
            &format!(
                "UPDATE terminals SET attempt_generation = attempt_generation + 1
                 WHERE id IN ('{}', '{}');
                 UPDATE agent_runs SET timeout_seconds = NULL WHERE id = '{own}'",
                terminal_of(own),
                terminal_of(found)
            ),
        )
        .await;
        for pane in &panes {
            pane.refuse_stop(false);
        }
        let replaced = world.pass(&mut sweep).await;
        let later = world.pass(&mut sweep).await;

        assert_eq!(tried, [2, 1]);
        assert_eq!(
            kept,
            [Some("timeout".to_owned()), Some("cancel".to_owned())]
        );
        assert!(replaced.ended.is_empty() && later.ended.is_empty());
        assert_eq!([panes[0].stops(), panes[1].stops()], tried);
        for run in [own, found] {
            let stored = world.stored(run).await;
            assert_eq!((stored.status.as_str(), stored.action), ("running", None));
            assert_eq!(world.terminal_state(run).await, "live");
        }
    });
}

/// The sweep asks the host nothing about a terminal that is not proven to be the run's own, so
/// one that becomes its own meanwhile adds no output to the run. One that leaves the run while
/// it is captured is not stopped.
#[test]
fn a_terminal_of_another_owner_is_not_stopped() {
    fixture(async |world| {
        let own = world.run(1, expired()).await;
        let found = world.run(2, healthy()).await;
        let lost = world.run(3, expired()).await;
        let owned_by = |run: Uuid, owner: &str| {
            let terminal = terminal_of(run);
            format!("UPDATE terminals SET agent_run_id = {owner} WHERE id = '{terminal}'")
        };
        let gained = Pane::new(Presence::Here).meanwhile(owned_by(own, &format!("'{own}'")));
        let taken = Pane::new(Presence::Here).meanwhile(owned_by(lost, "NULL"));
        let panes = [
            world.terminal(own, gained).await,
            world.terminal(found, Pane::new(Presence::Here)).await,
            world.terminal(lost, taken).await,
        ];
        for run in [own, found] {
            execute(world.pool, &owned_by(run, "NULL")).await;
        }
        intend(world, found, Some("cancel")).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let second = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty() && second.ended.is_empty());
        assert_eq!(
            panes.map(|pane| pane.effects()),
            [vec![], vec![], vec!["capture"]]
        );
        let mut left = Vec::new();
        for run in [own, found, lost] {
            let stored = world.stored(run).await;
            left.push((stored.status, stored.action));
        }
        assert_eq!(
            left,
            [
                ("running".to_owned(), None),
                ("running".to_owned(), Some("cancel".to_owned())),
                ("running".to_owned(), None)
            ]
        );
    });
}

#[test]
fn a_stored_intent_is_left_for_one_pass_and_then_carried_out() {
    fixture(async |world| {
        let control = world.control().await;
        let dead = world.run(1, healthy()).await;
        let late = world.run(2, expired()).await;
        let live = world.run(3, healthy()).await;
        let mut panes = Vec::new();
        for (run, presence, action) in [
            (dead, Presence::Gone, "cancel"),
            (late, Presence::Here, "fail"),
            (live, Presence::Here, "timeout"),
        ] {
            panes.push(world.terminal(run, Pane::new(presence)).await);
            intend(world, run, Some(action)).await;
        }
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let untouched = panes.iter().all(|pane| pane.effects().is_empty());
        let mut statuses = Vec::new();
        for run in [dead, late, live] {
            statuses.push(world.status(run).await);
        }
        let second = world.pass(&mut sweep).await;

        assert_eq!(first.ended, vec![control]);
        assert!(untouched);
        assert_eq!(statuses, ["running"; 3]);
        assert_eq!(second.ended, vec![dead, late, live]);
        let cancelled = world.stored(dead).await;
        assert_eq!(
            (
                cancelled.status.as_str(),
                cancelled.error,
                cancelled.terminal_reason.as_deref()
            ),
            ("cancelled", None, Some("the stored reason"))
        );
        for (run, status) in [(late, "error"), (live, "timeout")] {
            let stored = world.stored(run).await;
            assert_eq!(
                (stored.status.as_str(), stored.error),
                (status, Some(with_tail("the stored reason", OUTPUT)))
            );
        }
        assert_eq!([panes[1].stops(), panes[2].stops()], [1, 1]);
        // The session-end port is only for runs that nobody has begun to end.
        assert_eq!(world.asked(), vec![(control, false)]);
    });
}

/// The stored intent is reason enough by itself, since a run whose intent lost its owner may
/// have no timeout to wait for. Only a process that is not proven the run's own holds it back.
#[test]
fn a_stored_intent_is_carried_out_without_a_terminal_or_a_timeout() {
    fixture(async |world| {
        let control = world.control().await;
        let with_pid = |pid| Seed { pid, ..healthy() };
        let none = world.run(1, with_pid(None)).await;
        let gone = world.run(2, with_pid(Some(4_101))).await;
        let matched = world.run(3, with_pid(Some(4_102))).await;
        let unverifiable = world.run(4, with_pid(Some(4_103))).await;
        world.processes.put(4_102, Process::matched(1.0));
        world
            .processes
            .put(4_103, Process::new(ProcessIdentity::Unverifiable));
        for (run, action) in [
            (none, "cancel"),
            (gone, "fail"),
            (matched, "timeout"),
            (unverifiable, "fail"),
        ] {
            intend(world, run, Some(action)).await;
        }
        let before = world.stored(unverifiable).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let early_signals = world.processes.signals();
        let second = world.pass(&mut sweep).await;

        assert_eq!(first.ended, vec![control]);
        assert!(early_signals.is_empty());
        assert_eq!(second.ended, vec![none, gone, matched]);
        assert_eq!(
            world.processes.signals(),
            vec![(4_102, false, Some("timeout".to_owned()))]
        );
        let reason = Some("the stored reason");
        for (run, status, error, terminal_reason) in [
            (none, "cancelled", None, reason),
            (gone, "error", reason, None),
            (matched, "timeout", reason, None),
        ] {
            let stored = world.stored(run).await;
            assert_eq!(
                (
                    stored.status.as_str(),
                    stored.error.as_deref(),
                    stored.terminal_reason.as_deref()
                ),
                (status, error, terminal_reason)
            );
        }
        let left = world.stored(unverifiable).await;
        assert_eq!(
            (left.status.as_str(), left.action, left.requested_at),
            ("running", before.action, before.requested_at)
        );
    });
}

/// Host reconciliation can settle the terminal row before this sweep sees the run. Such a run
/// still has a terminal, so its process is not the sweep's to signal.
#[test]
fn a_run_whose_terminal_row_already_exited_still_ends() {
    fixture(async |world| {
        let with_pid = |pid| Seed {
            pid: Some(pid),
            ..healthy()
        };
        let died = world.run(1, with_pid(4_101)).await;
        let cancelled = world.run(2, with_pid(4_102)).await;
        for (run, pid) in [(died, 4_101), (cancelled, 4_102)] {
            world.processes.put(pid, Process::matched(1.0));
            world.terminal(run, Pane::new(Presence::Gone)).await;
            execute(
                world.pool,
                &format!(
                    "UPDATE terminals SET state = 'exited' WHERE id = '{}'",
                    terminal_of(run)
                ),
            )
            .await;
        }
        intend(world, cancelled, Some("cancel")).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let waiting = world.status(cancelled).await;
        let second = world.pass(&mut sweep).await;

        assert_eq!(first.ended, vec![died]);
        assert_eq!(waiting, "running");
        assert_eq!(second.ended, vec![cancelled]);
        let stored = world.stored(died).await;
        assert_eq!(
            (stored.status.as_str(), stored.error),
            ("error", ended_for(DIED))
        );
        assert_eq!(world.status(cancelled).await, "cancelled");
        assert!(world.processes.signals().is_empty());
    });
}

#[test]
fn a_stored_completion_ends_as_a_success_without_the_session_end_port() {
    fixture(async |world| {
        let run = world.run(1, healthy()).await;
        world.terminal(run, Pane::new(Presence::Gone)).await;
        intend(world, run, Some("complete")).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let second = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty());
        assert_eq!(second.ended, vec![run]);
        let stored = world.stored(run).await;
        assert_eq!((stored.status.as_str(), stored.error), ("success", None));
        assert!(world.asked().is_empty());
    });
}

#[test]
fn a_recovery_protected_run_is_left_alone_whatever_its_intent() {
    fixture(async |world| {
        let control = world.control().await;
        let protected = Seed {
            metadata: Some(r#"{"reconciliation_pending": true}"#),
            ..expired()
        };
        let run = world.run(1, protected).await;
        let pane = world.terminal(run, Pane::new(Presence::Here)).await;
        intend(world, run, Some("fail")).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let second = world.pass(&mut sweep).await;

        assert_eq!(first.ended, vec![control]);
        assert!(second.ended.is_empty());
        assert_eq!(world.status(run).await, "running");
        assert!(pane.effects().is_empty());
    });
}

/// The pid belongs to somebody else by now, whatever was decided about the run.
#[test]
fn a_stored_intent_does_not_signal_a_process_that_is_not_the_runs() {
    fixture(async |world| {
        let control = world.control().await;
        let seed = Seed {
            pid: Some(4_101),
            ..healthy()
        };
        let run = world.run(1, seed).await;
        world
            .processes
            .put(4_101, Process::new(ProcessIdentity::Mismatched));
        intend(world, run, Some("cancel")).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let second = world.pass(&mut sweep).await;

        assert_eq!(first.ended, vec![control]);
        assert!(second.ended.is_empty());
        assert_eq!(world.status(run).await, "running");
        assert!(world.processes.signals().is_empty());
    });
}

/// A newer request time means that an owner is at work, so the wait starts again.
#[test]
fn an_intent_whose_request_time_moved_is_left_for_another_pass() {
    fixture(async |world| {
        let run = world.run(1, expired()).await;
        let pane = world.terminal(run, Pane::new(Presence::Here)).await;
        intend(world, run, Some("cancel")).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        execute(
            world.pool,
            &format!(
                "UPDATE agent_runs SET termination_requested_at = '2026-12-01 00:01:00+00'
                 WHERE id = '{run}'"
            ),
        )
        .await;
        let second = world.pass(&mut sweep).await;
        let stops = pane.stops();
        let third = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty() && second.ended.is_empty());
        assert_eq!(stops, 0);
        assert_eq!(third.ended, vec![run]);
        assert_eq!(world.status(run).await, "cancelled");
    });
}

#[test]
fn a_request_without_an_action_gets_the_sweeps_own_on_the_later_pass() {
    fixture(async |world| {
        let run = world.run(1, expired()).await;
        world.terminal(run, Pane::new(Presence::Here)).await;
        intend(world, run, None).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let second = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty());
        assert_eq!(second.ended, vec![run]);
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error),
            ("timeout", ended_for(TIMED_OUT))
        );
    });
}

/// The owner of the intent ends the run while the sweep waits to take it over.
#[test]
fn a_takeover_that_loses_to_the_owner_gives_one_ending_and_no_stop() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, expired()).await;
        let pane = world.terminal(run, Pane::new(Presence::Here)).await;
        intend(world, run, Some("fail")).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let (second, waited) = world
            .pass_against(&mut sweep, run, settle_run(run, "cancelled"))
            .await;

        assert_eq!(first.ended, vec![control]);
        assert!(waited);
        assert!(second.ended.is_empty());
        let stored = world.stored(run).await;
        assert_eq!((stored.status.as_str(), stored.error), ("cancelled", None));
        assert_eq!(pane.stops(), 0);
    });
}

/// Python keeps the request time when it stores another action, so the time does not prove
/// that the action is the one selected. The stored one is read again under the run's lock.
#[test]
fn a_takeover_carries_out_the_action_stored_when_it_locks_the_run() {
    fixture(async |world| {
        let run = world.run(1, expired()).await;
        world.terminal(run, Pane::new(Presence::Here)).await;
        intend(world, run, Some("fail")).await;
        let mut sweep = UnhealthySweep::default();

        world.pass(&mut sweep).await;
        let change = format!(
            "UPDATE agent_runs
             SET pending_terminal_action = 'cancel', pending_terminal_reason = 'the newer reason'
             WHERE id = '{run}'"
        );
        let (second, waited) = world.pass_against(&mut sweep, run, change).await;

        assert!(waited);
        assert_eq!(second.ended, vec![run]);
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.terminal_reason.as_deref()),
            ("cancelled", Some("the newer reason"))
        );
    });
}
