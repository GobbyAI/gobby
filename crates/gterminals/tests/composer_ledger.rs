//! Differential cases from the Python composer ledger, without terminal I/O.

use gobby_terminals::composer_ledger::{
    BlockReason, ComposerLedger, ComposerRead, Edit, EditSummary, HostEvent, HostResume,
    InputEffect,
};
use gobby_terminals::write::{Kind, Origin, Step};
use serde_json::{Value, json};

const TERMINAL: &str = "terminal-a";
const EPOCH: &str = "epoch-a";
const WRITER: &str = "writer-a";

#[test]
fn daemon_submit_receipt_time_survives_snapshot_roundtrip() -> anyhow::Result<()> {
    let mut ledger = ledger();
    let received_at = 12.5;
    ledger.observe_write(
        TERMINAL,
        Origin::Daemon,
        &step(Kind::Key, "enter"),
        true,
        received_at,
    );
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("composer_ledger.json");
    ledger.save(&path)?;
    let mut restored = ComposerLedger::load(&path)?;
    restored.save(&path)?;

    let written: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(
        written["terminals"][TERMINAL]["daemon_enter_at"].as_f64(),
        Some(received_at)
    );

    let operator_at = 13.5;
    restored.observe_write(
        TERMINAL,
        Origin::Operator,
        &step(Kind::Key, "enter"),
        true,
        operator_at,
    );
    restored.save(&path)?;
    let written: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    assert!(written["terminals"][TERMINAL]["daemon_enter_at"].is_null());
    assert_eq!(
        written["terminals"][TERMINAL]["flagged_at"].as_f64(),
        Some(operator_at)
    );
    Ok(())
}

#[test]
fn submitting_daemon_writes_keep_their_receipt_time_for_delayed_settlement() {
    let text = Step {
        submit: true,
        ..step(Kind::Text, "first prompt")
    };
    for submit in [text, step(Kind::Input, "first prompt\r")] {
        let mut ledger = ledger();
        ledger.observe_write(TERMINAL, Origin::Daemon, &submit, true, 12.5);
        ledger.record_late_submit(TERMINAL, 12.0);
        assert_eq!(ledger.has_pending_submit(TERMINAL), Some(true));

        ledger.observe_write(
            TERMINAL,
            Origin::Operator,
            &step(Kind::Text, "draft"),
            true,
            13.0,
        );
        ledger.record_late_submit(TERMINAL, 12.5);
        assert_eq!(ledger.has_pending_submit(TERMINAL), Some(false));
        assert_eq!(
            ledger.read(TERMINAL),
            ComposerRead::Draft { cursor_only: false }
        );
    }
}

fn ledger() -> ComposerLedger {
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn(TERMINAL, EPOCH);
    ledger
}

fn step(kind: Kind, payload: &str) -> Step {
    Step {
        kind,
        payload: payload.into(),
        submit: false,
    }
}

fn host_input(
    ledger: &mut ComposerLedger,
    seq: u64,
    effect: InputEffect,
    submit: bool,
    edits: &[Edit],
) {
    ledger.observe_host_event(
        EPOCH,
        seq,
        HostEvent::Input {
            terminal_id: TERMINAL,
            effect,
            interrupt: false,
            submit: Some(submit),
            edits: EditSummary::Known(edits),
        },
        Some(WRITER),
        seq as f64,
    );
}

fn control_write(ledger: &mut ComposerLedger, epoch: &str, seq: u64, connection_id: &str) {
    ledger.observe_host_event(
        epoch,
        seq,
        HostEvent::ControlWrite {
            terminal_id: TERMINAL,
            connection_id,
        },
        Some(WRITER),
        seq as f64,
    );
}

#[test]
fn partial_daemon_text_stays_held_until_enter_and_submit_proof() {
    let mut ledger = ledger();
    ledger.observe_write(
        TERMINAL,
        Origin::Daemon,
        &step(Kind::Text, "kickoff"),
        true,
        1.0,
    );
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Held {
            text: Some("kickoff".into()),
            unsubmitted: true
        }
    );

    ledger.observe_write(
        TERMINAL,
        Origin::Daemon,
        &step(Kind::Key, "enter"),
        true,
        2.0,
    );
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Held {
            text: Some("kickoff".into()),
            unsubmitted: false
        }
    );
    ledger.record_submit(TERMINAL, false);
    assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
}

#[test]
fn host_controls_leave_empty_and_cursor_input_marks_a_draft() {
    let mut ledger = ledger();
    host_input(&mut ledger, 1, InputEffect::Control, false, &[]);
    assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
    assert_eq!(ledger.host_cursor(), Some((EPOCH, 1)));

    ledger.observe_host_event(
        EPOCH,
        2,
        HostEvent::Input {
            terminal_id: TERMINAL,
            effect: InputEffect::Cursor,
            interrupt: false,
            submit: Some(false),
            edits: EditSummary::Absent,
        },
        Some(WRITER),
        2.0,
    );
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: true }
    );
    host_input(&mut ledger, 3, InputEffect::Edit, false, &[Edit::Insert(2)]);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
    ledger.release(TERMINAL);
    assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
}

#[test]
fn queued_submit_consumes_only_the_flagged_input() {
    let mut ledger = ledger();
    host_input(&mut ledger, 1, InputEffect::Edit, false, &[Edit::Insert(4)]);
    host_input(&mut ledger, 2, InputEffect::Edit, true, &[Edit::Submit]);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
    ledger.record_queued_submit(TERMINAL, 3.0);
    assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);

    host_input(
        &mut ledger,
        3,
        InputEffect::Edit,
        true,
        &[Edit::Insert(3), Edit::Submit, Edit::Insert(2)],
    );
    ledger.record_queued_submit(TERMINAL, 4.0);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
}

