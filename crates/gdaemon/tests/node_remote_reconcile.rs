use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use gobby_agents::effects::{DeliveryStage, EffectFailure};
use gobby_daemon::node_commands::{
    CONTRACT_VERSION, CancelPayload, CancelSignal, ExitReason, ReplyResult, ReportAgent,
    ReportBody, ReportExit,
};
use gobby_daemon::nodes::remote_reconcile::{
    AbsentSettlement, ChildLifecycle, DeadRunState, DeadTerminalReason, DeadTerminalRun,
    ExitRunState, ExitSettlement, ExitTerminal, ExitTerminalState, ExitTransition,
    ReconcilableTerminal, ReconcileDecision, RemoteReconcile, RemoteSweep, SWEEP_CLEANUP_REASON,
    SweepRun, TerminalKey, TerminalState, exits_without_session_end, fence_proves_stop,
    provider_exits_without_session_end, select_absent_settlement, select_dead_cleanup,
    select_dead_terminal_reason, select_unlaunched_exit,
};
use gobby_terminals::repository::State as RowState;
use gobby_workflows::event::TurnDisposition;
use serde_json::json;

fn report(revision: u64, agents: &[(&str, &str)]) -> ReportBody {
    ReportBody {
        v: CONTRACT_VERSION,
        hub_epoch: Some(3),
        revision,
        host_epoch: 7,
        accepted: Vec::new(),
        agents: agents
            .iter()
            .map(|&(run_id, terminal_id)| ReportAgent {
                run_id: run_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
                pid: 401,
                locator: "connection/terminal".to_owned(),
                locator_key: "terminal-key".to_owned(),
                workspace: None,
                pane: None,
                sandbox: None,
            })
            .collect(),
        exits: Vec::new(),
    }
}

fn terminal<'a>(
    run_id: &'a str,
    terminal_id: &'a str,
    state: TerminalState<'a>,
) -> ReconcilableTerminal<'a> {
    ReconcilableTerminal {
        key: TerminalKey {
            run_id,
            terminal_id,
        },
        state,
        recovery_protected: false,
    }
}

#[test]
fn selects_pending_spawn_identity_by_exact_pair_even_when_accepted() {
    let pending = terminal("run", "term", TerminalState::Pending);
    let mut report = report(1, &[("run", "other"), ("other", "term"), ("run", "term")]);
    report.accepted.push("run".to_owned());

    assert_eq!(
        RemoteReconcile::default().consume("node", &report, &[pending]),
        [ReconcileDecision::RecordSpawnIdentity {
            agent: &report.agents[2],
            host_epoch: 7,
        }]
    );
}

#[test]
fn confirms_started_terminals_only_with_matching_stored_host_epoch() {
    let same = terminal(
        "run",
        "same",
        TerminalState::Started {
            host_epoch: Some("7"),
        },
    );
    let previous = terminal(
        "old",
        "previous",
        TerminalState::Started {
            host_epoch: Some("6"),
        },
    );
    let unset = terminal(
        "missing",
        "unset",
        TerminalState::Started { host_epoch: None },
    );
    let rows = [same, previous, unset];
    let agents = [("run", "same"), ("old", "previous"), ("missing", "unset")];
    let mut reconcile = RemoteReconcile::default();

    assert!(
        reconcile
            .consume("node", &report(1, &agents), &rows)
            .is_empty()
    );
    assert_eq!(
        reconcile.consume("node", &report(2, &agents), &rows),
        [
            ReconcileDecision::SettleAbsent(previous.key),
            ReconcileDecision::SettleAbsent(unset.key),
        ]
    );
}

#[test]
fn accepted_and_recovery_protected_rows_clear_absence_history() {
    let accepted = terminal("accepted", "term-a", TerminalState::Pending);
    let protected = terminal("protected", "term-b", TerminalState::Pending);
    let both = [accepted, protected];
    let mut reconcile = RemoteReconcile::default();
    assert!(reconcile.consume("node", &report(1, &[]), &both).is_empty());

    let mut exempt = report(2, &[("protected", "term-b")]);
    exempt.accepted.push("accepted".to_owned());
    let protected_now = ReconcilableTerminal {
        recovery_protected: true,
        ..protected
    };
    assert!(
        reconcile
            .consume("node", &exempt, &[accepted, protected_now])
            .is_empty()
    );
    assert!(reconcile.consume("node", &report(3, &[]), &both).is_empty());
    assert_eq!(
        reconcile.consume("node", &report(4, &[]), &both),
        [
            ReconcileDecision::SettleAbsent(accepted.key),
            ReconcileDecision::SettleAbsent(protected.key),
        ]
    );
}

