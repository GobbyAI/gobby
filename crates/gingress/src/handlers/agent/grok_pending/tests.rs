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

#[test]
fn grok_paging_stages_stable_pages_and_final_metadata() {
    use crate::adapters::degradation::ContextPiece;

    let mut entry = component(0, "alpha beta".to_owned());
    entry.id = "context:例".to_owned();
    entry
        .staged_effects
        .insert("example".to_owned(), serde_json::json!(true));
    let pages = super::paging::stage_component(&entry, 100, |part, body, _| {
        assert_eq!(part, "context");
        assert_eq!(body, "alpha beta");
        Ok(["alpha ", "beta"]
            .into_iter()
            .enumerate()
            .map(|(index, chunk)| ContextPiece {
                part: part.to_owned(),
                body: chunk.to_owned(),
                number: index + 1,
                total: 2,
            })
            .collect())
    })
    .unwrap();
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].id, "page:11:context:例:1:2");
    assert_eq!(pages[1].id, "page:11:context:例:2:2");
    assert_eq!(pages[0].text, "[context (page 1/2)]\nalpha ");
    assert_eq!(pages[1].text, "[context (page 2/2)]\nbeta");
    assert!(pages[0].message_ids.is_empty());
    assert!(pages[0].staged_effects.is_empty());
    assert_eq!(pages[1].message_ids, entry.message_ids);
    assert_eq!(pages[1].staged_effects, entry.staged_effects);
    for page in pages {
        let reloaded: PendingComponent =
            serde_json::from_value(serde_json::to_value(&page).unwrap()).unwrap();
        let staged = super::paging::stage_component(&reloaded, 100, |_, _, _| {
            panic!("stored page must not be split again")
        })
        .unwrap();
        assert_eq!(staged, vec![page]);
    }
}

#[test]
fn grok_paging_legacy_parts_mismatch_uses_complete_text() {
    use crate::adapters::degradation::ContextPiece;

    let mut entry = component(0, "complete canonical text".to_owned());
    entry.parts = vec![("old".to_owned(), "incomplete".to_owned())];
    let pages = super::paging::stage_component(&entry, 100, |part, body, _| {
        assert_eq!(part, entry.id);
        assert_eq!(body, entry.text);
        Ok(vec![ContextPiece {
            part: part.to_owned(),
            body: body.to_owned(),
            number: 0,
            total: 0,
        }])
    })
    .unwrap();
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].id, entry.id);
    assert_eq!(pages[0].text, entry.text);
    assert_eq!(pages[0].message_ids, entry.message_ids);
}
