use anyhow::{Context, Result};
use gobby_agents::host::AttentionHost;
use gobby_terminals::composer_ledger::{
    BlockReason, ComposerLedger, ComposerRead, EditSummary, HostEvent, HostResume, InputEffect,
};
use gobby_terminals::control::Inventory;
use gobby_terminals::host::EpochSnapshot;
use gobby_terminals::reconcile::{Observation, match_reconciled_inventory};
use gobby_terminals::repository::{self, session_binding};
use serde_json::json;
use std::sync::Arc;

use super::composer_feed::{control_event, follow_fixture};
use super::{
    ComposerState, EPOCH, Interrupt, LOCAL, PROJECT, Rig, delivered, id, load_ledger, skipped,
    wake_typed,
};

const SAVED: u64 = 41;
const ACK: u64 = 43;
const FLOOR: u64 = 0;

fn observe_control(ledger: &mut ComposerLedger, key: &str, seq: u64) {
    ledger.observe_host_event(
        EPOCH,
        seq,
        HostEvent::Input {
            terminal_id: key,
            effect: InputEffect::Control,
            interrupt: false,
            submit: Some(false),
            edits: EditSummary::Absent,
        },
        None,
        1.0,
    );
}

fn saved_ledger(key: &str) -> ComposerLedger {
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn(key, EPOCH);
    observe_control(&mut ledger, key, SAVED);
    assert_eq!(ledger.host_cursor(), Some((EPOCH, SAVED)));
    assert_eq!(ledger.read_for_delivery(key), ComposerRead::Empty);
    ledger
}

fn restart(ledger: &ComposerLedger) -> Result<ComposerLedger> {
    let home = tempfile::tempdir()?;
    let runtime = home.path().join("runtime");
    std::fs::create_dir(&runtime)?;
    ledger.save(&runtime.join("composer_ledger.json"))?;
    Ok(load_ledger(home.path()))
}

#[test]
fn direct_control_write_blocks_empty_live_and_across_restart() -> Result<()> {
    let terminal = id(609).to_string();
    let saved = saved_ledger(&terminal);
    let observe_direct_write = |ledger: &mut ComposerLedger| {
        ledger.observe_host_event(
            EPOCH,
            SAVED + 1,
            HostEvent::ControlWrite {
                terminal_id: &terminal,
                connection_id: "direct-client",
            },
            None,
            2.0,
        );
    };
    let blocked = ComposerRead::Blocked(BlockReason::Gap);
    let mut live = saved_ledger(&terminal);
    observe_direct_write(&mut live);
    assert_eq!(live.read_for_delivery(&terminal), blocked);

    let mut replay = restart(&saved)?;
    replay.resume_host(HostResume {
        epoch: EPOCH,
        seq: SAVED + 1,
        since: Some(SAVED),
        gap: false,
        composer_floor: Some(FLOOR),
        composer_gap: None,
    });
    observe_direct_write(&mut replay);
    assert_eq!(replay.read_for_delivery(&terminal), blocked);

    let mut missing_event = restart(&saved)?;
    missing_event.resume_host(HostResume {
        epoch: EPOCH,
        seq: SAVED + 2,
        since: Some(SAVED),
        gap: true,
        composer_floor: Some(SAVED + 1),
        composer_gap: None,
    });
    assert_eq!(missing_event.read_for_delivery(&terminal), blocked);
    Ok(())
}