#[test]
fn reappearance_resets_the_two_report_absence_sequence() {
    let row = terminal(
        "run",
        "term",
        TerminalState::Started {
            host_epoch: Some("7"),
        },
    );
    let rows = [row];
    let mut reconcile = RemoteReconcile::default();

    assert!(reconcile.consume("node", &report(1, &[]), &rows).is_empty());
    assert!(
        reconcile
            .consume("node", &report(2, &[("run", "term")]), &rows)
            .is_empty()
    );
    assert!(reconcile.consume("node", &report(3, &[]), &rows).is_empty());
    assert_eq!(
        reconcile.consume("node", &report(4, &[]), &rows),
        [ReconcileDecision::SettleAbsent(row.key)]
    );
    assert_eq!(
        reconcile.consume("node", &report(5, &[]), &rows),
        [ReconcileDecision::SettleAbsent(row.key)]
    );
}

#[test]
fn absence_history_is_isolated_by_machine_and_exact_terminal_pair() {
    let old = terminal("run", "old", TerminalState::Pending);
    let replacement = terminal("run", "new", TerminalState::Pending);
    let mut reconcile = RemoteReconcile::default();

    assert!(
        reconcile
            .consume("node-a", &report(1, &[]), &[old])
            .is_empty()
    );
    assert!(
        reconcile
            .consume("node-b", &report(1, &[]), &[old])
            .is_empty()
    );
    assert!(
        reconcile
            .consume("node-a", &report(2, &[]), &[replacement])
            .is_empty()
    );
    assert_eq!(
        reconcile.consume("node-b", &report(2, &[]), &[old]),
        [ReconcileDecision::SettleAbsent(old.key)]
    );
    assert_eq!(
        reconcile.consume("node-a", &report(3, &[]), &[replacement]),
        [ReconcileDecision::SettleAbsent(replacement.key)]
    );
}

fn unlaunched_exit() -> ReportExit {
    ReportExit {
        run_id: "run".to_owned(),
        terminal_id: "term".to_owned(),
        launched: false,
        exit_code: None,
        reason: ExitReason::LaunchFailed,
        workspace: None,
        sandbox: None,
    }
}

fn pending_exit_terminal() -> ExitTerminal<'static> {
    ExitTerminal {
        machine_id: "node",
        terminal_id: "term",
        run_id: Some("run"),
        state: ExitTerminalState::Pending,
    }
}

#[test]
fn launched_exit_stays_on_the_absence_path() {
    let report = ReportExit {
        launched: true,
        exit_code: Some(1),
        reason: ExitReason::Exited,
        ..unlaunched_exit()
    };
    assert_eq!(
        select_unlaunched_exit(
            "node",
            &report,
            Some(pending_exit_terminal()),
            ExitRunState::Active
        ),
        None
    );
}

#[test]
fn unlaunched_exit_requires_the_exact_machine_terminal_and_run() {
    let report = unlaunched_exit();
    let pending = pending_exit_terminal();
    let mismatches = [
        None,
        Some(ExitTerminal {
            machine_id: "other",
            ..pending
        }),
        Some(ExitTerminal {
            terminal_id: "other",
            ..pending
        }),
        Some(ExitTerminal {
            run_id: Some("other"),
            ..pending
        }),
        Some(ExitTerminal {
            run_id: None,
            ..pending
        }),
    ];
    for terminal in mismatches {
        assert_eq!(
            select_unlaunched_exit("node", &report, terminal, ExitRunState::Active),
            None,
            "unexpected settlement for {terminal:?}"
        );
    }
}

#[test]
fn unlaunched_exit_ignores_exited_terminals_and_recovery_protected_runs() {
    let report = unlaunched_exit();
    let pending = pending_exit_terminal();
    let exited = ExitTerminal {
        state: ExitTerminalState::Exited,
        ..pending
    };
    assert_eq!(
        select_unlaunched_exit("node", &report, Some(exited), ExitRunState::Active),
        None
    );
    assert_eq!(
        select_unlaunched_exit(
            "node",
            &report,
            Some(pending),
            ExitRunState::RecoveryProtected
        ),
        None
    );
}

