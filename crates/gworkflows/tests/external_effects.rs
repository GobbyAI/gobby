#[path = "support/effect_seams.rs"]
pub mod effect_seams;

use effect_seams::{DeliveryRefusal, DenialDelivery, DenialInput, EffectSubject, subject};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::{Value, json};

fn staged(value: Value) -> StagedEffects {
    serde_json::from_value(value).expect("valid staged object")
}

fn wire(value: &StagedEffects) -> Value {
    serde_json::to_value(value).expect("serialize staged object")
}

#[test]
fn receipt_merge_preserves_unrelated_session_values() {
    let current = staged(json!({
        "session_id": "synthetic-session",
        "session_variables": {"color": "blue", "label": "old", "count": 2}
    }));
    let incoming = staged(json!({"session_variables": {"label": "new", "shape": "round"}}));
    assert_eq!(
        wire(&subject().merge_stage(&current, &incoming)),
        json!({
            "session_id": "synthetic-session",
            "session_variables": {"color": "blue", "label": "new", "count": 2, "shape": "round"}
        })
    );
}

#[test]
fn receipt_merge_deduplicates_append_values_and_messages() {
    let current = staged(json!({
        "append_set_variables": {"colors": ["blue", "blue", "green"], "shapes": ["circle"]},
        "pending_message_ids": ["notice-1", "notice-2"]
    }));
    let incoming = staged(json!({
        "append_set_variables": {"colors": ["green", "red", "red"], "sizes": ["small"]},
        "pending_message_ids": ["notice-2", "notice-3", "notice-3"]
    }));
    assert_eq!(
        wire(&subject().merge_stage(&current, &incoming)),
        json!({
            "append_set_variables": {"colors": ["blue", "green", "red"], "shapes": ["circle"], "sizes": ["small"]},
            "pending_message_ids": ["notice-1", "notice-2", "notice-3"]
        })
    );
}

#[test]
fn receipt_merge_overwrites_supplied_opaque_fields() {
    let current = staged(json!({"extension": {"label": "old"}, "unrelated": ["retain"]}));
    let incoming = staged(json!({"extension": {"label": "new"}}));
    assert_eq!(
        wire(&subject().merge_stage(&current, &incoming)),
        json!({"extension": {"label": "new"}, "unrelated": ["retain"]})
    );
}

#[test]
fn receipt_stages_remain_delivery_local() {
    let base = staged(json!({"session_variables": {"label": "original"}}));
    let first =
        staged(json!({"session_id": "synthetic-a", "append_set_variables": {"colors": ["red"]}}));
    let second =
        staged(json!({"session_id": "synthetic-b", "append_set_variables": {"colors": ["blue"]}}));
    let engine = subject();
    let a = engine.merge_stage(&base, &first);
    let b = engine.merge_stage(&base, &second);
    assert_eq!(
        wire(&a),
        json!({"session_id": "synthetic-a", "session_variables": {"label": "original"}, "append_set_variables": {"colors": ["red"]}})
    );
    assert_eq!(
        wire(&b),
        json!({"session_id": "synthetic-b", "session_variables": {"label": "original"}, "append_set_variables": {"colors": ["blue"]}})
    );
    assert_eq!(
        wire(&base),
        json!({"session_variables": {"label": "original"}})
    );
}

#[test]
fn empty_stage_is_noop() {
    let current = staged(json!({"session_variables": {"color": "blue"}, "extension": true}));
    assert_eq!(
        wire(&subject().merge_stage(&current, &StagedEffects::default())),
        wire(&current)
    );
}

#[test]
fn staged_wire_preserves_malformed_values_and_extensions() {
    let stored = json!({"session_id": 17, "session_variables": ["unsupported"], "extension": {"color": "blue"}});
    assert_eq!(wire(&staged(stored.clone())), stored);
}

#[test]
fn complete_reason_is_returned_in_full() {
    let reason = "The requested observation is outside the configured scope. ".repeat(120);
    assert_eq!(
        subject().deliver_denial(DenialInput::Complete(&reason)),
        Ok(DenialDelivery::Complete(reason))
    );
}

#[test]
fn readable_omission_marker_keeps_opaque_reference() {
    let marker = "The decision reason is incomplete; its associated record is identified below.";
    let reference = "observation-note-42";
    assert_eq!(
        subject().deliver_denial(DenialInput::Incomplete {
            readable_marker: Some(marker),
            opaque_reference: Some(reference),
        }),
        Ok(DenialDelivery::Omitted {
            marker: marker.to_owned(),
            opaque_reference: reference.to_owned(),
        })
    );
}

#[test]
fn incomplete_reason_without_marker_is_typed_refusal() {
    let engine = subject();
    assert_eq!(
        engine.deliver_denial(DenialInput::Incomplete {
            readable_marker: None,
            opaque_reference: Some("observation-note-42"),
        }),
        Err(DeliveryRefusal::ReasonUnavailable)
    );
    assert_eq!(
        engine.deliver_denial(DenialInput::Incomplete {
            readable_marker: Some(""),
            opaque_reference: None,
        }),
        Err(DeliveryRefusal::ReasonUnavailable)
    );
}

#[test]
fn explicit_null_stage_values_round_trip() {
    let stored = json!({
        "session_id": null,
        "grok_context_ids": null,
        "pending_message_ids": null,
        "pending_message_session_id": null,
        "session_variables": null,
        "append_set_variables": null,
        "startup_context": null,
        "extension": null
    });
    assert_eq!(wire(&staged(stored.clone())), stored);
}

#[test]
fn incoming_null_overwrites_present_stage_value() {
    let current = staged(
        json!({"session_id": "synthetic-session", "session_variables": {"label": "old"}, "extension": true}),
    );
    let incoming = staged(json!({"session_variables": null, "extension": null}));
    assert_eq!(
        wire(&subject().merge_stage(&current, &incoming)),
        json!({"session_id": "synthetic-session", "session_variables": null, "extension": null})
    );
}

#[test]
fn omission_marker_without_usable_reference_is_typed_refusal() {
    let engine = subject();
    let marker = "The decision reason is incomplete.";
    for reference in [None, Some("")] {
        assert_eq!(
            engine.deliver_denial(DenialInput::Incomplete {
                readable_marker: Some(marker),
                opaque_reference: reference,
            }),
            Err(DeliveryRefusal::ReasonUnavailable)
        );
    }
}
