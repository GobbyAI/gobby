use super::*;

#[derive(Clone, Copy, Debug)]
enum QueueOperation {
    List,
    ReadHistory,
    DeleteExact,
    Add,
}

// The existing wake gate is the baseline before the checked queue port.
fn permits_queue_operation(
    captured: &CodexThreadSeatSnapshot,
    current: &CodexThreadSeatLookup,
    _operation: QueueOperation,
) -> bool {
    permits_action(captured, current, CodexThreadAction::Wake)
}

#[derive(Debug, PartialEq, Eq)]
enum OriginalWorkerLiveness {
    Live,
    ProvenDead,
    Unknown,
}

// The current binary liveness check cannot establish a positive death proof.
fn original_worker_liveness(
    worker: Seat,
    observed_birth: Result<f64, ProbeError>,
) -> OriginalWorkerLiveness {
    use gobby_ingress::sessions::cli_claim::create_time_matches;

    if observed_birth.is_ok_and(|birth| create_time_matches(birth, worker.create_time)) {
        OriginalWorkerLiveness::Live
    } else {
        OriginalWorkerLiveness::Unknown
    }
}

#[test]
fn checked_queue_allows_read_and_exact_cleanup_during_activity() {
    let captured = bound("root-thread", 4);
    let active = CodexThreadSeatSnapshot {
        state: CodexThreadState::Active {
            turn_id: None,
            waiting_on_approval: true,
            waiting_on_user_input: true,
        },
        ..captured.clone()
    };
    let active = observe(&active, CodexThreadSeatRead::Observe);
    for operation in [
        QueueOperation::List,
        QueueOperation::ReadHistory,
        QueueOperation::DeleteExact,
    ] {
        assert!(
            permits_queue_operation(&captured, &active, operation),
            "same-incarnation activity must permit {operation:?}"
        );
    }
    assert!(!permits_queue_operation(
        &captured,
        &active,
        QueueOperation::Add
    ));
    let idle = observe(&captured, CodexThreadSeatRead::Observe);
    assert!(permits_queue_operation(
        &captured,
        &idle,
        QueueOperation::Add
    ));
}

#[test]
fn checked_queue_refuses_changed_seat_root_worker_and_generation() {
    let captured = bound("root-thread", 4);
    let different_root = bound("different-root", 4);
    let different_generation = bound("root-thread", 5);
    let different_epoch = CodexThreadSeatSnapshot {
        terminal_epoch: "new-epoch".into(),
        ..captured.clone()
    };
    let different_terminal = CodexThreadSeatSnapshot {
        terminal_id: Uuid::from_u128(9),
        ..captured.clone()
    };
    let different_tui = CodexThreadSeatSnapshot {
        tui: Seat {
            create_time: captured.tui.create_time + 60.0,
            ..captured.tui
        },
        ..captured.clone()
    };
    let different_worker = CodexThreadSeatSnapshot {
        worker: CodexWorkerEvidence::Live {
            process: Seat {
                pid: 201,
                create_time: 1_800_000_100.0,
            },
            generation: CodexConnectionGeneration(Uuid::from_u128(4)),
        },
        ..captured.clone()
    };
    for current in [
        CodexThreadSeatLookup::Unknown,
        CodexThreadSeatLookup::ProvenUnbound,
        observe(&different_root, CodexThreadSeatRead::Observe),
        observe(&different_generation, CodexThreadSeatRead::Observe),
        observe(&different_epoch, CodexThreadSeatRead::Observe),
        observe(&different_terminal, CodexThreadSeatRead::Observe),
        observe(&different_tui, CodexThreadSeatRead::Observe),
        observe(&different_worker, CodexThreadSeatRead::Observe),
    ] {
        for operation in [
            QueueOperation::List,
            QueueOperation::ReadHistory,
            QueueOperation::DeleteExact,
            QueueOperation::Add,
        ] {
            assert!(
                !permits_queue_operation(&captured, &current, operation),
                "{operation:?} must refuse changed or missing authority"
            );
        }
    }
}

#[test]
fn checked_queue_requires_positive_original_worker_death_evidence() {
    let worker = Seat {
        pid: 201,
        create_time: 1_800_000_000.0,
    };
    assert_eq!(
        original_worker_liveness(worker, Ok(worker.create_time)),
        OriginalWorkerLiveness::Live
    );
    for observation in [Err(ProbeError::Unreadable), Ok(f64::NAN)] {
        assert_eq!(
            original_worker_liveness(worker, observation),
            OriginalWorkerLiveness::Unknown
        );
    }
    for observation in [Err(ProbeError::Gone), Ok(worker.create_time + 60.0)] {
        assert_eq!(
            original_worker_liveness(worker, observation),
            OriginalWorkerLiveness::ProvenDead,
            "missing PID or conclusive birth mismatch must prove the original worker died"
        );
    }
}

