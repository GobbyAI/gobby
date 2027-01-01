//! Runs with a terminal row: which ones end, with what status and text, and which are left.

use super::*;

const SNAPSHOT_AND_CAPTURE: [&str; 2] = ["capture", "capture"];
const SNAPSHOT_CAPTURE_AND_STOP: [&str; 3] = ["capture", "capture", "stop"];

#[test]
fn a_run_with_a_dead_terminal_ends_as_an_error() {
    fixture(async |world| {
        let run = world.run(1, healthy()).await;
        let pane = world.terminal(run, Pane::new(Presence::Gone)).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![run]);
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error),
            ("error", ended_for(DIED))
        );
        assert_eq!(pane.effects(), SNAPSHOT_AND_CAPTURE);
        assert_eq!(world.terminal_state(run).await, "exited");
    });
}

/// A held terminal's spawn is still in doubt, so its death proves nothing yet: the run is left
/// for a later pass, while a run whose terminal is not held still ends.
#[test]
fn a_run_whose_dead_terminal_is_held_gets_no_dead_terminal_end() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, healthy()).await;
        world.terminal(run, Pane::new(Presence::Gone)).await;

        let pass = world
            .pass_holding(&mut UnhealthySweep::default(), &[terminal_of(run)])
            .await;

        assert_eq!(pass.ended, vec![control]);
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error, stored.action),
            ("running", None, None)
        );
        assert_eq!(world.terminal_state(run).await, "live");
    });
}

/// F1 (sec-23402-5140): the daemon asks about its terminals before the pass reads its runs, so
/// a run whose dead terminal came after that read was never asked about. Its spawn may still
/// be in doubt, so it is left that pass, as a held one is. The next pass, which asked about
/// it and holds nothing, ends it.
#[test]
fn a_run_whose_dead_terminal_the_pass_never_asked_about_is_left() {
    fixture(async |world| {
        let control = world.control().await;
        let asked = world.active_terminals().await;
        let run = world.run(1, healthy()).await;
        world.terminal(run, Pane::new(Presence::Gone)).await;
        let mut sweep = UnhealthySweep::default();

        let pass = world.pass_checking(&mut sweep, &[], &asked).await;

        assert_eq!(pass.ended, vec![control], "only the asked terminal ends");
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error, stored.action),
            ("running", None, None)
        );
        assert_eq!(world.terminal_state(run).await, "live");

        let pass = world.pass(&mut sweep).await;

        assert_eq!(pass.ended, vec![run], "asked and not held, it ends");
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error),
            ("error", ended_for(DIED))
        );
        assert_eq!(world.terminal_state(run).await, "exited");
    });
}

/// R1 (sec-23402-5140-R1): a terminal the pass never asked about may belong to a spawn still in
/// doubt, so it is held on every path, not only the dead-terminal one. A run on such a
/// terminal still ends on its own verdict (its process exited, or its timeout passed), but
/// that terminal's row is never exited. The control, the same run on a terminal the pass
/// asked about, has its row exited.
#[test]
fn a_run_that_ends_on_a_terminal_the_pass_never_asked_about_leaves_its_row_live() {
    fixture(async |world| {
        let with_pid = |pid| Seed {
            pid: Some(pid),
            ..healthy()
        };
        let unasked_exited = world.run(1, with_pid(4_101)).await;
        let unasked_expired = world.run(2, expired()).await;
        let asked_exited = world.run(3, with_pid(4_103)).await;
        for run in [unasked_exited, unasked_expired, asked_exited] {
            world.terminal(run, Pane::new(Presence::Here)).await;
        }

        let pass = world
            .pass_checking(
                &mut UnhealthySweep::default(),
                &[],
                &[terminal_of(asked_exited)],
            )
            .await;

        assert_eq!(
            pass.ended,
            vec![unasked_exited, unasked_expired, asked_exited]
        );
        for (run, status, reason) in [
            (unasked_exited, "error", "PID 4101 exited unexpectedly"),
            (unasked_expired, "timeout", TIMED_OUT),
            (asked_exited, "error", "PID 4103 exited unexpectedly"),
        ] {
            let stored = world.stored(run).await;
            assert_eq!(
                (stored.status.as_str(), stored.error),
                (status, ended_for(reason))
            );
        }
        assert_eq!(world.terminal_state(unasked_exited).await, "live");
        assert_eq!(world.terminal_state(unasked_expired).await, "live");
        assert_eq!(world.terminal_state(asked_exited).await, "exited");
    });
}

