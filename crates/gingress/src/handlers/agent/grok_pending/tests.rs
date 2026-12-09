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