#[test]
fn unlaunched_exit_fails_a_pending_terminal_even_without_a_run() {
    let report = unlaunched_exit();
    let pending = Some(pending_exit_terminal());
    assert_eq!(
        select_unlaunched_exit("node", &report, pending, ExitRunState::Missing),
        Some(ExitSettlement {
            transition: ExitTransition::FailPending,
            cleanup_run: false
        })
    );
    assert_eq!(
        select_unlaunched_exit("node", &report, pending, ExitRunState::Active),
        Some(ExitSettlement {
            transition: ExitTransition::FailPending,
            cleanup_run: true
        })
    );
}

#[test]
fn unlaunched_exit_marks_started_terminal_and_only_cleans_an_active_run() {
    let report = unlaunched_exit();
    let started = Some(ExitTerminal {
        state: ExitTerminalState::Started,
        ..pending_exit_terminal()
    });
    assert_eq!(
        select_unlaunched_exit("node", &report, started, ExitRunState::Active),
        Some(ExitSettlement {
            transition: ExitTransition::MarkExited,
            cleanup_run: true
        })
    );
    assert_eq!(
        select_unlaunched_exit("node", &report, started, ExitRunState::Terminal),
        Some(ExitSettlement {
            transition: ExitTransition::MarkExited,
            cleanup_run: false
        })
    );
}

const ABSENT_KEY: TerminalKey<'static> = TerminalKey {
    run_id: "run",
    terminal_id: "term",
};

fn attempt_started_at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap()
}

fn in_doubt() -> TimeDelta {
    TimeDelta::seconds(30)
}

fn tick() -> TimeDelta {
    TimeDelta::microseconds(1)
}

fn absent_at(state: TerminalState<'_>, now: DateTime<Utc>) -> AbsentSettlement {
    select_absent_settlement(ABSENT_KEY, state, attempt_started_at(), now, in_doubt())
}

fn reply(result: serde_json::Value) -> ReplyResult {
    serde_json::from_value(result).unwrap()
}

fn failure(code: &str, stage: Option<DeliveryStage>) -> EffectFailure {
    EffectFailure {
        code: code.to_owned(),
        stage,
    }
}

#[test]
fn pending_absent_row_requests_exact_kill_fence_once_past_the_in_doubt_cutoff() {
    let cutoff = attempt_started_at() + in_doubt();
    let fence = CancelPayload {
        run_id: "run".to_owned(),
        terminal_id: Some("term".to_owned()),
        signal: CancelSignal::Kill,
        close_terminal: Some(true),
    };

    assert_eq!(
        absent_at(TerminalState::Pending, cutoff + tick()),
        AbsentSettlement::Fence(fence.clone())
    );
    assert_eq!(
        absent_at(TerminalState::Pending, cutoff + TimeDelta::days(1)),
        AbsentSettlement::Fence(fence.clone())
    );
    assert_eq!(
        serde_json::to_value(&fence).unwrap(),
        json!({"run_id": "run", "terminal_id": "term", "signal": "KILL", "close_terminal": true})
    );
}

#[test]
fn pending_absent_row_waits_at_or_before_the_in_doubt_cutoff() {
    let cutoff = attempt_started_at() + in_doubt();

    assert_eq!(
        absent_at(TerminalState::Pending, cutoff),
        AbsentSettlement::Wait
    );
    assert_eq!(
        absent_at(TerminalState::Pending, cutoff - tick()),
        AbsentSettlement::Wait
    );
    assert_eq!(
        absent_at(
            TerminalState::Pending,
            attempt_started_at() - TimeDelta::days(1)
        ),
        AbsentSettlement::Wait
    );
}

#[test]
fn started_absent_row_marks_exited_whatever_its_attempt_age() {
    let cutoff = attempt_started_at() + in_doubt();
    for host_epoch in [None, Some("7")] {
        let started = TerminalState::Started { host_epoch };
        for now in [cutoff - tick(), cutoff, cutoff + tick()] {
            assert_eq!(absent_at(started, now), AbsentSettlement::MarkExited);
        }
    }
}