#[test]
fn a_run_past_its_own_timeout_is_stopped_and_times_out() {
    fixture(async |world| {
        let whole = world.run(1, expired()).await;
        let fraction = Seed {
            timeout: Some(1.5),
            ..healthy()
        };
        let fraction = world.run(2, fraction).await;
        let young = Seed {
            timeout: Some(10_000.0),
            ..healthy()
        };
        let young = world.run(3, young).await;
        let mut panes = Vec::new();
        for run in [whole, fraction, young] {
            panes.push(world.terminal(run, Pane::new(Presence::Here)).await);
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![whole, fraction]);
        for (run, reason) in [
            (whole, TIMED_OUT),
            (fraction, "Agent exceeded 1.5s timeout"),
        ] {
            let stored = world.stored(run).await;
            assert_eq!(
                (stored.status.as_str(), stored.error),
                ("timeout", ended_for(reason))
            );
        }
        assert_eq!(panes[0].effects(), SNAPSHOT_CAPTURE_AND_STOP);
        assert_eq!(world.status(young).await, "running");
        assert!(panes[2].effects().is_empty());
    });
}

/// Output with every counter at zero is a fault in accounting, so it is an error. Without
/// output the timeout stands.
#[test]
fn an_expired_run_with_output_and_no_counters_ends_as_a_stall() {
    fixture(async |world| {
        let silent_child = || Seed {
            child_messages: Some(0),
            ..expired()
        };
        let stalled = world.run(1, silent_child()).await;
        let blank = world.run(2, silent_child()).await;
        execute(
            world.pool,
            &format!(
                "UPDATE agent_runs SET model = 'synthetic-model', agent_name = 'synthetic-agent'
                 WHERE id = '{stalled}'"
            ),
        )
        .await;
        world.terminal(stalled, Pane::new(Presence::Here)).await;
        let quiet = Pane::new(Presence::Here).showing(Some(""));
        world.terminal(blank, quiet).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![stalled, blank]);
        let stored = world.stored(stalled).await;
        let error = stored.error.expect("stall error");
        let (lead, rest) = error.split_once("s (").expect("an age");
        let (lead, age) = lead.rsplit_once(' ').expect("an age");
        assert_eq!(stored.status, "error");
        assert_eq!(
            lead,
            "Provider bootstrap/accounting stall: terminal output was visible but Gobby session \
             accounting stayed at zero after"
        );
        let age: u32 = age.parse().expect("a whole number of seconds");
        assert!((150..=180).contains(&age), "{age}");
        let details = format!(
            "provider={PROVIDER}, model=synthetic-model, agent=synthetic-agent, \
             run_id={stalled}, child_session_id={}, terminal_id={}, pid=none, \
             context_injected=False, message_count=0, turn_count=0, tool_call_count=0, \
             transcript_path=missing, transcript_processed=False, \
             session_created_at=2026-12-01 00:00:00+00:00, \
             session_updated_at=2026-12-02 00:00:00+00:00)",
            child_of(stalled),
            terminal_of(stalled),
        );
        assert_eq!(rest, with_tail(&with_snapshot(&details, OUTPUT), OUTPUT));
        let stored = world.stored(blank).await;
        assert_eq!(
            (stored.status.as_str(), stored.error.as_deref()),
            ("timeout", Some(TIMED_OUT))
        );
    });
}

#[test]
fn a_live_terminal_without_the_runs_process_is_stopped_and_nothing_is_signalled() {
    fixture(async |world| {
        let with_pid = |pid| Seed {
            pid: Some(pid),
            ..healthy()
        };
        let exited = world.run(1, with_pid(4_101)).await;
        let mismatched = world.run(2, with_pid(4_102)).await;
        world
            .processes
            .put(4_102, Process::new(ProcessIdentity::Mismatched));
        let mut panes = Vec::new();
        for run in [exited, mismatched] {
            panes.push(world.terminal(run, Pane::new(Presence::Here)).await);
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![exited, mismatched]);
        for (run, reason) in [
            (exited, "PID 4101 exited unexpectedly"),
            (mismatched, "PID 4102 no longer matches agent identity"),
        ] {
            let stored = world.stored(run).await;
            assert_eq!(
                (stored.status.as_str(), stored.error),
                ("error", ended_for(reason))
            );
        }
        for pane in panes {
            assert_eq!(pane.effects(), SNAPSHOT_CAPTURE_AND_STOP);
        }
        assert!(world.processes.signals().is_empty());
    });
}