#[tokio::test]
async fn restart_then_same_epoch_handover_preserves_confirmed_empty() -> Result<()> {
    let (session, terminal) = (id(600), id(601));
    let key = terminal.to_string();
    let saved = saved_ledger(&key);
    let continuous = || HostResume {
        epoch: EPOCH,
        seq: ACK,
        since: Some(SAVED),
        gap: false,
        composer_floor: Some(FLOOR),
        composer_gap: None,
    };
    let replay = |ledger: &mut ComposerLedger| {
        for seq in (SAVED + 1)..=ACK {
            observe_control(ledger, &key, seq);
        }
    };

    // The generation 4-to-5 ACK and replay are sufficient when connected to the ledger.
    let mut explicitly_subscribed = restart(&saved)?;
    explicitly_subscribed.resume_host(continuous());
    replay(&mut explicitly_subscribed);
    assert_eq!(
        explicitly_subscribed.read_for_delivery(&key),
        ComposerRead::Empty
    );

    let rig = Rig::published(restart(&saved)?).await?;
    rig.publish()?;
    rig.hub
        .session(session, "idle", 0, "terminal", None)
        .await?;
    rig.hub
        .terminal(terminal, LOCAL, PROJECT, "live", Some(session))
        .await?;
    rig.hub.message(session, None).await?;
    let _feed = follow_fixture(
        Arc::clone(&rig.pane.ledger),
        json!({"epoch": EPOCH, "seq": ACK, "gap": false, "composer_floor": FLOOR}),
        Some(SAVED),
        ((SAVED + 1)..=ACK)
            .map(|seq| control_event(EPOCH, seq, &key))
            .collect(),
    )
    .await?;

    let activity = {
        let mut locked = rig
            .host()
            .lock_terminal(&key)
            .await
            .context("the published host locks the bound live terminal")?;
        locked.activity(session).await
    };
    let wake = rig.dispatch(session).await?;
    assert_eq!(
        (activity.state, wake, rig.pane.writes()),
        (ComposerState::Empty, delivered(), wake_typed()),
        "production subscription ACK receiver missing: generation=4->5, \
         saved_cursor={SAVED}, ack_seq={ACK}, composer_floor={FLOOR}"
    );
    Ok(())
}

#[test]
fn restart_handover_ack_behind_saved_cursor_names_gap_branch() -> Result<()> {
    let key = id(601).to_string();
    let mut ledger = restart(&saved_ledger(&key))?;
    let ack = SAVED - 1;
    ledger.resume_host(HostResume {
        epoch: EPOCH,
        seq: ack,
        since: Some(SAVED),
        gap: true,
        composer_floor: Some(FLOOR),
        composer_gap: Some(&[]),
    });
    let branch = "(a): ACK seq behind saved cursor";
    let outcome = ledger.read_for_delivery(&key);
    println!(
        "{branch}, saved_cursor={SAVED}, ack_seq={ack}, composer_floor={FLOOR}, outcome={outcome:?}"
    );
    assert_eq!(outcome, ComposerRead::Blocked(BlockReason::Gap), "{branch}");
    assert_eq!(ledger.host_cursor(), Some((EPOCH, ack)));
    Ok(())
}

#[tokio::test]
async fn surviving_pane_keeps_binding_across_restart_handover() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = (id(610), id(611));
    let host_slot = format!("wake-{terminal}");
    rig.hub
        .session(session, "idle", 0, "terminal", None)
        .await?;
    rig.hub
        .terminal(terminal, LOCAL, PROJECT, "live", None)
        .await?;
    rig.pane
        .execute(
            "UPDATE terminals SET process = $2 WHERE id = $1",
            &[
                &terminal,
                &json!({"host_terminal_id": host_slot, "pgid": 123, "start_time": 7.0}),
            ],
        )
        .await;
    let bound = rig
        .hub
        .pool
        .transaction(None, async |tx| {
            session_binding::bind_session(tx, terminal, session, PROJECT, None).await
        })
        .await?;
    assert!(matches!(bound, session_binding::BindOutcome::Bound { .. }));

    // Exercise the inventory matcher used by host recovery with the carried child identity.
    // The full supervisor recovery path needs an authenticated control endpoint and lease.
    let epochs = EpochSnapshot {
        machine_id: LOCAL,
        current_epoch: Some(EPOCH.into()),
        exited_epochs: Default::default(),
    };
    let mut inventory = Inventory {
        epoch: EPOCH.into(),
        seq: SAVED,
        terminals: vec![json!({
            "terminal_id": terminal,
            "spawn_key": host_slot,
            "host_terminal_id": host_slot,
            "pgid": 123,
            "start_time": 7.0,
            "commit_state": "committed",
        })],
    };
    *rig.pane.ledger.lock().await = saved_ledger(&terminal.to_string());
    let mut _feed = None;
    for seq in [SAVED, ACK] {
        if seq == ACK {
            _feed = Some(
                follow_fixture(
                    Arc::clone(&rig.pane.ledger),
                    json!({"epoch": EPOCH, "seq": ACK, "gap": false, "composer_floor": FLOOR}),
                    Some(SAVED),
                    ((SAVED + 1)..=ACK)
                        .map(|seq| control_event(EPOCH, seq, &terminal.to_string()))
                        .collect(),
                )
                .await?,
            );
        }
        inventory.seq = seq;
        let rows = rig
            .hub
            .pool
            .transaction(None, async |tx| {
                repository::list_reconcilable(tx, LOCAL).await
            })
            .await?;
        let matched =
            match_reconciled_inventory(LOCAL, &epochs, Observation::Accepted(&inventory), &rows)?;
        assert_eq!(matched.len(), 1, "inventory seq={seq}");
        assert_eq!(matched[0].session_id, Some(session), "inventory seq={seq}");
    }

    let capture = crate::terminal_tools::terminal_for_session(
        &rig.hub.pool,
        &session.to_string(),
        Some(PROJECT),
        "terminal",
        None,
        false,
    )
    .await?;
    assert_eq!(capture.map(|row| row.id), Some(terminal), "capture route");
    // Release currently delegates to the worker. Verify its native bound-row equivalent.
    let release = rig
        .hub
        .pool
        .transaction(None, async |tx| {
            session_binding::live_for_session(tx, session).await
        })
        .await?;
    assert_eq!(release, Some(terminal), "release bound-row lookup");
    Ok(())
}

