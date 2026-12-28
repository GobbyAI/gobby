use std::time::Instant;

use std::path::PathBuf;

use serde_json::{Map, Value};

use super::{push_semantic_frame, push_terminal_ansi, resolved_spawn_cwd, spawn_fingerprint};
use crate::host::backpressure::FrameMailbox;
use crate::host::state::Attachment;
use crate::protocol::render_ansi::BlitEncoder;
use crate::protocol::{CellData, FrameData, RenderEncoding, ServerMessage, TerminalFrame};

#[test]
fn clean_env_legacy_spawn_fingerprint_preserves_the_prior_value() {
    let fingerprint = spawn_fingerprint(
        &["/bin/sh".into(), "-c".into(), "true".into()],
        &[("FIXTURE".into(), "value".into())],
        &PathBuf::from("/tmp"),
        (24, 80),
        "reservation",
        "reserve-key",
    );
    assert_eq!(fingerprint, 0x4b68_0ca4_b2fd_7920);
}

fn cell(symbol: &str, fg: u32) -> CellData {
    styled_cell(symbol, fg, 0, 0)
}

fn styled_cell(symbol: &str, fg: u32, bg: u32, modifier: u16) -> CellData {
    CellData {
        symbol: symbol.to_owned(),
        fg,
        bg,
        modifier,
        skip: false,
        hyperlink: None,
    }
}

fn frame(cells: Vec<CellData>) -> FrameData {
    FrameData {
        cells,
        width: 3,
        height: 2,
        cursor: None,
        hyperlinks: Vec::new(),
        graphics: Vec::new(),
        modes: crate::protocol::PaneModes::default(),
    }
}

fn attachment() -> (Attachment, FrameMailbox) {
    let mailbox = FrameMailbox::new();
    let att = Attachment {
        id: 1,
        host_terminal_id: "ht-1".to_owned(),
        encoding: RenderEncoding::TerminalAnsi,
        rows: 2,
        cols: 3,
        scroll: 0,
        view_revision: 0,
        reservation_id: None,
        is_proxy: false,
        client_attachment_id: None,
        mailbox: mailbox.clone(),
        last_send: Instant::now(),
        desynced: true,
        delta_len: 0,
        delta_bytes: 0,
        last_semantic_frame: None,
        built_generation: None,
        encoder: BlitEncoder::new(),
        declared_theme: None,
    };
    (att, mailbox)
}

fn terminal_frame(mailbox: &FrameMailbox) -> TerminalFrame {
    match mailbox.try_pop().expect("a frame was queued") {
        ServerMessage::Terminal(frame) => frame,
        other => panic!("expected a terminal frame, got {other:?}"),
    }
}

#[test]
fn semantic_frame_tracks_content_and_resyncs_after_overflow() {
    let (mut att, mailbox) = attachment();
    let first = frame(vec![cell("A", 0); 6]);
    assert!(push_semantic_frame(&mut att, first.clone(), usize::MAX));
    assert!(matches!(mailbox.try_pop(), Some(ServerMessage::Frame(sent)) if sent == first));
    mailbox.note_drain();
    assert!(!push_semantic_frame(&mut att, first.clone(), usize::MAX));
    assert!(mailbox.try_pop().is_none());

    let changed = frame(vec![cell("B", 0); 6]);
    assert!(push_semantic_frame(&mut att, changed.clone(), 1));
    assert!(att.desynced);
    assert!(mailbox.try_pop().is_none());
    assert!(push_semantic_frame(&mut att, changed.clone(), usize::MAX));
    assert!(matches!(mailbox.try_pop(), Some(ServerMessage::Frame(sent)) if sent == changed));
    mailbox.note_drain();
    assert!(!att.desynced);
    assert!(!push_semantic_frame(&mut att, changed, usize::MAX));
}