/// The last of these is difference D5: with the parent's session in place of the missing
/// child's, the process would read as another's.
#[test]
fn a_live_terminal_whose_process_is_not_proven_wrong_is_left_alone() {
    fixture(async |world| {
        let control = world.control().await;
        let matched = Process::matched(1.0);
        let unverifiable = Process::new(ProcessIdentity::Unverifiable);
        let other = Process::new(ProcessIdentity::Mismatched);
        let cases = [
            (None, Some(3), None),
            (Some(4_101), Some(3), Some(matched)),
            (Some(4_102), Some(3), Some(unverifiable)),
            (Some(4_103), None, Some(other)),
        ];
        let mut left = Vec::new();
        for (n, (pid, child_messages, process)) in (1..).zip(cases) {
            let seed = Seed {
                pid,
                child_messages,
                ..healthy()
            };
            let run = world.run(n, seed).await;
            if let (Some(pid), Some(process)) = (pid, process) {
                world.processes.put(pid, process);
            }
            left.push((run, world.terminal(run, Pane::new(Presence::Here)).await));
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![control]);
        for (run, pane) in left {
            assert_eq!(world.status(run).await, "running");
            assert!(pane.effects().is_empty());
        }
    });
}

#[test]
fn recovery_state_keeps_a_run_from_the_sweep() {
    fixture(async |world| {
        let metadata = [
            r#"{"reconciliation_pending": true}"#,
            r#"{"daemon_stop_resume_phase": "prepared"}"#,
            r#"{"daemon_stop_resume_phase": "launch_requested"}"#,
            r#"{"daemon_stop_resume_phase": "runtime_persisted"}"#,
            r#"{"reconciliation_pending": "true"}"#,
            r#"{"daemon_stop_resume_phase": "finalized"}"#,
        ];
        let mut runs = Vec::new();
        for (n, metadata) in (1..).zip(metadata) {
            let seed = Seed {
                metadata: Some(metadata),
                ..expired()
            };
            let run = world.run(n, seed).await;
            world.terminal(run, Pane::new(Presence::Gone)).await;
            runs.push(run);
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, runs[4..]);
        for run in &runs[..4] {
            assert_eq!(world.status(*run).await, "running");
        }
    });
}

#[test]
fn a_closed_task_keeps_its_run_unless_the_run_is_interactive() {
    fixture(async |world| {
        let [closed, open] = [Uuid::from_u128(401), Uuid::from_u128(402)];
        execute(
            world.pool,
            &format!(
                "INSERT INTO tasks (id, project_id, title, seq_num, closed_at, closed_reason) VALUES
                   ('{closed}', '{PROJECT}', 'Synthetic closed task', 1, now(), 'synthetic'),
                   ('{open}', '{PROJECT}', 'Synthetic open task', 2, NULL, NULL)"
            ),
        )
        .await;
        let interactive = Some(r#"{"execution_mode": "interactive"}"#);
        let mut runs = Vec::new();
        for (n, (task, metadata)) in
            (1..).zip([(closed, None), (closed, interactive), (open, None)])
        {
            let seed = Seed {
                task: Some(task),
                metadata,
                ..healthy()
            };
            let run = world.run(n, seed).await;
            world.terminal(run, Pane::new(Presence::Gone)).await;
            runs.push(run);
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, runs[1..]);
        assert_eq!(world.status(runs[0]).await, "running");
    });
}

#[test]
fn another_machines_run_is_never_touched() {
    fixture(async |world| {
        let control = world.control().await;
        let elsewhere = Seed {
            machine: OTHER_MACHINE,
            ..expired()
        };
        let foreign = world.run(1, elsewhere).await;
        let pane = world.terminal(foreign, Pane::new(Presence::Here)).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![control]);
        assert_eq!(world.status(foreign).await, "running");
        assert!(pane.effects().is_empty());
    });
}

/// The error keeps the last 2000 characters, not bytes, of the terminal's last 50 lines.
#[test]
fn the_error_keeps_the_end_of_the_last_fifty_lines() {
    fixture(async |world| {
        let wide: Vec<String> = (0..60)
            .map(|n| format!("{n:02} {}", "é".repeat(60)))
            .collect();
        let narrow: Vec<String> = (0..60).map(|n| format!("row {n:02}")).collect();
        let characters: Vec<char> = wide[10..].join("\n").chars().collect();
        let wide_snapshot: String = characters[characters.len() - 2_000..].iter().collect();
        let cases = [(&wide, wide_snapshot), (&narrow, narrow[10..].join("\n"))];
        let mut runs = Vec::new();
        for (n, (lines, _)) in (1..).zip(&cases) {
            let run = world.run(n, healthy()).await;
            let pane = Pane::new(Presence::Gone).showing(Some(&lines.join("\n")));
            world.terminal(run, pane).await;
            runs.push(run);
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, runs);
        for (run, (lines, snapshot)) in runs.into_iter().zip(cases) {
            assert_eq!(
                world.stored(run).await.error,
                Some(with_tail(
                    &with_snapshot(DIED, &snapshot),
                    &lines[40..].join("\n")
                ))
            );
        }
    });
}