#[test]
fn unsafe_subscription_changes_fail_closed() {
    let key = id(601).to_string();
    let safe_ack = || HostResume {
        epoch: EPOCH,
        seq: ACK,
        since: Some(SAVED),
        gap: false,
        composer_floor: Some(FLOOR),
        composer_gap: None,
    };
    for (scenario, resume, expected) in [
        (
            "new epoch clears the old entry",
            HostResume {
                epoch: "replacement",
                ..safe_ack()
            },
            BlockReason::Untracked,
        ),
        (
            "gap without a complete proof",
            HostResume {
                gap: true,
                ..safe_ack()
            },
            BlockReason::Gap,
        ),
        (
            "composer floor ahead of the saved cursor",
            HostResume {
                composer_floor: Some(SAVED + 1),
                ..safe_ack()
            },
            BlockReason::Gap,
        ),
    ] {
        let mut ledger = saved_ledger(&key);
        ledger.resume_host(resume);
        for seq in (SAVED + 1)..=ACK {
            observe_control(&mut ledger, &key, seq);
        }
        assert_eq!(
            ledger.read_for_delivery(&key),
            ComposerRead::Blocked(expected),
            "{scenario}"
        );
    }
}

#[tokio::test]
async fn protected_composers_refuse_writes() -> Result<()> {
    let rig = Rig::new().await?;
    for (number, reason) in [
        (620, BlockReason::Interrupt),
        (630, BlockReason::ProviderLimit),
    ] {
        let (session, terminal) = rig.seat(number).await?;
        rig.pane
            .ledger
            .lock()
            .await
            .block(&terminal.to_string(), reason);
        assert_eq!(
            rig.dispatch(session).await?,
            skipped("composer_unconfirmed")
        );
    }

    let (session, terminal) = rig.seat(640).await?;
    rig.pane.fire(Interrupt::Draft(terminal)).await;
    let draft = rig.ledger(terminal).await;
    assert!(matches!(draft, ComposerRead::Draft { .. }));
    assert_eq!(rig.dispatch(session).await?, skipped("composer_occupied"));
    assert_eq!(rig.ledger(terminal).await, draft);

    let (session, terminal) = rig.seat(650).await?;
    rig.pane.ledger.lock().await.observe_host_event(
        EPOCH,
        1,
        HostEvent::Exited {
            terminal_id: &terminal.to_string(),
        },
        None,
        1.0,
    );
    assert_eq!(
        rig.ledger(terminal).await,
        ComposerRead::Blocked(BlockReason::Untracked)
    );
    assert_eq!(
        rig.dispatch(session).await?,
        skipped("composer_unconfirmed")
    );
    assert!(rig.pane.writes().is_empty());
    Ok(())
}
