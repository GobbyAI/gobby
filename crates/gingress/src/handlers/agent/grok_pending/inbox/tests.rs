use super::{PendingInboxDecision, classify_pending_delivery, requeue_current};
use crate::handlers::agent::grok_pending::state::{BRIEFING_VARIABLE, DELIVERY_VARIABLE};
use serde_json::{Map, Value, json};

const ENVELOPE: &str = "selected";

fn component(id: &str, text: &str) -> Value {
    json!({"id": id, "text": text, "message_ids": []})
}

fn delivery(envelope: &str, components: Vec<Value>) -> Value {
    json!({"envelope_id": envelope, "components": components})
}

fn variables() -> Map<String, Value> {
    Map::from_iter([
        (
            DELIVERY_VARIABLE.to_owned(),
            delivery(ENVELOPE, vec![component("claimed", "first")]),
        ),
        (
            BRIEFING_VARIABLE.to_owned(),
            json!([component("queued", "later")]),
        ),
        ("unrelated".to_owned(), json!({"keep": true})),
    ])
}

#[test]
fn grok_pending_inbox_young_match_is_retained() {
    let state = variables();
    let original = state.clone();
    for age in [0.0, 3599.999] {
        assert_eq!(
            classify_pending_delivery(state.get(DELIVERY_VARIABLE), ENVELOPE, age).unwrap(),
            Some(PendingInboxDecision::Retain)
        );
    }
    assert_eq!(state, original);
}

#[test]
fn grok_pending_inbox_boundary_and_older_select_requeue() {
    let state = variables();
    for age in [3600.0, 3601.0] {
        assert_eq!(
            classify_pending_delivery(state.get(DELIVERY_VARIABLE), ENVELOPE, age).unwrap(),
            Some(PendingInboxDecision::Requeued)
        );
        assert_eq!(
            classify_pending_delivery(state.get(DELIVERY_VARIABLE), "different", age).unwrap(),
            None
        );
        assert_eq!(
            classify_pending_delivery(None, ENVELOPE, age).unwrap(),
            None
        );
    }
}

#[test]
fn grok_pending_inbox_expired_requeues_losslessly_in_source_order() {
    let mut state = variables();
    let claimed = component("claimed", "first");
    let page = component("page:6:origin:1:2", "piece");
    let queued = component("queued", "later");
    let origin = component("origin", "whole");
    state.insert(
        DELIVERY_VARIABLE.to_owned(),
        delivery(ENVELOPE, vec![claimed.clone(), page.clone()]),
    );
    state.insert(
        BRIEFING_VARIABLE.to_owned(),
        json!([component("claimed", "discard"), queued, origin, queued]),
    );
    let (result, changed) = requeue_current(&mut state, ENVELOPE);
    assert_eq!(result.unwrap(), Some(PendingInboxDecision::Requeued));
    assert!(changed);
    assert_eq!(
        state[BRIEFING_VARIABLE],
        json!([claimed, page, queued, origin, queued])
    );
    assert!(!state.contains_key(DELIVERY_VARIABLE));
    assert_eq!(state["unrelated"], json!({"keep": true}));
}

#[test]
fn grok_pending_inbox_stale_read_does_not_write_replaced_delivery() {
    let snapshot = variables();
    assert_eq!(
        classify_pending_delivery(snapshot.get(DELIVERY_VARIABLE), ENVELOPE, 3600.0).unwrap(),
        Some(PendingInboxDecision::Requeued)
    );
    for current in [
        None,
        Some(delivery("replacement", vec![component("new", "new")])),
    ] {
        let mut state = snapshot.clone();
        if let Some(current) = current {
            state.insert(DELIVERY_VARIABLE.to_owned(), current);
        } else {
            state.remove(DELIVERY_VARIABLE);
        }
        let original = state.clone();
        let (result, changed) = requeue_current(&mut state, ENVELOPE);
        assert_eq!(result.unwrap(), None);
        assert!(!changed);
        assert_eq!(state, original);
    }
}

#[test]
fn grok_pending_inbox_preserves_component_metadata_and_scoped_state() {
    let legacy = json!({"id": "legacy", "text": "legacy"});
    let structured = json!({
        "id": "structured", "text": "part", "message_ids": ["message"],
        "parts": [["context", "part"]], "staged_effects": {"flag": true}
    });
    let mut state = variables();
    state.insert(
        DELIVERY_VARIABLE.to_owned(),
        delivery(ENVELOPE, vec![legacy, structured.clone()]),
    );
    state.insert(
        "grok_pending_turn_context".to_owned(),
        json!([{"keep": true}]),
    );
    state.remove(BRIEFING_VARIABLE);
    let (result, changed) = requeue_current(&mut state, ENVELOPE);
    assert_eq!(result.unwrap(), Some(PendingInboxDecision::Requeued));
    assert!(changed);
    assert_eq!(
        state[BRIEFING_VARIABLE],
        json!([component("legacy", "legacy"), structured])
    );
    assert_eq!(state["grok_pending_turn_context"], json!([{"keep": true}]));
    assert!(!state.contains_key(DELIVERY_VARIABLE));
}

#[test]
fn grok_pending_inbox_absent_or_mismatched_delivery_leaves_state_unchanged() {
    let mut absent = variables();
    absent.remove(DELIVERY_VARIABLE);
    for mut state in [absent, variables()] {
        let original = state.clone();
        let (result, changed) = requeue_current(&mut state, "different");
        assert_eq!(result.unwrap(), None);
        assert!(!changed);
        assert_eq!(state, original);
    }
}