#[test]
fn one_runs_failure_does_not_keep_the_next_from_ending() {
    fixture(async |world| {
        let stuck = world.run(1, expired()).await;
        let pane = Pane::new(Presence::Here).refusing_to_stop();
        world.terminal(stuck, pane).await;
        let control = world.control().await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![control]);
        let failed: Vec<Uuid> = pass.failed.iter().map(|(run, _)| *run).collect();
        assert_eq!(failed, vec![stuck]);
        assert_eq!(world.status(stuck).await, "running");
    });
}

#[test]
fn a_host_that_does_not_answer_gives_no_verdict_on_a_terminal() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, healthy()).await;
        let pane = world.terminal(run, Pane::new(Presence::Silent)).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!((pass.ended, pass.unanswered), (vec![control], vec![run]));
        let stored = world.stored(run).await;
        assert_eq!((stored.status.as_str(), stored.action), ("running", None));
        assert!(pane.effects().is_empty());
    });
}

/// The host shows nothing, but the terminal's process group proves the stop.
#[test]
fn an_expired_run_times_out_on_a_proven_stop_without_the_hosts_output() {
    fixture(async |world| {
        let run = world.run(1, expired()).await;
        let pane = Pane::new(Presence::Here).showing(None);
        let pane = world.terminal(run, pane).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![run]);
        let stored = world.stored(run).await;
        assert_eq!(stored.status, "timeout");
        assert_eq!(
            stored.error,
            Some(with_tail(
                TIMED_OUT,
                "[capture failed: synthetic_host_failure]"
            ))
        );
        assert_eq!(pane.stops(), 1);
    });
}

#[test]
fn an_expired_run_whose_host_is_silent_keeps_its_intent_until_a_stop_is_proven() {
    fixture(async |world| {
        let run = world.run(1, expired()).await;
        let pane = Pane::new(Presence::Silent).showing(None);
        let pane = world.terminal(run, pane).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let kept = world.stored(run).await;
        pane.set(Presence::Here);
        let second = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty());
        assert_eq!(
            (kept.status.as_str(), kept.action.as_deref()),
            ("running", Some("timeout"))
        );
        assert_eq!(second.ended, vec![run]);
        assert_eq!(world.status(run).await, "timeout");
        assert_eq!(pane.stops(), 1);
    });
}

/// The request time binds the stop to one intent, so a retry keeps it. The output captured
/// while the host still answered is the only record of what the agent did.
#[test]
fn a_retried_stop_keeps_the_request_time_and_the_first_good_capture() {
    fixture(async |world| {
        let run = world.run(1, expired()).await;
        let pane = Pane::new(Presence::Here).refusing_to_stop();
        let pane = world.terminal(run, pane).await;
        let mut sweep = UnhealthySweep::default();
        let kept = |stored: &Stored| {
            stored
                .result
                .as_deref()
                .is_some_and(|result| result.contains(OUTPUT))
        };

        world.pass(&mut sweep).await;
        let first = world.stored(run).await;
        pane.show(None);
        world.pass(&mut sweep).await;
        let second = world.stored(run).await;
        let stops = pane.stops();
        pane.refuse_stop(false);
        let last = world.pass(&mut sweep).await;
        let ended = world.stored(run).await;

        assert_eq!(first.action.as_deref(), Some("timeout"));
        assert!(first.requested_at.is_some());
        assert_eq!(
            (second.status.as_str(), second.requested_at),
            ("running", first.requested_at)
        );
        assert_eq!(stops, 2);
        assert_eq!(last.ended, vec![run]);
        assert_eq!(ended.status, "timeout");
        assert_eq!([kept(&first), kept(&second), kept(&ended)], [true; 3]);
    });
}

