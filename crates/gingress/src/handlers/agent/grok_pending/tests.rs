use super::{PendingComponent, PendingQueue};
use serde_json::Map;

fn component(index: usize, text: String) -> PendingComponent {
    PendingComponent {
        id: format!("context:example:{index}"),
        parts: vec![("context".to_owned(), text.clone())],
        text,
        message_ids: vec![format!("message-{index}")],
        staged_effects: Map::new(),
    }
}

#[test]
fn grok_pending_context_keeps_overflow_in_storage_order() {
    let mut queue = PendingQueue::default();
    let expected: Vec<_> = (0..65)
        .map(|index| component(index, format!("briefing {index}")))
        .collect();
    for entry in &expected {
        queue.enqueue(entry.clone());
    }
    assert_eq!(queue.pending(), expected.as_slice());
}

#[test]
fn grok_pending_context_keeps_complete_oversized_reason() {
    let mut queue = PendingQueue::default();
    let complete = component(0, "理由 and complete context.\n".repeat(700));
    queue.enqueue(complete.clone());
    assert_eq!(queue.pending(), &[complete]);
}

#[test]
fn grok_pending_context_read_does_not_ack_and_ack_removes_only_represented() {
    let mut queue = PendingQueue::default();
    let first = component(0, "first".to_owned());
    let second = component(1, "second".to_owned());
    queue.enqueue(first.clone());
    queue.enqueue(second.clone());
    assert_eq!(queue.pending(), &[first.clone(), second.clone()]);
    assert_eq!(queue.pending(), &[first.clone(), second]);
    assert!(queue.acknowledge(&["context:example:1".to_owned(), "absent".to_owned()]));
    assert_eq!(queue.pending(), &[first.clone()]);
    assert!(!queue.acknowledge(&["context:example:1".to_owned()]));
    assert_eq!(queue.pending(), &[first]);
}

#[test]
fn grok_pending_context_duplicate_enqueue_preserves_original() {
    let mut queue = PendingQueue::default();
    let original = component(0, "original".to_owned());
    queue.enqueue(original.clone());
    queue.enqueue(component(0, "duplicate".to_owned()));
    assert_eq!(queue.pending(), &[original]);
}