fn bound(thread: &str, generation: u128) -> CodexThreadSeatSnapshot {
    CodexThreadSeatSnapshot {
        machine_id: Uuid::from_u128(1),
        session_id: Uuid::from_u128(2),
        terminal_id: Uuid::from_u128(3),
        terminal_epoch: "isolated-terminal-epoch".into(),
        row_updated_at: DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap(),
        terminal_updated_at: DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap(),
        tui: Seat {
            pid: 202,
            create_time: 1_800_000_001.0,
        },
        thread_id: thread.into(),
        worker: CodexWorkerEvidence::Live {
            process: Seat {
                pid: 201,
                create_time: 1_800_000_000.0,
            },
            generation: CodexConnectionGeneration(Uuid::from_u128(generation)),
        },
        state: CodexThreadState::Idle,
    }
}

fn observe(
    snapshot: &CodexThreadSeatSnapshot,
    purpose: CodexThreadSeatRead,
) -> CodexThreadSeatLookup {
    let provider_read = match snapshot.worker {
        CodexWorkerEvidence::Live { generation, .. } => Some(ProviderRead {
            generation,
            thread_id: snapshot.thread_id.clone(),
            ephemeral: Some(false),
            state: snapshot.state.clone(),
        }),
        CodexWorkerEvidence::ProvenDead { .. } | CodexWorkerEvidence::Unknown => None,
    };
    lookup(
        BindingEvidence::Bound(Box::new(CodexThreadSeatSnapshot {
            state: CodexThreadState::Unknown,
            ..snapshot.clone()
        })),
        provider_read,
        purpose,
    )
}

#[test]
fn stored_thread_binding_ignores_an_ephemeral_helper_during_new() {
    let first = bound("first-stored-thread", 4);
    let second = CodexThreadSeatSnapshot {
        session_id: Uuid::from_u128(5),
        thread_id: "second-stored-thread".into(),
        ..first.clone()
    };
    let helper = CodexThreadSeatSnapshot {
        thread_id: "temporary-helper".into(),
        ..first.clone()
    };
    let metadata = |thread: &str, ephemeral| ProviderRead {
        generation: CodexConnectionGeneration(Uuid::from_u128(4)),
        thread_id: thread.into(),
        ephemeral,
        state: CodexThreadState::Idle,
    };
    let read = |binding: &CodexThreadSeatSnapshot, thread: &str, ephemeral| {
        lookup(
            BindingEvidence::Bound(Box::new(CodexThreadSeatSnapshot {
                state: CodexThreadState::Unknown,
                ..binding.clone()
            })),
            Some(metadata(thread, ephemeral)),
            CodexThreadSeatRead::Observe,
        )
    };

    assert_eq!(
        read(&first, &first.thread_id, Some(false)),
        CodexThreadSeatLookup::Bound(Box::new(first.clone())),
        "the stored start establishes the first bound observation"
    );
    assert_eq!(
        read(&first, &helper.thread_id, Some(true)),
        CodexThreadSeatLookup::Unknown,
        "a helper notification beside /new cannot displace the old binding"
    );
    assert_eq!(
        read(&helper, &helper.thread_id, Some(true)),
        CodexThreadSeatLookup::Unknown,
        "even a matching candidate is unproven when metadata says ephemeral"
    );
    assert_eq!(
        read(&second, &second.thread_id, None),
        CodexThreadSeatLookup::Unknown,
        "a missing storage flag cannot prove the new binding"
    );
    assert_eq!(
        read(&second, &second.thread_id, Some(false)),
        CodexThreadSeatLookup::Bound(Box::new(second)),
        "the separately proven /new binding exposes the stored thread"
    );
}

#[test]
fn stored_fork_metadata_cannot_prove_a_binding() {
    let fork = ProviderRead {
        generation: CodexConnectionGeneration(Uuid::from_u128(4)),
        thread_id: "stored-fork".into(),
        ephemeral: Some(false),
        state: CodexThreadState::Idle,
    };
    assert_eq!(
        lookup(
            BindingEvidence::ProvenUnbound,
            Some(fork),
            CodexThreadSeatRead::Observe,
        ),
        CodexThreadSeatLookup::ProvenUnbound,
        "an observed stored fork without a P3 binding remains unbound"
    );
}

