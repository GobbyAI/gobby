use gobby_ingress::envelope::{Envelope, EnvelopeError};
use serde_json::{Value, json};

#[path = "support/corpus_projection.rs"]
mod corpus_projection;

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
    let delivery = envelope.delivery(None, Some("platform-session"));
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
    let delivery = envelope.delivery(Some("header-id"), None);
    let keyed_calls = |delivery: &gobby_ingress::envelope::AdapterDelivery| {
        delivery.key.as_ref().map_or_else(Vec::new, |key| {
            ["claim", "renew", "replay", "finalize"]
                .into_iter()
                .map(|operation| (operation, key.as_str().to_owned()))
                .collect()
        })
    };
    assert_eq!(
        keyed_calls(&delivery),
        ["claim", "renew", "replay", "finalize"]
            .map(|operation| (operation, "header-id".to_owned()))
    );
    assert_eq!(delivery.input_data["source_event_id"], "header-id");
    let unkeyed = envelope.delivery(None, None);
    assert!(keyed_calls(&unkeyed).is_empty());
    assert!(unkeyed.input_data.get("source_event_id").is_none());
}
