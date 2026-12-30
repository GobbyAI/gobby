use super::*;

fn bound(thread: &str, generation: u128) -> CodexThreadSeatSnapshot {
    CodexThreadSeatSnapshot {
        machine_id: Uuid::from_u128(1),
        session_id: Uuid::from_u128(2),
        terminal_id: Uuid::from_u128(3),
        terminal_epoch: "isolated-terminal-epoch".into(),
        row_updated_at: DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap(),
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
            state: snapshot.state.clone(),
        }),
        CodexWorkerEvidence::ProvenDead { .. } | CodexWorkerEvidence::Unknown => None,
    };
    lookup(
        BindingEvidence::Bound(CodexThreadSeatSnapshot {
            state: CodexThreadState::Unknown,
            ..snapshot.clone()
        }),
        provider_read,
        purpose,
    )
}

#[test]
fn shared_actions_require_fresh_bound_thread_state() {
    let old = bound("first-thread", 4);
    let stale_generation = CodexThreadSeatLookup::Bound(bound("first-thread", 5));
    let new_thread = CodexThreadSeatLookup::Bound(bound("second-thread", 4));
    let current = CodexThreadSeatLookup::Bound(old.clone());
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
    let active_read = CodexThreadSeatLookup::Bound(active.clone());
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
        CodexThreadSeatLookup::Bound(loss),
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