#[test]
fn local_command_requires_current_flagged_submit_and_preserves_live_gap() {
    let mut ledger = ledger();
    host_input(
        &mut ledger,
        1,
        InputEffect::Edit,
        true,
        &[Edit::Insert(5), Edit::Submit],
    );
    assert_eq!(ledger.unconsumed_submit_at(TERMINAL), Some(1.0));
    ledger.record_local_command(TERMINAL, 0.5);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
    ledger.record_local_command(TERMINAL, 1.0);
    assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);

    host_input(
        &mut ledger,
        2,
        InputEffect::Edit,
        true,
        &[Edit::Insert(5), Edit::Submit],
    );
    ledger.block(TERMINAL, BlockReason::Gap);
    ledger.record_local_command(TERMINAL, 3.0);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    ledger.release(TERMINAL);
    assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
}

#[test]
fn replay_deduplicates_and_foreign_writes_fail_closed() {
    let mut ledger = ledger();
    control_write(&mut ledger, EPOCH, 1, WRITER);
    control_write(&mut ledger, EPOCH, 1, "foreign");
    control_write(&mut ledger, "stale-epoch", 2, "foreign");
    assert_eq!(ledger.host_cursor(), Some((EPOCH, 1)));
    assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);

    ledger.resume_host(HostResume {
        epoch: EPOCH,
        seq: 2,
        since: Some(1),
        gap: false,
        composer_floor: Some(1),
        composer_gap: None,
    });
    control_write(&mut ledger, EPOCH, 2, WRITER);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    ledger.resume_host(HostResume {
        epoch: "next-epoch",
        seq: 0,
        since: None,
        gap: false,
        composer_floor: Some(0),
        composer_gap: None,
    });
    assert_eq!(ledger.host_cursor(), Some(("next-epoch", 0)));
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Blocked(BlockReason::Untracked)
    );
}

#[test]
fn fresh_foreign_control_write_blocks_only_its_terminal() {
    let mut ledger = ledger();
    ledger.record_spawn("terminal-b", EPOCH);
    control_write(&mut ledger, EPOCH, 1, "foreign");
    assert_eq!(ledger.host_cursor(), Some((EPOCH, 1)));
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    assert_eq!(ledger.read("terminal-b"), ComposerRead::Empty);
}

#[test]
fn current_host_submit_with_null_edit_summary_leaves_its_draft() {
    let mut ledger = ledger();
    ledger.observe_host_event(
        EPOCH,
        1,
        HostEvent::Input {
            terminal_id: TERMINAL,
            effect: InputEffect::Edit,
            interrupt: false,
            submit: Some(true),
            edits: EditSummary::Unknown,
        },
        Some(WRITER),
        1.0,
    );
    assert_eq!(ledger.unconsumed_submit_at(TERMINAL), None);
    ledger.record_local_command(TERMINAL, 2.0);
    ledger.record_queued_submit(TERMINAL, 2.0);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
}

#[test]
fn an_older_write_receipt_cannot_settle_a_newer_edit() {
    let mut ledger = ledger();
    ledger.observe_write(
        TERMINAL,
        Origin::Operator,
        &step(Kind::Text, "a"),
        true,
        1.0,
    );
    let receipt = ledger.observe_write(
        TERMINAL,
        Origin::Operator,
        &step(Kind::Key, "backspace"),
        false,
        2.0,
    );
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
    let receipt = receipt.expect("an unconfirmed operator edit has a receipt");
    ledger.observe_write(
        TERMINAL,
        Origin::Operator,
        &step(Kind::Text, "new draft"),
        true,
        3.0,
    );
    ledger.confirm_write(receipt);
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
}

#[test]
fn current_python_state_round_trips_without_reversible_edit_history() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("composer_ledger.json");
    // Mirrors ComposerLedger.to_state() and asdict(_Entry) in the Python oracle.
    let state = json!({
        "version": 1,
        "seq": 3,
        "host": [EPOCH, 8],
        "terminals": {
            (TERMINAL): {
                "clean_seq": 1, "human_seq": 3, "typed_seq": 3,
                "unsafe": null, "unsafe_seq": 0, "flagged_seq": 0,
                "unflagged_seq": 0, "pending_seq": 0, "pending_text": null,
                "wait_clean": null, "dialog_seq": 0, "dialog_interrupt": false,
                "interrupt_prior_human_seq": null, "interrupt_at": null, "flagged_at": null,
                "edit_count": 1, "edit_anchor": 1, "edit_source": "host"
            }
        }
    });
    std::fs::write(&path, serde_json::to_vec(&state)?)?;
    let mut ledger = ComposerLedger::load(&path)?;
    assert_eq!(ledger.host_cursor(), Some((EPOCH, 8)));
    ledger.save(&path)?;
    let written: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(written["version"], 1);
    assert_eq!(written["host"], state["host"]);
    assert_eq!(written["terminals"][TERMINAL]["human_seq"], 3);
    assert!(written["terminals"][TERMINAL]["edit_count"].is_null());

    let mut timestamped = state;
    timestamped["terminals"][TERMINAL]["daemon_enter_at"] = json!(12.5);
    std::fs::write(&path, serde_json::to_vec(&timestamped)?)?;
    ComposerLedger::load(&path)?.save(&path)?;
    let written: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(written["terminals"][TERMINAL]["daemon_enter_at"], 12.5);

    host_input(
        &mut ledger,
        9,
        InputEffect::Edit,
        false,
        &[Edit::EraseLeft(1)],
    );
    assert_eq!(
        ledger.read(TERMINAL),
        ComposerRead::Draft { cursor_only: false }
    );
    Ok(())
}
