use gobby_ingress::adapters::{
    AdapterKind,
    capabilities::{
        capability_profile, hook_supports_model_context, present_unsupported_response_fields,
    },
    copy_platform_session_metadata,
    degradation::{
        HookManagerDatabases, persist_kwargs_from_hook_response, persist_kwargs_from_mapping,
    },
    first_hook_metadata_lines, hook_event_timestamp,
    hook_types::{HookType, project_payload},
    response_reason, select,
};
use gobby_ingress::envelope::Envelope;
use serde_json::json;

mod support;

#[test]
fn source_alone_selects_the_adapter() {
    assert_eq!(select("claude_code"), None);
    assert_eq!(select("unknown"), None);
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
fn capabilities_match_python_with_ruling_44_retirements() {
    let mut fixture = support::fixture();
    let codex_events = fixture["capabilities"]["codex"]["hook_events"]
        .as_object_mut()
        .expect("recorded Codex hook events");
    for retired in ["PreModelRequest", "PostModelRequest"] {
        assert!(codex_events.remove(retired).is_some(), "{retired}");
    }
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
    assert!(
        check_payload_variant("required") > 0,
        "no required payload cases"
    );
    let payload = json!({"additionalContext": "wire", "additional_context": "extra"});
    assert_eq!(
        project_payload("output", HookType::SessionStart.as_str(), &payload),
        Some(json!({"status": "success", "message": null, "context": {},
            "additionalContext": "wire", "additional_context": "extra"}))
    );
}

#[test]
fn populated_optional_payload_fields_match_python() {
    assert!(
        check_payload_variant("populated") > 0,
        "no populated payload cases"
    );
}

#[test]
fn hook_integer_coercion_matches_python_with_signed_bounds() {
    assert!(
        check_payload_variant("integer_coercion") > 0,
        "no integer coercion payload cases"
    );
}

fn check_payload_variant(variant: &str) -> usize {
    let fixture = support::fixture();
    let cases = fixture["models"].as_array().expect("typed payloads");
    let mut checked = 0;
    for case in cases.iter().filter(|case| case["variant"] == variant) {
        checked += 1;
        let direction = case["direction"].as_str().unwrap();
        let hook_type = case["hook_type"].as_str().unwrap();
        let output = project_payload(direction, hook_type, &case["payload"]);
        let expected = &case["expect"];
        let expected = (case["known_bad"].is_null() && !expected.is_null()).then_some(expected);
        assert_eq!(
            output.as_ref(),
            expected,
            "{variant} {direction} {hook_type} {}",
            case["payload"],
        );
    }
    checked
}

#[test]
fn model_context_support_matches_python() {
    let fixture = support::fixture();
    let cases = fixture["model_context"]
        .as_array()
        .expect("model context vectors");
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            hook_supports_model_context(
                case["source"].as_str().unwrap(),
                case["event_type"].as_str().unwrap(),
                &case["metadata"],
            )
        })
        .collect();
    let expected: Vec<_> = cases
        .iter()
        .map(|case| case["expect"].as_bool().unwrap())
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn unsupported_response_field_presence_matches_python() {
    let fixture = support::fixture();
    let cases = fixture["response_presence"]
        .as_array()
        .expect("response presence vectors");
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            json!(present_unsupported_response_fields(
                &case["response"],
                case["source"].as_str().zip(case["hook_type"].as_str()),
            ))
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(|case| case["expect"].clone()).collect();
    assert_eq!(actual, expected);
}

#[test]
fn enqueue_timestamp_matches_python() {
    let fixture = support::fixture();
    let mismatches: Vec<_> = ["base_helpers", "enqueue_timestamps"]
        .into_iter()
        .flat_map(|key| fixture[key].as_array().expect("timestamp vectors"))
        .filter_map(|case| {
            let actual = hook_event_timestamp(
                &case["native"],
                chrono::DateTime::parse_from_rfc3339(case["now"].as_str().unwrap()).unwrap(),
            )
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false);
            // Known-bad rows keep Python's outcome and assert the native fail-closed one.
            let expected = case.get("native_timestamp").unwrap_or(&case["timestamp"]);
            (*expected != actual.as_str()).then_some((case, actual))
        })
        .collect();
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-02T01:02:03+00:00").unwrap();
    for (source, expected) in [
        ("20261202T010205", "2026-12-02T01:02:05+00:00"),
        ("2026-12-02X01:02:05", "2026-12-02T01:02:05+00:00"),
        ("2026-12-02T01:02:05+03", "2026-12-02T01:02:05+03:00"),
    ] {
        let native = json!({"_enqueued_at": source});
        assert_eq!(hook_event_timestamp(&native, now).to_rfc3339(), expected);
    }
}

#[test]
fn platform_session_metadata_matches_python() {
    let fixture = support::fixture();
    let cases = fixture["base_helpers"]
        .as_array()
        .expect("base helper vectors");
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            let mut metadata = serde_json::Map::from_iter([("keep".to_owned(), json!(true))]);
            copy_platform_session_metadata(&case["native"], &mut metadata);
            json!(metadata)
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(|case| case["metadata"].clone()).collect();
    assert_eq!(actual, expected);
}

#[test]
fn response_persistence_inputs_match_python() {
    let fixture = support::fixture();
    let cases = fixture["persistence"]
        .as_array()
        .expect("persistence vectors");
    for case in cases.iter().filter(|case| !case["hook"].is_null()) {
        let manager = &case["manager"];
        let persist = persist_kwargs_from_hook_response(
            &case["metadata"],
            HookManagerDatabases {
                private: manager["_database"].as_str(),
                public: manager["db"].as_str(),
                sessions: manager["session_db"].as_str(),
            },
            str::to_owned,
        );
        assert_eq!(
            json!({"session_id": persist.session_id, "store": persist.store}),
            case["hook"],
            "{case}"
        );
    }
}

#[test]
fn mapping_persistence_inputs_match_python() {
    let fixture = support::fixture();
    let cases = fixture["persistence"]
        .as_array()
        .expect("persistence vectors");
    let actual: Vec<_> = cases
        .iter()
        .map(|case| {
            let response = json!({"metadata": case["metadata"]});
            let persist =
                persist_kwargs_from_mapping(&response, Some("mapping-store"), Some("fallback"));
            json!({"session_id": persist.session_id, "store": persist.store})
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(|case| case["mapping"].clone()).collect();
    assert_eq!(actual, expected);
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