#[test]
fn first_push_is_a_full_paint_with_real_cell_colors() {
    let (mut att, mailbox) = attachment();
    // Packed 24-bit colours, as `the terminal SGR parser` stores terminal SGR 38;2 / 48;2.
    let red = 0x02_00_00_00 | 0xff_00_00;
    let navy = 0x02_00_00_00 | 0x00_40_80;
    let bold = 1;
    let painted = frame(vec![styled_cell("A", red, navy, bold); 6]);

    assert!(push_terminal_ansi(&mut att, &painted, 7, usize::MAX));

    let sent = terminal_frame(&mailbox);
    assert!(sent.full);
    assert_eq!((sent.seq, sent.width, sent.height), (7, 3, 2));
    let text = String::from_utf8(sent.bytes).unwrap();
    assert_eq!(text.matches('A').count(), 6);
    assert!(
        text.contains("\x1b[0;1;38;2;255;0;0;48;2;0;64;128m"),
        "cell modifier, fg and bg must be encoded: {text:?}"
    );
    assert!(!text.contains("38;2;255;255;255m\x1b[48;2;0;0;0m"));
    assert!(!text.contains("38;2;0;0;0m\x1b[48;2;255;255;255m"));
    assert!(!att.desynced);
}

#[test]
fn unchanged_frame_sends_nothing_and_a_change_sends_a_delta() {
    let (mut att, mailbox) = attachment();
    let painted = frame(vec![cell("A", 0); 6]);
    assert!(push_terminal_ansi(&mut att, &painted, 1, usize::MAX));
    let full_len = terminal_frame(&mailbox).bytes.len();

    assert!(!push_terminal_ansi(&mut att, &painted, 2, usize::MAX));
    assert!(
        mailbox.try_pop().is_none(),
        "unchanged frame must not repaint"
    );

    let mut changed = painted.clone();
    changed.cells[4] = cell("B", 0);
    assert!(push_terminal_ansi(&mut att, &changed, 3, usize::MAX));
    let delta = terminal_frame(&mailbox);
    assert!(!delta.full);
    assert!(delta.bytes.len() < full_len);
    let text = String::from_utf8(delta.bytes).unwrap();
    assert_eq!(text.matches('B').count(), 1);
    assert_eq!(text.matches('A').count(), 0);
}

#[test]
fn overflow_replaces_queued_deltas_with_one_keyframe() {
    let (mut att, mailbox) = attachment();
    let painted = frame(vec![cell("A", 0); 6]);
    assert!(push_terminal_ansi(&mut att, &painted, 1, usize::MAX));
    let cap = mailbox.queued_bytes();

    let mut changed = painted.clone();
    changed.cells[0] = cell("B", 0);
    assert!(
        push_terminal_ansi(&mut att, &changed, 2, cap),
        "overflow still queues a replacement keyframe"
    );
    assert!(
        !att.desynced,
        "a queued replacement keyframe is the resync, so nothing more is owed"
    );

    let repaint = terminal_frame(&mailbox);
    assert!(repaint.full);
    assert!(mailbox.try_pop().is_none(), "queue holds one keyframe");
    let text = String::from_utf8(repaint.bytes).unwrap();
    assert_eq!(text.matches('A').count(), 5);
    assert_eq!(text.matches('B').count(), 1);

    let mut again = changed.clone();
    again.cells[1] = cell("C", 0);
    assert!(push_terminal_ansi(&mut att, &again, 3, cap));
    assert!(
        !terminal_frame(&mailbox).full,
        "the next change after a replacement is a delta, not a repeated repaint"
    );
}

#[test]
fn missing_spawn_cwd_uses_the_process_directory() {
    let process = std::env::current_dir().expect("process directory");
    let missing = resolved_spawn_cwd(&Map::new());
    assert_eq!(missing, process);
    assert_ne!(missing, std::env::temp_dir());

    let mut extra = Map::new();
    extra.insert("cwd".into(), Value::Null);
    assert_eq!(resolved_spawn_cwd(&extra), process);
    extra.insert("cwd".into(), Value::String(String::new()));
    assert_eq!(resolved_spawn_cwd(&extra), process);
    extra.insert("cwd".into(), Value::String("/repo".into()));
    assert_eq!(resolved_spawn_cwd(&extra), PathBuf::from("/repo"));
}
