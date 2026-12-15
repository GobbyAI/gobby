use super::{
    BRIEFING_VARIABLE, DELIVERY_VARIABLE, GROK_PENDING_KEYS, PendingState, QueueCodecError,
    TURN_CONTEXT_VARIABLE, acknowledge_variables,
};
use crate::handlers::agent::grok_pending::PendingComponent;
use serde_json::{Map, Value, json};

fn variables() -> Map<String, Value> {
    json!({
        "grok_pending_briefing": [{
            "id": "briefing:first", "text": "first", "message_ids": ["m1"],
            "parts": [["briefing", "first"]], "staged_effects": {"a": true}
        }],
        "grok_pending_turn_context": [{"id": "context:second", "text": "second"}],
        "grok_pending_delivery": {"envelope_id": "old", "components": [{
            "id": "p2p:third", "text": "third", "message_ids": ["m3"]
        }]},
        "unrelated": {"keep": true}
    })
    .as_object()
    .unwrap()
    .clone()
}

fn item(id: &str, text: &str) -> PendingComponent {
    PendingComponent {
        id: id.to_owned(),
        text: text.to_owned(),
        message_ids: Vec::new(),
        parts: vec![("context".to_owned(), text.to_owned())],
        staged_effects: Map::new(),
        plan_directive: None,
    }
}

#[test]
fn grok_state_codec_roundtrips_python_queue_variables() {
    let original = variables();
    let state = PendingState::from_variables(&original).unwrap();
    assert_eq!(GROK_PENDING_KEYS.len(), 3);
    assert_eq!(state.briefing.pending().len(), 1);
    assert_eq!(state.turn_context.pending().len(), 1);

    assert_eq!(state.briefing.pending()[0].id, "briefing:first");
    assert_eq!(state.turn_context.pending()[0].text, "second");
    assert!(state.turn_context.pending()[0].message_ids.is_empty());
    let delivery = state.delivery.as_ref().unwrap();
    assert_eq!(delivery.envelope_id, "old");
    assert_eq!(delivery.components.pending()[0].message_ids, ["m3"]);
    let mut written = original.clone();
    state.write_variables(&mut written).unwrap();
    assert_eq!(written[BRIEFING_VARIABLE], original[BRIEFING_VARIABLE]);
    assert_eq!(written[DELIVERY_VARIABLE], original[DELIVERY_VARIABLE]);
    assert_eq!(written[TURN_CONTEXT_VARIABLE][0]["message_ids"], json!([]));
    assert_eq!(written["unrelated"], original["unrelated"]);
}

#[test]
fn grok_state_acknowledges_only_known_ids_atomically() {
    let mut stored = variables();
    let briefing = stored[BRIEFING_VARIABLE].clone();
    let ids = [
        "p2p:third".to_owned(),
        "context:second".to_owned(),
        "absent".to_owned(),
    ];
    assert!(acknowledge_variables(&mut stored, &ids).unwrap());
    assert_eq!(stored[BRIEFING_VARIABLE], briefing);
    assert_eq!(stored[TURN_CONTEXT_VARIABLE], json!([]));
    assert!(!stored.contains_key(DELIVERY_VARIABLE));
    assert_eq!(stored["unrelated"], json!({"keep": true}));
    let after = stored.clone();
    assert!(!acknowledge_variables(&mut stored, &ids).unwrap());
    assert_eq!(stored, after);
}

#[test]
fn grok_state_invalid_codec_never_partially_acknowledges() {
    let mut stored = variables();
    stored.insert(
        TURN_CONTEXT_VARIABLE.to_owned(),
        json!({"unexpected": true}),
    );
    let before = stored.clone();
    assert_eq!(
        acknowledge_variables(&mut stored, &["briefing:first".to_owned()]),
        Err(QueueCodecError)
    );
    assert_eq!(stored, before);
}

#[test]
fn grok_state_promised_overflow_survives_allowing_stop() {
    let mut state = PendingState::default();
    let normal = item("context:normal", "transient turn");
    state.turn_context.enqueue(normal);
    state.finish_allowing_stop();
    assert!(state.turn_context.pending().is_empty());
    let overflow = item("context:overflow", "promised complete context");
    state.turn_context.enqueue(overflow.clone());
    state.preserve_turn_overflow();
    state.finish_allowing_stop();
    assert!(state.turn_context.pending().is_empty());
    assert_eq!(state.briefing.pending(), &[overflow]);
}

#[test]
fn grok_state_denial_reason_is_complete_prioritized_and_deduplicated() {
    let mut state = PendingState::default();
    state
        .briefing
        .enqueue(item("briefing:existing", "older briefing"));
    let reason = "Complete reason: 理由.\n".repeat(700);
    state.queue_denial_reason("first", reason.clone());
    state.queue_denial_reason("second", "second denial".to_owned());
    state.queue_denial_reason("first", "retry cannot replace reason".to_owned());
    state.finish_allowing_stop();
    let pending = state.briefing.pending();
    assert_eq!(pending.len(), 3);
    assert_eq!(pending[0].text, reason);
    assert_eq!(pending[0].parts, [("denial reason".to_owned(), reason)]);
    assert_eq!(pending[1].text, "second denial");
    assert_eq!(pending[2].id, "briefing:existing");
}

#[test]
fn grok_state_legacy_delivery_requeues_in_order_and_ignores_other_envelope() {
    let mut state = PendingState::from_variables(&variables()).unwrap();
    assert!(!state.requeue_delivery("different"));
    assert!(state.requeue_delivery("old"));
    assert!(state.delivery.is_none());
    assert_eq!(state.briefing.pending()[0].id, "p2p:third");
    assert_eq!(state.briefing.pending()[1].id, "briefing:first");
    assert!(!state.requeue_delivery("old"));
}

#[test]
fn grok_scoped_mutation_reads_without_rewriting() {
    let mut stored = variables();
    let before = stored.clone();
    let (result, changed) = super::mutate_state(&mut stored, |state| {
        (state.briefing.pending()[0].text.clone(), false)
    });
    assert_eq!(result.unwrap(), "first");
    assert!(!changed);
    assert_eq!(stored, before);
}

#[test]
fn grok_scoped_mutation_persists_queue_and_preserves_other_values() {
    let mut stored = variables();
    let (result, changed) = super::mutate_state(&mut stored, |state| {
        state.briefing.enqueue(item("briefing:new", "new"));
        ((), true)
    });
    result.unwrap();
    assert!(changed);
    let decoded = PendingState::from_variables(&stored).unwrap();
    assert_eq!(decoded.briefing.pending()[1].id, "briefing:new");
    assert_eq!(stored["unrelated"], json!({"keep": true}));
}