/// The first capture runs before the run is locked, so a change made during it is one that
/// the recheck under the lock has to find.
#[test]
fn a_run_that_changes_before_it_is_locked_is_not_stopped() {
    fixture(async |world| {
        let control = world.control().await;
        let [ended, attempt, pid, restarted] = [1, 2, 3, 4].map(run_id);
        let changes = [
            settle_run(ended, "success"),
            format!(
                "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
                terminal_of(attempt)
            ),
            format!("UPDATE agent_runs SET pid = 4242 WHERE id = '{pid}'"),
            format!("UPDATE agent_runs SET started_at = now() WHERE id = '{restarted}'"),
        ];
        let mut panes = Vec::new();
        for (n, change) in (1..).zip(changes) {
            let run = world.run(n, expired()).await;
            let pane = Pane::new(Presence::Here).meanwhile(change);
            panes.push(world.terminal(run, pane).await);
        }

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![control]);
        assert_eq!(world.status(ended).await, "success");
        for run in [attempt, pid, restarted] {
            let stored = world.stored(run).await;
            assert_eq!((stored.status.as_str(), stored.action), ("running", None));
        }
        for pane in panes {
            assert_eq!(pane.effects(), ["capture"]);
        }
    });
}

/// A stored intent can name the attempt it is for. The sweep carries it out on that attempt, and
/// withdraws it from a later one, which is healthy.
#[test]
fn a_stored_intent_is_carried_out_only_on_the_attempt_it_names() {
    fixture(async |world| {
        let [same, replaced] = [1, 2].map(run_id);
        let mut panes = Vec::new();
        for n in [1, 2] {
            let run = world.run(n, healthy()).await;
            panes.push(world.terminal(run, Pane::new(Presence::Here)).await);
            let intent = format!(
                "UPDATE agent_runs AS run
                 SET pending_terminal_action = 'fail',
                     pending_terminal_reason = 'synthetic refusal',
                     termination_requested_at = to_timestamp(99),
                     resume_metadata_json = jsonb_build_object(
                         'terminal_intent_attempt', jsonb_build_object(
                             'requested_at', EXTRACT(EPOCH FROM to_timestamp(99)),
                             'started_at', EXTRACT(EPOCH FROM run.started_at),
                             'terminal_id', terminal.id,
                             'attempt_generation', terminal.attempt_generation))
                 FROM terminals AS terminal
                 WHERE terminal.id = run.terminal_id AND run.id = '{run}'"
            );
            execute(world.pool, &intent).await;
        }
        let respawn = format!(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
            terminal_of(replaced)
        );
        execute(world.pool, &respawn).await;

        // The sweep leaves an intent it sees for the first time to its own writer.
        let mut sweep = UnhealthySweep::default();
        let first = world.pass(&mut sweep).await;
        let second = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty(), "{:?}", first.ended);
        assert_eq!(second.ended, vec![same]);
        assert_eq!(world.status(same).await, "error");
        let left = world.stored(replaced).await;
        assert_eq!((left.status.as_str(), left.action), ("running", None));
        assert_eq!(panes[0].stops(), 1);
        assert!(panes[1].effects().is_empty(), "{:?}", panes[1].effects());
    });
}

/// The child session names the process and its counters, so another child is another run.
#[test]
fn a_run_whose_child_changes_before_it_is_locked_is_not_stopped() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, expired()).await;
        let change = format!(
            "UPDATE agent_runs SET child_session_id = '{}' WHERE id = '{run}'",
            child_of(control)
        );
        let pane = Pane::new(Presence::Here).meanwhile(change);
        let pane = world.terminal(run, pane).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![control]);
        let stored = world.stored(run).await;
        assert_eq!((stored.status.as_str(), stored.action), ("running", None));
        assert_eq!(pane.effects(), ["capture"]);
    });
}

/// The database quotes the row it refuses, and the run's error begins with the sweep's reason
/// and then the terminal's output. The caller logs what the pass answers.
#[test]
fn a_failed_ending_reports_no_terminal_output() {
    const SHOWN: &str = "LEAK9";
    fixture(async |world| {
        let run = world.run(1, expired()).await;
        let pane = Pane::new(Presence::Here).showing(Some(SHOWN));
        world.terminal(run, pane).await;
        // The pool runs as the runtime role; a schema change needs the owning login role.
        let url = world.processes.url.clone();
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)
                .expect("owner connection")
                .batch_execute(
                    "ALTER TABLE agent_runs
                     ADD CONSTRAINT synthetic_refusal CHECK (status <> 'timeout')",
                )
                .expect("the refusing constraint");
        })
        .await
        .expect("owner thread");

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert!(pass.ended.is_empty());
        let failed: Vec<Uuid> = pass.failed.iter().map(|(run, _)| *run).collect();
        assert_eq!(failed, vec![run]);
        let reported = format!("{:?}", pass.failed);
        assert!(!reported.contains(SHOWN), "{reported}");
    });
}