#[test]
fn exact_stop_with_an_epoch_proves_the_fence() {
    let stopped = reply(json!({"status": "stopped", "observed_host_epoch": "fixture-epoch"}));

    assert!(fence_proves_stop(Ok(&stopped)));
}

#[test]
fn other_fence_outcomes_prove_nothing() {
    for result in [
        json!({"stopped": true}),
        json!({"stopped": false}),
        json!({"status": "stopped", "observed_host_epoch": null}),
        json!({"status": "stopped", "observed_host_epoch": ""}),
        json!({"status": "absent", "observed_host_epoch": "fixture-epoch"}),
        json!({"status": "unproven", "observed_host_epoch": "fixture-epoch"}),
        json!({"accepted": true}),
        json!({}),
    ] {
        assert!(!fence_proves_stop(Ok(&reply(result))));
    }
    for (code, stage) in [
        ("node_routing_unavailable", Some(DeliveryStage::None)),
        ("node_reply_lost", None),
        ("not_found", None),
        ("not_found", Some(DeliveryStage::Partial)),
        ("run_not_found", None),
        ("NOT_FOUND", None),
        ("not_found ", None),
        ("internal", Some(DeliveryStage::Partial)),
    ] {
        assert!(!fence_proves_stop(Err(&failure(code, stage))));
    }
}

#[test]
fn present_nonterminal_run_cleans_up_with_its_supplied_dead_reason() {
    assert_eq!(
        select_dead_cleanup(DeadRunState::Active, Some("remote host lost run")),
        Some("remote host lost run")
    );
    assert_eq!(
        select_dead_cleanup(DeadRunState::Active, Some("")),
        Some("")
    );
}

#[test]
fn dead_cleanup_needs_a_present_nonterminal_run_and_a_dead_reason() {
    assert_eq!(select_dead_cleanup(DeadRunState::Active, None), None);
    assert_eq!(
        select_dead_cleanup(DeadRunState::Missing, Some("remote host lost run")),
        None
    );
    assert_eq!(
        select_dead_cleanup(DeadRunState::Terminal, Some("remote host lost run")),
        None
    );
}

const SETTLED: &[RowState] = &[RowState::Exited, RowState::Exited];

fn sweep_run<'a>(run_id: &'a str, terminals: &'a [RowState]) -> SweepRun<'a> {
    SweepRun {
        run_id,
        recovery_protected: false,
        has_child_session: true,
        terminals,
    }
}

#[test]
fn second_consecutive_settled_pass_sweeps_the_run() {
    let mut sweep = RemoteSweep::default();
    let runs = [sweep_run("run", SETTLED)];

    assert!(sweep.pass("node", &runs).is_empty());
    assert_eq!(sweep.pass("node", &runs), ["run"]);
    assert_eq!(sweep.pass("node", &runs), ["run"]);
}

#[test]
fn only_runs_settled_on_both_passes_sweep() {
    let mut sweep = RemoteSweep::default();
    let protected = SweepRun {
        recovery_protected: true,
        ..sweep_run("protected", SETTLED)
    };
    let childless = SweepRun {
        has_child_session: false,
        ..sweep_run("childless", SETTLED)
    };
    let runs = [
        sweep_run("settled", SETTLED),
        sweep_run("pending", &[RowState::Exited, RowState::Pending]),
        sweep_run("live", &[RowState::Live, RowState::Exited]),
        sweep_run("orphaned", &[RowState::Orphaned]),
        sweep_run("no-terminals", &[]),
        protected,
        childless,
    ];

    assert!(sweep.pass("node", &runs).is_empty());
    assert_eq!(sweep.pass("node", &runs), ["settled"]);
}

#[test]
fn sweep_history_is_isolated_by_machine() {
    let mut sweep = RemoteSweep::default();
    let runs = [sweep_run("run", SETTLED)];

    assert!(sweep.pass("node-a", &runs).is_empty());
    assert!(sweep.pass("node-b", &runs).is_empty());
    assert_eq!(sweep.pass("node-a", &runs), ["run"]);
}

