//! Runs with no terminal row, which end at their timeout and only once their process is gone.

use super::*;

const PID: i32 = 4_101;
const STARTED: f64 = 1_000.0;

fn expired_with(pid: i32) -> Seed {
    Seed {
        pid: Some(pid),
        ..expired()
    }
}

/// A process that outlives SIGTERM.
fn stubborn(started: f64) -> Process {
    Process {
        ignores_sigterm: true,
        ..Process::matched(started)
    }
}

/// The signals as pid and force, without the intents committed by then.
fn sent(world: &World<'_>) -> Vec<(i32, bool)> {
    world
        .processes
        .signals()
        .into_iter()
        .map(|(pid, force, _)| (pid, force))
        .collect()
}

#[test]
fn an_expired_run_without_a_process_times_out_and_signals_nothing() {
    fixture(async |world| {
        let none = world.run(1, expired()).await;
        let exited = world.run(2, expired_with(PID)).await;
        let young = world.run(3, healthy()).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![none, exited]);
        for run in [none, exited] {
            let stored = world.stored(run).await;
            assert_eq!(
                (stored.status.as_str(), stored.error.as_deref()),
                ("timeout", Some(TIMED_OUT))
            );
        }
        assert_eq!(world.status(young).await, "running");
        assert!(world.processes.signals().is_empty());
    });
}

#[test]
fn an_expired_run_whose_process_is_not_proven_its_own_is_left_alone() {
    fixture(async |world| {
        let control = world.control().await;
        let mismatched = world.run(1, expired_with(4_111)).await;
        let unverifiable = world.run(2, expired_with(4_112)).await;
        let childless = Seed {
            child_messages: None,
            ..expired_with(4_113)
        };
        let childless = world.run(3, childless).await;
        for (pid, process) in [
            (4_111, Process::new(ProcessIdentity::Mismatched)),
            (4_112, Process::new(ProcessIdentity::Unverifiable)),
            (4_113, Process::matched(STARTED)),
        ] {
            world.processes.put(pid, process);
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![control]);
        for run in [mismatched, unverifiable, childless] {
            assert_eq!(world.status(run).await, "running");
        }
        assert!(world.processes.signals().is_empty());
    });
}

#[test]
fn an_expired_runs_own_process_is_signalled_once_its_intent_is_committed() {
    fixture(async |world| {
        let run = world.run(1, expired_with(PID)).await;
        world.processes.put(PID, Process::matched(STARTED));

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![run]);
        assert_eq!(
            world.processes.signals(),
            vec![(PID, false, Some("timeout".to_owned()))]
        );
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error.as_deref()),
            ("timeout", Some(TIMED_OUT))
        );
    });
}

#[test]
fn a_process_that_ignores_sigterm_is_killed_by_a_later_pass() {
    fixture(async |world| {
        let run = world.run(1, expired_with(PID)).await;
        world.processes.put(PID, stubborn(STARTED));
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let kept = world.stored(run).await;
        let signalled = sent(world);
        let second = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty());
        assert_eq!(
            (kept.status.as_str(), kept.action.as_deref()),
            ("running", Some("timeout"))
        );
        assert_eq!(signalled, vec![(PID, false)]);
        assert_eq!(second.ended, vec![run]);
        assert_eq!(sent(world), vec![(PID, false), (PID, true)]);
        assert_eq!(world.status(run).await, "timeout");
    });
}

/// Only the process this sweep asked to stop is killed. One that started later was never
/// asked.
#[test]
fn a_process_that_replaced_the_signalled_one_is_not_killed() {
    fixture(async |world| {
        world.run(1, expired_with(PID)).await;
        world.processes.put(PID, stubborn(STARTED));
        let mut sweep = UnhealthySweep::default();

        world.pass(&mut sweep).await;
        world.processes.put(PID, stubborn(STARTED + 60.0));
        world.pass(&mut sweep).await;

        let sent = sent(world);
        assert_eq!(sent.first(), Some(&(PID, false)));
        assert!(sent.iter().all(|(_, force)| !force), "{sent:?}");
    });
}

/// A restarted daemon has lost the record of its SIGTERM, and finds the intent it stored as
/// it would another owner's.
#[test]
fn a_sweep_that_lost_its_record_asks_again_before_it_kills() {
    fixture(async |world| {
        let run = world.run(1, expired_with(PID)).await;
        world.processes.put(PID, stubborn(STARTED));
        world.pass(&mut UnhealthySweep::default()).await;
        let mut restarted = UnhealthySweep::default();

        let mut counts = Vec::new();
        for _ in 0..3 {
            let pass = world.pass(&mut restarted).await;
            counts.push((pass.ended, sent(world).len()));
        }

        assert_eq!(counts, vec![(vec![], 1), (vec![], 2), (vec![run], 3)]);
        assert_eq!(sent(world), vec![(PID, false), (PID, false), (PID, true)]);
    });
}

#[test]
fn a_pid_that_changes_hands_after_its_identity_is_read_is_not_signalled() {
    fixture(async |world| {
        let control = world.control().await;
        world.run(1, expired_with(PID)).await;
        let process = Process {
            replaced_after_read: true,
            ..Process::matched(STARTED)
        };
        world.processes.put(PID, process);

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert!(pass.ended.contains(&control));
        assert!(world.processes.signals().is_empty());
    });
}

#[test]
fn a_run_ended_while_the_sweep_waits_for_it_is_not_signalled() {
    fixture(async |world| {
        let run = world.run(1, expired_with(PID)).await;
        world.processes.put(PID, Process::matched(STARTED));

        let (pass, waited) = world
            .pass_against(
                &mut UnhealthySweep::default(),
                run,
                settle_run(run, "success"),
            )
            .await;

        assert!(waited);
        assert!(pass.ended.is_empty());
        assert_eq!(world.status(run).await, "success");
        assert!(world.processes.signals().is_empty());
    });
}

#[test]
fn a_run_with_nothing_but_an_exited_process_is_left_alone() {
    fixture(async |world| {
        let control = world.control().await;
        let seed = Seed {
            pid: Some(PID),
            ..healthy()
        };
        let run = world.run(1, seed).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![control]);
        let stored = world.stored(run).await;
        assert_eq!((stored.status.as_str(), stored.action), ("running", None));
    });
}