#[test]
fn shared_actions_require_fresh_bound_thread_state() {
    let old = bound("first-thread", 4);
    let stale_generation = CodexThreadSeatLookup::Bound(Box::new(bound("first-thread", 5)));
    let new_thread = CodexThreadSeatLookup::Bound(Box::new(bound("second-thread", 4)));
    let current = CodexThreadSeatLookup::Bound(Box::new(old.clone()));
    let ready = observe(&old, CodexThreadSeatRead::Observe);
    assert_eq!(
        ready, current,
        "lookup exposes the freshly verified idle binding"
    );
    assert!(permits_action(
        &old,
        &ready,
        CodexThreadAction::ContinueCompact
    ));
    for state in [CodexThreadSeatLookup::Unknown, stale_generation, new_thread] {
        for action in [
            CodexThreadAction::ContinueCompact,
            CodexThreadAction::Interrupt,
            CodexThreadAction::Wake,
        ] {
            assert!(
                !permits_action(&old, &state, action),
                "a changed generation or seat cannot dispatch"
            );
        }
    }
    let active = CodexThreadSeatSnapshot {
        state: CodexThreadState::Active {
            turn_id: Some("verified-turn".into()),
            waiting_on_approval: true,
            waiting_on_user_input: true,
        },
        ..old
    };
    let active_read = CodexThreadSeatLookup::Bound(Box::new(active.clone()));
    let interrupt = observe(&active, CodexThreadSeatRead::Interrupt);
    assert_eq!(
        interrupt, active_read,
        "interrupt sees exact active turn and both waiting flags"
    );
    assert!(permits_action(
        &active,
        &interrupt,
        CodexThreadAction::Interrupt
    ));
    assert!(!permits_action(
        &active,
        &interrupt,
        CodexThreadAction::ContinueCompact
    ));
}

#[test]
fn worker_loss_holds_live_tui_until_reproved() {
    let captured = bound("owned-thread", 4);
    let worker = Seat {
        pid: 201,
        create_time: 1_800_000_000.0,
    };
    let loss = CodexThreadSeatSnapshot {
        worker: CodexWorkerEvidence::ProvenDead { process: worker },
        state: CodexThreadState::Unknown,
        ..captured.clone()
    };
    let observed = observe(&loss, CodexThreadSeatRead::Observe);
    assert_eq!(
        observed,
        CodexThreadSeatLookup::Bound(Box::new(loss)),
        "worker exit preserves the live TUI binding"
    );
    assert!(!permits_action(
        &captured,
        &observed,
        CodexThreadAction::ContinueCompact
    ));

    let ambiguous = CodexThreadSeatSnapshot {
        worker: CodexWorkerEvidence::Unknown,
        ..captured.clone()
    };
    let ambiguous = observe(&ambiguous, CodexThreadSeatRead::Observe);
    assert!(!permits_action(
        &captured,
        &ambiguous,
        CodexThreadAction::ContinueCompact
    ));
    let replacement = bound("owned-thread", 5);
    let fresh = observe(&replacement, CodexThreadSeatRead::Observe);
    assert!(!permits_action(
        &captured,
        &fresh,
        CodexThreadAction::ContinueCompact
    ));
    assert!(permits_action(
        &replacement,
        &fresh,
        CodexThreadAction::ContinueCompact
    ));
}

#[test]
fn passive_observer_keeps_unbound_and_unavailable_separate() {
    let unbound = lookup(
        BindingEvidence::ProvenUnbound,
        None,
        CodexThreadSeatRead::Observe,
    );
    assert_eq!(unbound, CodexThreadSeatLookup::ProvenUnbound);
    let unknown = lookup(BindingEvidence::Unknown, None, CodexThreadSeatRead::Observe);
    assert_eq!(unknown, CodexThreadSeatLookup::Unknown);
    let captured = bound("exact-thread", 4);
    for state in [CodexThreadState::NotLoaded, CodexThreadState::SystemError] {
        let unhealthy = CodexThreadSeatSnapshot {
            state,
            ..captured.clone()
        };
        let current = observe(&unhealthy, CodexThreadSeatRead::Observe);
        assert!(!permits_action(
            &captured,
            &current,
            CodexThreadAction::Wake
        ));
    }
}