#[test]
fn a_pass_without_the_settled_run_resets_its_sequence() {
    let settled = [sweep_run("run", SETTLED)];
    let live = [sweep_run("run", &[RowState::Exited, RowState::Live])];
    let protected = [SweepRun {
        recovery_protected: true,
        ..sweep_run("run", SETTLED)
    }];
    let childless = [SweepRun {
        has_child_session: false,
        ..sweep_run("run", SETTLED)
    }];
    for interruption in [&live[..], &protected[..], &childless[..], &[]] {
        let mut sweep = RemoteSweep::default();
        assert!(sweep.pass("node", &settled).is_empty());
        assert!(sweep.pass("node", interruption).is_empty());
        assert!(sweep.pass("node", &settled).is_empty());
    }
}

#[test]
fn protected_or_childless_runs_never_sweep() {
    let mut sweep = RemoteSweep::default();
    let runs = [
        SweepRun {
            recovery_protected: true,
            ..sweep_run("protected", SETTLED)
        },
        SweepRun {
            has_child_session: false,
            ..sweep_run("childless", SETTLED)
        },
    ];

    for _ in 0..3 {
        assert!(sweep.pass("node", &runs).is_empty());
    }
}

#[test]
fn sweep_reread_cleans_only_a_still_active_run_with_the_fixed_reason() {
    assert_eq!(
        SWEEP_CLEANUP_REASON,
        "remote terminal exited before its run settled"
    );
    assert_eq!(
        select_dead_cleanup(DeadRunState::Active, Some(SWEEP_CLEANUP_REASON)),
        Some("remote terminal exited before its run settled")
    );
    for reread in [DeadRunState::Missing, DeadRunState::Terminal] {
        assert_eq!(
            select_dead_cleanup(reread, Some(SWEEP_CLEANUP_REASON)),
            None
        );
    }
}

const DIED: &str = "terminal session died unexpectedly";

/// A node run whose provider has no SessionEnd and whose bound child completed its
/// third turn: every guard passes, so it completes.
fn clean_exit() -> DeadTerminalRun {
    DeadTerminalRun {
        interactive: false,
        exits_without_session_end: true,
        bound_child: Some(ChildLifecycle {
            generation: 3,
            turn_terminal: true,
            disposition: Some(TurnDisposition::Completed),
        }),
        completion_unsettled: false,
        pending_terminal_action: false,
        on_this_machine: false,
    }
}

fn with_child(change: impl FnOnce(&mut ChildLifecycle)) -> DeadTerminalRun {
    let mut run = clean_exit();
    if let Some(child) = run.bound_child.as_mut() {
        change(child);
    }
    run
}

#[test]
fn clean_node_exit_completes_attesting_its_generation() {
    let outcome = select_dead_terminal_reason(&clean_exit());

    assert_eq!(
        outcome,
        DeadTerminalReason::CompleteRun {
            attested_turns: Some(3)
        }
    );
    assert_eq!(outcome.dead_reason(), None);
}

#[test]
fn clean_local_exit_completes_without_attested_turns() {
    let run = DeadTerminalRun {
        on_this_machine: true,
        ..clean_exit()
    };

    assert_eq!(
        select_dead_terminal_reason(&run),
        DeadTerminalReason::CompleteRun {
            attested_turns: None
        }
    );
}

#[test]
fn each_guard_alone_reports_the_terminal_died() {
    let cases = [
        (
            "interactive",
            DeadTerminalRun {
                interactive: true,
                ..clean_exit()
            },
        ),
        (
            "provider has SessionEnd",
            DeadTerminalRun {
                exits_without_session_end: false,
                ..clean_exit()
            },
        ),
        (
            "no bound child",
            DeadTerminalRun {
                bound_child: None,
                ..clean_exit()
            },
        ),
        ("generation 0", with_child(|child| child.generation = 0)),
        ("open turn", with_child(|child| child.turn_terminal = false)),
        (
            "no disposition",
            with_child(|child| child.disposition = None),
        ),
    ];

    for (case, run) in cases {
        let outcome = select_dead_terminal_reason(&run);
        assert_eq!(outcome, DeadTerminalReason::Died, "{case}");
        assert_eq!(outcome.dead_reason().as_deref(), Some(DIED), "{case}");
    }
}

#[test]
fn a_guard_outranks_a_turn_that_ended_without_completing() {
    let cases = [
        DeadTerminalRun {
            interactive: true,
            ..with_child(|child| child.disposition = Some(TurnDisposition::EndedNonUser))
        },
        DeadTerminalRun {
            exits_without_session_end: false,
            ..with_child(|child| child.disposition = Some(TurnDisposition::Unknown))
        },
    ];

    for run in cases {
        assert_eq!(select_dead_terminal_reason(&run), DeadTerminalReason::Died);
    }
}

