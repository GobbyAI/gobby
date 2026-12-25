//! What proves an ended run's agent gone: the host's answer, the process group, and a restart
//! of this machine since the attempt started.

use super::*;

/// A second terminal row of the run, which `agent_runs.terminal_id` does not name.
fn second_terminal_of(run: Uuid) -> Uuid {
    Uuid::from_u128(terminal_of(run).as_u128() + 50_000)
}

/// This machine restarted ten minutes ago.
const RECENT_BOOT: Duration = Duration::from_secs(600);

/// A terminal whose spawn is in doubt: pending, with nothing recorded about a process.
const fn in_doubt() -> Term {
    Term {
        state: "pending",
        host_epoch: None,
        pgid: None,
        presence: Presence::Failing,
        attempt_age: Duration::from_secs(7_200),
    }
}

fn restarted(world: &World<'_>, uptime: Option<Duration>) {
    *world.uptime.lock().expect("uptime") = uptime;
}

#[test]
fn r3_a_live_agent_behind_an_exited_row_is_asked_stopped_and_released_on_confirmed() {
    fixture(async |world| {
        let run = world
            .run(
                1,
                Seed {
                    terminal: Some(Term {
                        state: "exited",
                        presence: Presence::Here,
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        world.once().await;
        world.assert_recovered(run, "stopped and confirmed").await;
        assert!(
            world.asked().contains(&terminal_of(run)),
            "the host is asked despite the row"
        );
        let pane = world.panes.lock().expect("panes")[&terminal_of(run)].clone();
        assert_eq!(pane.stops(), 1, "the terminal is stopped once");
    });
}

#[test]
fn r4_an_uncertain_or_cancelled_stop_a_failing_host_and_another_attempt_keep_the_claim() {
    fixture(async |world| {
        let control = world.control().await;
        let uncertain = world.run(1, ended()).await;
        let cancelled = world.run(2, ended()).await;
        let failing = world
            .run(
                3,
                Seed {
                    terminal: Some(Term {
                        presence: Presence::Failing,
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        let other = world
            .run(
                4,
                Seed {
                    terminal: Some(Term {
                        presence: Presence::Other,
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        world.pane(
            uncertain,
            Pane::new(Presence::Here).stopping(Stop::Uncertain),
        );
        world.pane(
            cancelled,
            Pane::new(Presence::Here).stopping(Stop::Cancelled),
        );
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(uncertain, "stop uncertain").await;
        world.assert_untouched(cancelled, "stop cancelled").await;
        world.assert_untouched(failing, "present failing").await;
        world.assert_untouched(other, "another attempt").await;
    });
}

#[test]
fn r14_terminals_that_do_not_answer_end_the_pass_by_budget_and_the_next_pass_moves_on() {
    fixture(async |world| {
        // Lingering terminals of runs with nothing claimed, so only close asks about them. Their
        // host never answers within a pass: each question lasts until the budget runs out, so a
        // budget-bound pass asks exactly one of them, however long the hub takes.
        let never = Presence::Slow(Duration::from_secs(30));
        let silent = Term {
            presence: never,
            ..gone()
        };
        let mut runs = Vec::new();
        let mut panes = Vec::new();
        for n in 1..=3 {
            let run = world
                .run(
                    n,
                    Seed {
                        terminal: Some(silent),
                        claimed: false,
                        ..ended()
                    },
                )
                .await;
            panes.push(world.pane(run, Pane::new(never).stopping(Stop::Cancelled)));
            runs.push(run);
        }
        let control = world.control().await;
        let mut recovery = RunRecovery::default();
        world.pass_within(&mut recovery, BUDGET_ROW_BUDGET).await;
        let first = world.asked();
        assert_eq!(
            first,
            vec![terminal_of(runs[0])],
            "the budget ends the first pass after the first terminal"
        );
        world.pass_within(&mut recovery, BUDGET_ROW_BUDGET).await;
        let second = world.asked()[first.len()..].to_vec();
        assert_eq!(
            second,
            vec![terminal_of(runs[1])],
            "the next pass starts after the terminals already asked"
        );
        // The host answers again, so a pass with room left recovers the control.
        for pane in &panes {
            *pane.presence.lock().expect("presence") = Presence::Gone;
        }
        world.pass(&mut recovery).await;
        world
            .assert_recovered(control, "control in a later pass")
            .await;
    });
}

#[test]
fn r21_a_changed_attempt_generation_or_host_epoch_after_the_answer_keeps_the_claim() {
    fixture(async |world| {
        let control = world.control().await;
        let regenerated = world.run(1, ended()).await;
        let re_epoched = world.run(2, ended()).await;
        world.meanwhile(
            regenerated,
            format!(
                "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = '{}'",
                terminal_of(regenerated)
            ),
        );
        world.meanwhile(
            re_epoched,
            format!(
                "UPDATE terminals SET host_epoch = 'epoch-next' WHERE id = '{}'",
                terminal_of(re_epoched)
            ),
        );
        world.once().await;
        world.assert_recovered(control, "control").await;
        world
            .assert_untouched(regenerated, "attempt generation changed")
            .await;
        world
            .assert_untouched(re_epoched, "host epoch changed")
            .await;
    });
}

#[test]
fn r22_another_host_epoch_needs_the_terminal_absent_and_the_group_dead() {
    fixture(async |world| {
        let old = Term {
            host_epoch: Some("epoch-old"),
            ..gone()
        };
        let both_gone = world
            .run(
                1,
                Seed {
                    terminal: Some(old),
                    ..ended()
                },
            )
            .await;
        let group_alive = world
            .run(
                2,
                Seed {
                    terminal: Some(Term {
                        pgid: Some(LIVE_GROUP),
                        ..old
                    }),
                    ..ended()
                },
            )
            .await;
        let group_unknown = world
            .run(
                3,
                Seed {
                    terminal: Some(Term {
                        pgid: Some(7003),
                        ..old
                    }),
                    ..ended()
                },
            )
            .await;
        world.once().await;
        world
            .assert_recovered(both_gone, "absent and group dead")
            .await;
        world
            .assert_untouched(group_alive, "absent but group alive")
            .await;
        world
            .assert_untouched(group_unknown, "absent but group unobservable")
            .await;
    });
}

#[test]
fn r23_an_in_doubt_spawn_is_untouched_and_never_asked() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world
            .run(
                1,
                Seed {
                    terminal: Some(in_doubt()),
                    ..ended()
                },
            )
            .await;
        world
            .pass_holding(&mut RunRecovery::default(), &[terminal_of(run)])
            .await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "in doubt").await;
        assert!(
            !world.asked().contains(&terminal_of(run)),
            "the host is never asked"
        );
    });
}

#[test]
fn r24_another_machines_run_is_untouched_and_its_host_never_asked() {
    fixture(async |world| {
        let control = world.control().await;
        let remote = world
            .run(
                1,
                Seed {
                    machine: OTHER_MACHINE,
                    ..ended()
                },
            )
            .await;
        // An old attempt with nothing recorded: a restart of this machine proves nothing there.
        let remote_unrecorded = world
            .run(
                2,
                Seed {
                    machine: OTHER_MACHINE,
                    terminal: None,
                    ..ended()
                },
            )
            .await;
        restarted(world, Some(RECENT_BOOT));
        world.once().await;
        world.assert_recovered(control, "control").await;
        world
            .assert_untouched(remote, "another machine's run")
            .await;
        world
            .assert_untouched(remote_unrecorded, "another machine's unrecorded run")
            .await;
        let asked = world.asked();
        assert!(
            asked
                .iter()
                .all(|terminal| *terminal == terminal_of(control)),
            "only this machine's host is asked: {asked:?}"
        );
    });
}

#[test]
fn r25_nothing_recorded_keeps_the_claim_until_a_restart_of_this_machine() {
    fixture(async |world| {
        let control = world.control().await;
        let unrecorded = world
            .run(
                1,
                Seed {
                    terminal: None,
                    ..ended()
                },
            )
            .await;
        // P4: a known pid whose group is alive gets no restart proof.
        let pid_alive = world
            .run(
                2,
                Seed {
                    terminal: None,
                    pid: Some(LIVE_GROUP as i32),
                    ..ended()
                },
            )
            .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(unrecorded, "before a restart").await;
        restarted(world, Some(RECENT_BOOT));
        world.once().await;
        world.assert_recovered(unrecorded, "after a restart").await;
        world
            .assert_untouched(pid_alive, "restart with a live group")
            .await;
        assert_eq!(
            *world.uptime_calls.lock().expect("uptime calls"),
            2,
            "each pass reads the uptime once"
        );
    });
}

#[test]
fn r25_no_uptime_gives_no_restart_proof() {
    fixture(async |world| {
        let control = world.control().await;
        let unrecorded = world
            .run(
                1,
                Seed {
                    terminal: None,
                    ..ended()
                },
            )
            .await;
        restarted(world, None);
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(unrecorded, "no uptime").await;
        assert_eq!(*world.uptime_calls.lock().expect("uptime calls"), 1);
    });
}

#[test]
fn r30_a_missing_or_invalid_group_id_keeps_the_claim() {
    fixture(async |world| {
        let control = world.control().await;
        let missing = world
            .run(
                1,
                Seed {
                    terminal: Some(Term {
                        pgid: None,
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        let invalid = world.run(2, ended()).await;
        let init = world
            .run(
                3,
                Seed {
                    terminal: Some(Term {
                        pgid: Some(1),
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        execute(
            world.pool,
            &format!(
                "UPDATE terminals SET process = '{{\"pgid\": \"not-a-group\"}}' WHERE id = '{}'",
                terminal_of(invalid)
            ),
        )
        .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(missing, "missing group id").await;
        world.assert_untouched(invalid, "invalid group id").await;
        world.assert_untouched(init, "group id 1").await;
    });
}

#[test]
fn r31_the_current_epoch_with_the_terminal_absent_and_the_group_alive_keeps_the_claim() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world
            .run(
                1,
                Seed {
                    terminal: Some(Term {
                        pgid: Some(LIVE_GROUP),
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "group alive").await;
    });
}

#[test]
fn r32_an_attempt_that_started_after_the_boot_moment_keeps_the_claim() {
    fixture(async |world| {
        let control = world.control().await;
        let recent = Term {
            presence: Presence::Failing,
            pgid: None,
            attempt_age: Duration::from_secs(60),
            ..gone()
        };
        let run = world
            .run(
                1,
                Seed {
                    terminal: Some(recent),
                    ..ended()
                },
            )
            .await;
        restarted(world, Some(RECENT_BOOT));
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "attempt after the boot").await;
    });
}

#[test]
fn r33_an_in_doubt_spawn_is_recovered_only_after_a_restart_later_than_every_attempt() {
    fixture(async |world| {
        let lone = world
            .run(
                1,
                Seed {
                    terminal: Some(in_doubt()),
                    ..ended()
                },
            )
            .await;
        let replayed = world
            .run(
                2,
                Seed {
                    terminal: Some(Term {
                        attempt_age: Duration::from_secs(60),
                        ..in_doubt()
                    }),
                    ..ended()
                },
            )
            .await;
        let two_terminals = world
            .run(
                3,
                Seed {
                    terminal: Some(in_doubt()),
                    ..ended()
                },
            )
            .await;
        let second = second_terminal_of(two_terminals);
        execute(
            world.pool,
            &format!(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                    project_id, agent_run_id, attempt_started_at)
                 VALUES ('{second}', 'native', 'gobby', 'pending', 'spawn-{second}', '{MACHINE}',
                    '{PROJECT}', '{two_terminals}', now() - interval '60 seconds')"
            ),
        )
        .await;
        let held = [
            terminal_of(lone),
            terminal_of(replayed),
            terminal_of(two_terminals),
            second,
        ];
        let mut recovery = RunRecovery::default();
        world.pass_holding(&mut recovery, &held).await;
        world.assert_untouched(lone, "before the restart").await;
        restarted(world, Some(RECENT_BOOT));
        world.pass_holding(&mut recovery, &held).await;
        world.assert_recovered(lone, "after the restart").await;
        world
            .assert_untouched(replayed, "replayed after the boot")
            .await;
        world
            .assert_untouched(two_terminals, "second terminal after the boot")
            .await;
    });
}

#[test]
fn r36_a_contested_window_keeps_a_live_terminal_running_in_recover_and_close() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world
            .run(
                1,
                Seed {
                    status: "success",
                    terminal: Some(Term {
                        presence: Presence::Here,
                        ..gone()
                    }),
                    ..ended()
                },
            )
            .await;
        execute(
            world.pool,
            &format!(
                "UPDATE sessions SET session_type = 'terminal' WHERE id = '{child}';
                 UPDATE session_variables SET variables = variables || jsonb_build_object(
                     'contested_terminal_expiry', jsonb_build_object(
                         'cause', 'terminal_drain',
                         'created_at', to_char(now() AT TIME ZONE 'UTC',
                             'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"')))
                 WHERE session_id = '{child}'",
                child = child_of(run)
            ),
        )
        .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "contested window").await;
        let pane = world.panes.lock().expect("panes")[&terminal_of(run)].clone();
        assert_eq!(pane.stops(), 0, "the live terminal is not stopped");
        assert_eq!(
            world.terminal_state(run).await,
            "live",
            "close leaves it live"
        );
    });
}
