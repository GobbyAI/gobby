use gobby_ingress::envelope::{Envelope, EnvelopeError};
use serde_json::{Value, json};

#[path = "support/corpus_projection.rs"]
mod corpus_projection;
mod support;

#[test]
fn recorded_envelopes_match_wire_contract() {
    for layer in ["adapters", "pipeline"] {
        for case in corpus_projection::cases(layer) {
            let actual = Envelope::parse(&case.wire);
            if let Some(refusal) = case.refused {
                let expected = match refusal.as_str() {
                    "unknown_source" => EnvelopeError::UnsupportedSource,
                    "malformed_payload" => EnvelopeError::MissingHookType,
                    other => panic!("unclassified refusal {other:?}"),
                };
                assert_eq!(actual.unwrap_err(), expected, "{}", case.id);
            } else {
                let envelope = actual.unwrap_or_else(|error| panic!("{}: {error:?}", case.id));
                assert_eq!(envelope.hook_type, case.wire["hook_type"]);
                assert_eq!(envelope.source, case.wire["source"]);
                assert_eq!(envelope.input_data, case.wire["input_data"]);
            }
        }
    }
}

#[test]
fn envelope_defaults_and_metadata_follow_python() {
    let wire = json!({"schema_version": 1, "source": "codex", "hook_type": "Stop",
        "input_data": null, "critical": "true", "enqueued_at": "2026-12-02T01:02:03Z",
        "response_capability": "hook-response.v1"});
    let envelope = Envelope::parse(&wire).expect("valid envelope");
    assert_eq!(envelope.input_data, json!({}));
    assert!(envelope.critical);
    assert_eq!(envelope.response_capability, "hook-response.v1");
    let delivery = envelope.delivery(None, None, Some("platform-session"));
    assert_eq!(
        delivery.platform_session_id.as_deref(),
        Some("platform-session")
    );
    assert_eq!(
        delivery.enqueued_at.as_deref(),
        Some("2026-12-02T01:02:03Z")
    );

    assert_eq!(
        Envelope::parse(&Value::Null).unwrap_err(),
        EnvelopeError::InvalidObject
    );
    assert_eq!(
        Envelope::parse(&json!({"schema_version": "1"})).unwrap_err(),
        EnvelopeError::UnsupportedVersion
    );
}

#[test]
fn keyed_operations_use_only_admitted_header() {
    let envelope = Envelope {
        source: "grok".into(),
        hook_type: "Stop".into(),
        input_data: json!({"source_event_id":"nested-id", "hook_type":"SessionStart",
                           "headers":{"X-Gobby-Envelope-Id":"also-nested"}}),
        critical: false,
        enqueued_at: None,
        response_capability: Value::Null,
    };
    let keyed_calls = |delivery: &gobby_ingress::envelope::AdapterDelivery<'_>| {
        assert_eq!(delivery.hook_type, "Stop");
        assert_eq!(delivery.source, "grok");
        delivery.key.as_ref().map_or_else(Vec::new, |key| {
            ["claim", "renew", "replay", "finalize"]
                .into_iter()
                .map(|operation| (operation, key.as_str().to_owned()))
                .collect()
        })
    };
    for header in [None, Some(" \t ")] {
        let delivery = envelope.delivery(header, None, None);
        assert!(keyed_calls(&delivery).is_empty());
        assert!(delivery.input_data.get("source_event_id").is_none());
    }
    for header in [" \t header-id  ", "header-id"] {
        let delivery = envelope.delivery(Some(header), None, None);
        assert_eq!(
            keyed_calls(&delivery),
            ["claim", "renew", "replay", "finalize"]
                .map(|operation| (operation, "header-id".to_owned())),
            "{header:?}"
        );
        assert_eq!(delivery.input_data["source_event_id"], "header-id");
    }
}

/// A live decision names its delivery live-<id> (src/gobby/servers/routes/mcp/hooks.py:263,
/// :387-390) and keys no envelope operation: Python's envelope claim takes only the
/// envelope header (:465).
#[test]
fn a_live_decision_names_its_delivery_without_a_key() {
    let envelope = Envelope {
        source: "claude".into(),
        hook_type: "PreToolUse".into(),
        input_data: json!({"source_event_id": "nested-id"}),
        critical: false,
        enqueued_at: None,
        response_capability: Value::Null,
    };
    let live = "3eaf6c91-5da4-4b01-8c43-6f8ead50a194";
    let delivery = envelope.delivery(None, Some(live), None);
    assert!(delivery.key.is_none());
    assert_eq!(
        delivery.input_data["source_event_id"],
        format!("live-{live}")
    );
}

#[test]
fn wire_truthiness_and_required_fields_match_python() {
    let fixture = support::fixture();
    let mismatches: Vec<_> = fixture["wire"]
        .as_array()
        .expect("wire cases")
        .iter()
        .filter_map(|case| {
            let actual = match Envelope::parse(&case["wire"]) {
                Ok(envelope) => {
                    json!({"input_data": envelope.input_data, "critical": envelope.critical})
                }
                Err(error) => json!({"error": match error {
                    EnvelopeError::UnsupportedVersion => "unsupported_version",
                    EnvelopeError::MissingSource => "missing_source",
                    EnvelopeError::MissingHookType => "missing_hook_type",
                    _ => "unexpected_refusal",
                }}),
            };
            let expected = case.get("native_expect").unwrap_or(&case["expect"]);
            (actual != *expected).then_some((&case["id"], expected, actual))
        })
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}