#[test]
fn a_turn_that_ended_without_completing_names_its_disposition() {
    let cases = [
        (TurnDisposition::EndedNonUser, "ended_non_user"),
        (TurnDisposition::UserInterrupted, "user_interrupted"),
        (TurnDisposition::Unknown, "unknown"),
    ];

    for (disposition, wire) in cases {
        let outcome =
            select_dead_terminal_reason(&with_child(|child| child.disposition = Some(disposition)));
        assert_eq!(
            outcome,
            DeadTerminalReason::EndedWithoutCompleting(disposition)
        );
        assert_eq!(
            outcome.dead_reason(),
            Some(format!(
                "agent exited after its last turn ended without completing ({wire})"
            ))
        );
    }
}

#[test]
fn an_unfinished_turn_outranks_an_unsettled_completion() {
    let run = DeadTerminalRun {
        completion_unsettled: true,
        pending_terminal_action: true,
        ..with_child(|child| child.disposition = Some(TurnDisposition::UserInterrupted))
    };

    assert_eq!(
        select_dead_terminal_reason(&run),
        DeadTerminalReason::EndedWithoutCompleting(TurnDisposition::UserInterrupted)
    );
}

#[test]
fn an_unsettled_completion_without_a_termination_owner_fails() {
    let run = DeadTerminalRun {
        completion_unsettled: true,
        ..clean_exit()
    };
    let outcome = select_dead_terminal_reason(&run);

    assert_eq!(outcome, DeadTerminalReason::CompletionUnsettled);
    assert_eq!(
        outcome.dead_reason().as_deref(),
        Some("agent exited after its last turn completed, but its completion did not settle")
    );
}

#[test]
fn an_unsettled_completion_with_a_pending_action_awaits_its_owner() {
    let run = DeadTerminalRun {
        completion_unsettled: true,
        pending_terminal_action: true,
        ..clean_exit()
    };
    let outcome = select_dead_terminal_reason(&run);

    assert_eq!(outcome, DeadTerminalReason::AwaitTerminationOwner);
    assert_eq!(outcome.dead_reason(), None);
}

#[test]
fn a_pending_action_alone_still_completes() {
    let run = DeadTerminalRun {
        pending_terminal_action: true,
        ..clean_exit()
    };

    assert_eq!(
        select_dead_terminal_reason(&run),
        DeadTerminalReason::CompleteRun {
            attested_turns: Some(3)
        }
    );
}

#[test]
fn clean_exits_give_cleanup_no_reason() {
    for outcome in [
        DeadTerminalReason::AwaitTerminationOwner,
        DeadTerminalReason::CompleteRun {
            attested_turns: None,
        },
        DeadTerminalReason::CompleteRun {
            attested_turns: Some(3),
        },
    ] {
        let reason = outcome.dead_reason();
        assert_eq!(
            select_dead_cleanup(DeadRunState::Active, reason.as_deref()),
            None
        );
    }
}

#[test]
fn a_died_outcome_feeds_cleanup_for_an_active_run() {
    let reason = DeadTerminalReason::Died.dead_reason();

    assert_eq!(
        select_dead_cleanup(DeadRunState::Active, reason.as_deref()),
        Some(DIED)
    );
}

#[test]
fn stop_without_session_end_exits_without_session_end() {
    assert!(exits_without_session_end(["session_start", "stop"]));
    assert!(exits_without_session_end(["stop", "stop", "before_tool"]));
}

#[test]
fn session_end_or_no_stop_does_not_exit_without_session_end() {
    assert!(!exits_without_session_end(["stop", "session_end"]));
    assert!(!exits_without_session_end(["session_end"]));
    assert!(!exits_without_session_end(["session_start", "before_tool"]));
    assert!(!exits_without_session_end(std::iter::empty::<&str>()));
}

#[test]
fn an_unknown_provider_source_does_not_exit_without_session_end() {
    assert!(!provider_exits_without_session_end(
        "reconcile-fixture-unknown-provider"
    ));
    assert!(!provider_exits_without_session_end(""));
}
