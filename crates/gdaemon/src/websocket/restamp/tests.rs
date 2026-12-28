use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use super::*;

const WORKSPACE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const MIB: usize = 1024 * 1024;

fn fragment(sequence: u64, index: u64, payload: &str) -> String {
    json!({
        "type": FRAGMENT,
        "event": WORKSPACE_EVENT,
        "terminal_id": WORKSPACE,
        "attachment_id": WORKSPACE,
        "message_seq": sequence,
        "fragment_index": index,
        "more": true,
        "encoding": "utf8-b64",
        "payload": payload,
    })
    .to_string()
}

fn accept(sets: &mut Sets, frame: &str) -> Vec<Op> {
    let filter = json!({"type": WORKSPACE_EVENT, "workspace_id": WORKSPACE});
    let mut out = Vec::new();
    sets.accept(&filter, frame, Some(&Weak::new()), Instant::now(), &mut out);
    out
}

fn losses(ops: &[Op]) -> Vec<(&'static str, u64)> {
    ops.iter()
        .map(|op| match op {
            Op::Lost(lost) => (lost.reason, lost.fragments),
            _ => panic!("only a loss is expected"),
        })
        .collect()
}

fn open(sets: &Sets) -> Vec<u64> {
    sets.open.iter().map(|set| set.message_seq).collect()
}

#[test]
fn the_fragment_after_the_count_limit_loses_the_event() {
    let mut sets = Sets::default();
    let blank = STANDARD.encode(" ");
    for index in 0..MAX_FRAGMENTS_PER_SET {
        assert!(accept(&mut sets, &fragment(1, index, &blank)).is_empty());
    }
    assert_eq!(sets.held(), MAX_FRAGMENTS_PER_SET as usize);

    let over = accept(&mut sets, &fragment(1, MAX_FRAGMENTS_PER_SET, &blank));
    assert_eq!(losses(&over), [(FRAGMENTS, MAX_FRAGMENTS_PER_SET)]);
    assert_eq!(sets.held(), 0);

    let tail = accept(&mut sets, &fragment(1, MAX_FRAGMENTS_PER_SET + 1, &blank));
    assert!(
        tail.is_empty(),
        "the tail neither opens a set nor closes a socket"
    );
    assert!(sets.open.is_empty());
}

#[test]
fn the_total_byte_limit_loses_the_oldest_event_only() {
    let mut sets = Sets::default();
    let chunk = STANDARD.encode(vec![b' '; 13 * MIB]);
    for sequence in 1..=4 {
        assert!(accept(&mut sets, &fragment(sequence, 0, &chunk)).is_empty());
    }
    assert_eq!(sets.held(), 52 * MIB);

    let over = accept(&mut sets, &fragment(5, 0, &chunk));
    assert_eq!(losses(&over), [(TOTAL_BYTES, 1)]);
    assert_eq!(open(&sets), [2, 3, 4, 5]);
    assert_eq!(sets.held(), 52 * MIB);
}

#[test]
fn a_new_lease_loses_the_events_of_the_old_one() {
    let mut sets = Sets::default();
    assert!(accept(&mut sets, &fragment(1, 0, &STANDARD.encode(" "))).is_empty());
    let mut out = Vec::new();
    sets.keep_lease(Some(&Weak::new()), &mut out);
    assert!(out.is_empty(), "the same lease keeps its events");
    sets.keep_lease(None, &mut out);
    assert_eq!(losses(&out), [(LEASE_CHANGED, 1)]);
}
