use gobby_daemon::node_commands::{
    CONTRACT_VERSION, ExitReason, ReportAgent, ReportBody, ReportExit,
};
use gobby_daemon::nodes::remote_reconcile::{
    ExitRunState, ExitSettlement, ExitTerminal, ExitTerminalState, ExitTransition,
    ReconcilableTerminal, ReconcileDecision, RemoteReconcile, TerminalKey, TerminalState,
    select_unlaunched_exit,
};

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
