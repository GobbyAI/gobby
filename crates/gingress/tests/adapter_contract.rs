use gobby_ingress::adapters::{
    AdapterKind, capabilities::capability_profile, first_hook_metadata_lines,
    hook_types::project_payload, response_reason, select,
};
use gobby_ingress::envelope::Envelope;
use serde_json::json;

mod support;

#[test]
fn source_alone_selects_the_adapter() {
    for (source, expected) in [
        ("claude", AdapterKind::ClaudeCode),
        ("codex", AdapterKind::CodexHooks),
        ("droid", AdapterKind::Droid),
        ("grok", AdapterKind::Grok),
        ("agy", AdapterKind::Agy),
        ("git", AdapterKind::Git),
    ] {
        assert_eq!(select(source), Some(expected), "{source}");
        let envelope = Envelope::parse(
            &json!({"schema_version":1, "hook_type":"Stop", "source":source,
            "input_data":{"source":"other", "provider":null, "method":"websocket"}}),
        )
        .unwrap();
        assert_eq!(select(&envelope.source), Some(expected), "{source}");
    }
    assert_eq!(select("claude-code"), None);
    assert_eq!(select("bogus"), None);
}

#[test]
fn capabilities_match_python() {
    let fixture = support::fixture();
    let profiles = fixture["capabilities"]
        .as_object()
        .expect("provider profiles");
    for (source, expected) in profiles {
        assert_eq!(
            capability_profile(source).as_ref(),
            Some(expected),
            "{source}"
        );
    }
    for (alias, source) in fixture["aliases"].as_object().expect("provider aliases") {
        let source = source.as_str().expect("canonical source");
        assert_eq!(
            capability_profile(alias).as_ref(),
            profiles.get(source),
            "{alias}"
        );
    }
    assert!(capability_profile("bogus").is_none());
}

#[test]
fn typed_payload_families_match_python() {
    let fixture = support::fixture();
    for case in fixture["models"].as_array().expect("typed payloads") {
        let direction = case["direction"].as_str().unwrap();
        let hook_type = case["hook_type"].as_str().unwrap();
        let output = project_payload(direction, hook_type, &case["payload"]);
        assert_eq!(
            output.as_ref(),
            Some(&case["expect"]),
            "{direction} {hook_type}"
        );
    }
}

#[test]
fn base_helpers_and_degradation_match_python() {
    let fixture = support::fixture();
    let lines = first_hook_metadata_lines(&fixture["metadata"]);
    assert_eq!(json!(lines), fixture["metadata_lines"]);
    assert!(first_hook_metadata_lines(&json!({"session_id":"sid"})).is_empty());
    for case in fixture["reasons"].as_array().expect("reason vectors") {
        assert_eq!(
            response_reason(case["decision"].as_str().unwrap(), case["reason"].as_str()),
            case["expect"].as_str(),
            "{case}",
        );
    }
}
