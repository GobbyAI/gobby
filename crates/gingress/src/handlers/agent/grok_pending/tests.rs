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

#[test]
fn grok_paging_selects_ordered_prefix_and_reports_withheld_count() {
    let mut briefing = PendingQueue::default();
    let mut turn = PendingQueue::default();
    for index in 0..65 {
        briefing.enqueue(component(index, format!("briefing {index}")));
    }
    for index in 65..67 {
        turn.enqueue(component(index, format!("turn {index}")));
    }
    let selected = super::paging::select_prefix(&briefing, &turn).unwrap();
    assert_eq!(selected.pieces.len(), 64);
    assert_eq!(selected.queued_after, 3);
    for (index, (id, piece)) in selected.pieces.iter().enumerate() {
        assert_eq!(id, &format!("context:example:{index}"));
        assert_eq!(piece.part, "context");
        assert_eq!(piece.body, format!("briefing {index}"));
        assert_eq!((piece.number, piece.total), (0, 0));
    }
    assert_eq!(briefing.pending().len(), 65);
    assert_eq!(turn.pending().len(), 2);
}

#[test]
fn grok_paging_turn_budget_defers_first_nonfitting_and_suffix() {
    let mut briefing = PendingQueue::default();
    briefing.enqueue(component(0, "briefing".to_owned()));
    let mut turn = PendingQueue::default();
    turn.enqueue(component(1, "a".repeat(8_000)));
    turn.enqueue(component(2, "b".repeat(8_000)));
    turn.enqueue(component(3, "c".repeat(1_000)));
    turn.enqueue(component(4, "small".to_owned()));
    let selected = super::paging::select_prefix(&briefing, &turn).unwrap();
    assert_eq!(selected.pieces.len(), 3);
    assert_eq!(selected.queued_after, 2);
    assert_eq!(selected.pieces[2].0, "context:example:2");
    assert_eq!(turn.pending().len(), 4);

    let mut turn = PendingQueue::default();
    turn.enqueue(component(5, "例".repeat(3_000)));
    turn.enqueue(component(6, "small".to_owned()));
    let selected = super::paging::select_prefix(&briefing, &turn).unwrap();
    assert_eq!(selected.pieces.len(), 1);
    assert_eq!(selected.queued_after, 2);
    assert_eq!(turn.pending().len(), 2);

    let mut turn = PendingQueue::default();
    for index in 7..40 {
        turn.enqueue(component(index, "small".to_owned()));
    }
    let selected = super::paging::select_prefix(&briefing, &turn).unwrap();
    assert_eq!(selected.pieces.len(), 33);
    assert_eq!(selected.queued_after, 1);
    assert_eq!(selected.pieces[32].0, "context:example:38");
    assert_eq!(turn.pending().len(), 33);
}

#[test]
fn grok_paging_promotes_oversized_turn_suffix_for_bounded_delivery() {
    use super::state::{PendingState, acknowledge_variables};
    use crate::adapters::degradation::ContextPiece;

    let fixture: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/hook2_pending_context_waivers.json"
    )))
    .unwrap();
    let case = &fixture["case"];
    let oversized = case["oversized_character"]
        .as_str()
        .unwrap()
        .repeat(usize::try_from(case["repeat"].as_u64().unwrap()).unwrap());
    let expected: Vec<Vec<String>> = serde_json::from_value(case["flushes"].clone()).unwrap();
    let entries = [
        component(0, "briefing".to_owned()),
        component(1, "turn prefix".to_owned()),
        component(2, oversized),
        component(3, "turn suffix".to_owned()),
    ];
    let mut state = PendingState::default();
    state.briefing.enqueue(entries[0].clone());
    for entry in &entries[1..] {
        state.turn_context.enqueue(entry.clone());
    }
    let mut represented = Vec::new();
    for (index, expected_ids) in expected.iter().enumerate() {
        let flush = super::paging::prepare_flush(
            &mut state,
            9_950,
            |part, body, _| {
                Ok(vec![ContextPiece {
                    part: part.to_owned(),
                    body: body.to_owned(),
                    number: 0,
                    total: 0,
                }])
            },
            |pieces, queued_after, _| {
                if index == 0 {
                    assert_eq!(queued_after, 2);
                }
                let count = if index == 0 { pieces.len() } else { 1 };
                let selected = &pieces[..count];
                let mut text = selected
                    .iter()
                    .map(|(_, piece)| piece.body.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if pieces.len() - count + queued_after > 0 {
                    text.push_str("\n\ncontext continues on the next delivery");
                }
                Ok((text, selected.iter().map(|(id, _)| id.clone()).collect()))
            },
        )
        .unwrap()
        .unwrap();
        let ids: Vec<_> = flush
            .represented
            .iter()
            .map(|item| item.id.clone())
            .collect();
        assert_eq!(&ids, expected_ids);
        for item in &flush.represented {
            assert!(flush.text.contains(&item.text));
        }
        represented.extend(flush.represented);
        if index == 0 {
            // The shipped-but-unacked prefix also remains ahead of the deferred suffix.
            assert_eq!(state.briefing.pending(), entries.as_slice());
            assert!(state.turn_context.pending().is_empty());
        }
        let mut variables = Map::new();
        state.write_variables(&mut variables).unwrap();
        assert!(acknowledge_variables(&mut variables, &ids).unwrap());
        state = PendingState::from_variables(&variables).unwrap();
    }
    assert_eq!(represented, entries);
    assert!(state.briefing.pending().is_empty());
    assert!(state.turn_context.pending().is_empty());
}

#[test]
fn grok_paging_retry_preserves_remaining_page_family() {
    use crate::adapters::degradation::ContextPiece;

    let mut original = component(0, "alpha beta".to_owned());
    original.id = "context:例".to_owned();
    let pages = super::paging::stage_component(&original, 100, |part, _, _| {
        Ok(["alpha ", "beta"]
            .into_iter()
            .enumerate()
            .map(|(index, body)| ContextPiece {
                part: part.to_owned(),
                body: body.to_owned(),
                number: index + 1,
                total: 2,
            })
            .collect())
    })
    .unwrap();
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
