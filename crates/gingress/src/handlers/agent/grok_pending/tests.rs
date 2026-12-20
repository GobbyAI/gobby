use super::paging::{component_parts, enqueue_within_caps, prepare_flush};
use super::state::PendingState;
use super::{PendingComponent, PendingQueue};
use serde_json::Map;

fn component(index: usize, text: String) -> PendingComponent {
    PendingComponent {
        id: format!("context:example:{index}"),
        parts: vec![("context".to_owned(), text.clone())],
        text,
        message_ids: vec![format!("message-{index}")],
        staged_effects: Map::new(),
        plan_directive: None,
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
    assert_eq!(queue.pending(), std::slice::from_ref(&first));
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

/// A stored page family still blocks a retry of its original until every page is acknowledged.
#[test]
fn grok_paging_retry_preserves_remaining_page_family() {
    let mut original = component(0, "alpha beta".to_owned());
    original.id = "context:例".to_owned();
    let page = |number: usize, text: &str| PendingComponent {
        id: format!("page:{}:context:例:{number}:2", "context:例".len()),
        parts: vec![(format!("context (page {number}/2)"), text.to_owned())],
        text: text.to_owned(),
        message_ids: Vec::new(),
        staged_effects: Map::new(),
        plan_directive: None,
    };
    let pages = [page(1, "alpha "), page(2, "beta")];
    let mut queue = PendingQueue::default();
    for page in &pages {
        queue.enqueue(page.clone());
    }
    assert_eq!(queue.pending(), pages.as_slice());
    assert!(queue.acknowledge(&[pages[0].id.clone()]));
    let mut retry = original;
    retry.text = "replacement".to_owned();
    queue.enqueue(retry);
    assert_eq!(queue.pending(), &pages[1..]);
}

/// `_component_parts` (grok_pending_context.py:193-198): stored labelled parts, the id and
/// text when the parts do not rebuild the text, and nothing for an empty text.
#[test]
fn grok_flush_parts_keep_labels_and_skip_empty_text() {
    let labelled = component(0, "first".to_owned());
    let mut unlabelled = component(1, "second".to_owned());
    unlabelled.parts = vec![("stale".to_owned(), "other".to_owned())];
    let empty = component(2, String::new());
    assert_eq!(
        component_parts(&[labelled, unlabelled, empty]),
        vec![
            ("context".to_owned(), "first".to_owned()),
            ("context:example:1".to_owned(), "second".to_owned()),
        ]
    );
}

/// `_flush_plan` (grok_pending_context.py:579-678) applies no budget: every queued briefing
/// and turn component is represented, in order, however large.
#[test]
fn grok_flush_represents_every_queued_component() {
    let mut state = PendingState::default();
    let briefing = component(0, "briefing".to_owned());
    state.briefing.enqueue(briefing.clone());
    let turn: Vec<_> = (1..=3)
        .map(|index| component(index, "x".repeat(9_000)))
        .collect();
    for entry in &turn {
        state.turn_context.enqueue(entry.clone());
    }
    let flush = prepare_flush(&state)
        .expect("a flush")
        .expect("queued components");
    let expected: Vec<_> = std::iter::once(briefing).chain(turn).collect();
    assert_eq!(flush.represented, expected);
    assert!(
        prepare_flush(&PendingState::default())
            .expect("a flush")
            .is_none()
    );
}

/// Queue-time caps (grok_pending_context.py:414-445): a full briefing refuses the new
/// component, a turn component over 8192 bytes is refused, and the oldest turn components go
/// until at most 32 remain within 16384 bytes.
#[test]
fn grok_queue_caps_apply_at_enqueue() {
    let mut briefing = PendingQueue::default();
    for index in 0..64 {
        assert!(enqueue_within_caps(
            &mut briefing,
            component(index, format!("briefing {index}")),
            true
        ));
    }
    assert!(!enqueue_within_caps(
        &mut briefing,
        component(64, "one too many".to_owned()),
        true
    ));
    assert_eq!(briefing.pending().len(), 64);

    let mut turn = PendingQueue::default();
    assert!(!enqueue_within_caps(
        &mut turn,
        component(0, "x".repeat(8_200)),
        false
    ));
    assert!(turn.pending().is_empty());
    for index in 0..33 {
        assert!(enqueue_within_caps(
            &mut turn,
            component(index, format!("turn {index}")),
            false
        ));
    }
    assert_eq!(turn.pending().len(), 32);
    assert_eq!(turn.pending()[0].id, "context:example:1");

    let mut sized = PendingQueue::default();
    for index in 0..3 {
        assert!(enqueue_within_caps(
            &mut sized,
            component(index, "y".repeat(7_000)),
            false
        ));
    }
    let ids: Vec<_> = sized
        .pending()
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(ids, ["context:example:1", "context:example:2"]);
}
