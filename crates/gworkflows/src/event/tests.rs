use std::fs;
use std::path::Path;

use gobby_core::json::{COMPACT, Json, dumps};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use time::{Date, Month};

use super::{HookDecision, HookEvent, HookEventType, HookLifecycle, HookResponse, SessionSource};
use crate::definitions::{ElicitationAction, PermissionDecision};

fn field<T: DeserializeOwned>(value: &Value, key: &str) -> T {
    serde_json::from_value(value[key].clone()).unwrap_or_else(|error| panic!("{key}: {error}"))
}

fn event_from(
    spec: &Value,
    platform_session: Option<&str>,
    project: Option<&str>,
    cwd: Option<&str>,
) -> HookEvent {
    let event = spec["type"].as_str().expect("event type");
    let source = spec["source"].as_str().unwrap_or("claude");
    let mut metadata: Map<String, Value> = field::<Option<_>>(spec, "metadata").unwrap_or_default();
    if let Some(id) = platform_session {
        metadata.insert("_platform_session_id".into(), json!(id));
    }
    HookEvent {
        event_type: HookEventType::from_wire(event)
            .unwrap_or_else(|| panic!("unknown event {event}")),
        session_id: "11111111-1111-4111-8111-111111111111".into(),
        source: SessionSource::from_wire(source)
            .unwrap_or_else(|| panic!("unknown source {source}")),
        timestamp: Date::from_calendar_date(2026, Month::November, 19)
            .unwrap()
            .with_hms(12, 0, 0)
            .unwrap()
            .assume_utc(),
        data: field::<Option<_>>(spec, "data").unwrap_or_default(),
        metadata,
        machine_id: None,
        cwd: cwd.map(str::to_owned),
        user_id: None,
        project_id: project.map(str::to_owned),
        task_id: None,
        workflow_id: None,
        lifecycle: HookLifecycle::default(),
    }
}

fn response_from(value: &Value) -> HookResponse {
    assert!(value.is_object(), "expected a response object: {value}");
    let decision = value["decision"].as_str().unwrap_or("allow");
    HookResponse {
        decision: HookDecision::from_wire(decision).expect("response decision"),
        context: field(value, "context"),
        reason: field(value, "reason"),
        display_content: field(value, "display_content"),
        modified_input: field(value, "modified_input"),
        auto_approve: field::<Option<_>>(value, "auto_approve").unwrap_or_default(),
        permission_decision: match value["permission_decision"].as_str() {
            Some("allow") => Some(PermissionDecision::Allow),
            Some("deny") => Some(PermissionDecision::Deny),
            None => None,
            other => panic!("unknown permission decision {other:?}"),
        },
        updated_permissions: field(value, "updated_permissions"),
        retry: field::<Option<_>>(value, "retry").unwrap_or_default(),
        watch_paths: field(value, "watch_paths"),
        worktree_path: field(value, "worktree_path"),
        elicitation_action: match value["elicitation_action"].as_str() {
            Some("accept") => Some(ElicitationAction::Accept),
            Some("decline") => Some(ElicitationAction::Decline),
            Some("cancel") => Some(ElicitationAction::Cancel),
            None => None,
            other => panic!("unknown elicitation action {other:?}"),
        },
        elicitation_content: field(value, "elicitation_content"),
        elicitation_error: field(value, "elicitation_error"),
        metadata: field::<Option<_>>(value, "metadata").unwrap_or_default(),
        context_parts: field::<Option<_>>(value, "context_parts").unwrap_or_default(),
        ..HookResponse::default()
    }
}

fn response_fields(response: &HookResponse) -> Map<String, Value> {
    let Value::Object(fields) = json!({
        "decision": response.decision.as_str(),
        "context": response.context,
        "context_parts": response.context_parts,
        "metadata": response.metadata,
        "modified_input": response.modified_input,
        "display_content": response.display_content,
        "reason": response.reason,
        "permission_decision": response.permission_decision.map(|value| match value {
            PermissionDecision::Allow => "allow", PermissionDecision::Deny => "deny",
        }),
        "retry": response.retry,
        "watch_paths": response.watch_paths,
        "worktree_path": response.worktree_path,
        "elicitation_action": response.elicitation_action.map(|value| match value {
            ElicitationAction::Accept => "accept", ElicitationAction::Decline => "decline", ElicitationAction::Cancel => "cancel",
        }),
        "elicitation_content": response.elicitation_content,
        "elicitation_error": response.elicitation_error,
        "auto_approve": response.auto_approve,
        "updated_permissions": response.updated_permissions,
    }) else {
        unreachable!("projection is an object")
    };
    fields
}

fn assert_response(raw: &Value, defaults: &Map<String, Value>, case_id: &Value) {
    let mut fields = response_fields(&response_from(raw));
    fields.retain(|key, value| defaults.get(key) != Some(value));
    assert_eq!(Value::Object(fields), *raw, "case {case_id}");
}

#[test]
fn corpus_events_round_trip() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/rules/cases");
    let mut paths: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    let defaults = response_fields(&HookResponse::default());
    let (mut events, mut sequences, mut finals, mut passes) = (0, 0, 0, 0);
    for path in paths {
        let document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let cases = document["cases"].as_array().expect("rule corpus cases");
        for case in cases {
            let primary = if case["kind"] == "seam_caller" {
                case["input"].get("event")
            } else {
                Some(&case["event"])
            };
            let sequence = case["sequence"].as_array().into_iter().flatten();
            for (spec, is_sequence) in primary
                .into_iter()
                .map(|spec| (spec, false))
                .chain(sequence.map(|spec| (spec, true)))
            {
                let event = event_from(spec, None, None, None);
                assert_eq!(
                    json!(event.event_type.as_str()),
                    spec["type"],
                    "case {}",
                    case["id"]
                );
                assert_eq!(
                    event.source.as_str(),
                    spec["source"].as_str().unwrap_or("claude")
                );
                assert_eq!(
                    json!(event.data),
                    spec.get("data").cloned().unwrap_or_else(|| json!({}))
                );
                assert_eq!(
                    json!(event.metadata),
                    spec.get("metadata").cloned().unwrap_or_else(|| json!({}))
                );
                events += 1;
                sequences += usize::from(is_sequence);
            }
            assert_response(&case["expect"]["response"], &defaults, &case["id"]);
            finals += 1;
            for pass in case["expect"]["passes"].as_array().into_iter().flatten() {
                if let Some(response) = pass.get("response") {
                    assert_response(response, &defaults, &case["id"]);
                    passes += 1;
                }
            }
        }
    }
    assert!(events > 0 && finals > 0 && sequences > 0 && passes > 0);
}

#[test]
fn rejects_invalid_wire_discriminants() {
    assert_eq!(
        HookEventType::from_wire("before_tool"),
        Some(HookEventType::BeforeTool)
    );
    assert_eq!(
        HookEventType::from_wire("pre_model_switch"),
        Some(HookEventType::PreModelSwitch)
    );
    assert_eq!(
        SessionSource::from_wire("unknown"),
        Some(SessionSource::Unknown)
    );
    assert_eq!(HookDecision::from_wire("ask"), Some(HookDecision::Ask));
    assert_eq!(HookEventType::from_wire("BeforeTool"), None);
    assert_eq!(SessionSource::from_wire("fixture-unknown-source"), None);
    assert_eq!(HookDecision::from_wire("approve"), None);
}

#[test]
fn event_context_and_response_contributors_preserve_the_base_contract() {
    let part = |label: &str, text: &str| (label.to_owned(), text.to_owned());
    let mut response = HookResponse {
        context: Some("original".into()),
        ..HookResponse::default()
    };
    response.add_context([part("tail", "last"), part("empty", "")], false);
    response.add_context([part("head", "first")], true);
    assert_eq!(
        response.context.as_deref(),
        Some("first\n\noriginal\n\nlast")
    );
    assert_eq!(
        response.context_contributors(),
        [
            part("head", "first"),
            part("response.context", "original"),
            part("tail", "last")
        ]
    );
    let same_context = HookResponse {
        context: response.context.clone(),
        ..HookResponse::default()
    };
    assert_eq!(
        response, same_context,
        "contributor metadata is outside semantic equality"
    );
    response.context = Some("replaced directly".into());
    assert_eq!(
        response.context_contributors(),
        [part("response.context", "replaced directly")]
    );

    let event = event_from(
        &json!({"type": "setup", "metadata": {"fixture": 1}}),
        Some("platform"),
        Some("project"),
        Some("/checkout"),
    );
    assert_eq!(event.session_id, "11111111-1111-4111-8111-111111111111");
    assert_eq!(event.metadata["fixture"], json!(1));
    assert_eq!(event.metadata["_platform_session_id"], json!("platform"));
    assert_eq!(event.project_id.as_deref(), Some("project"));
    assert_eq!(event.cwd.as_deref(), Some("/checkout"));
    assert_eq!(
        event.timestamp.to_calendar_date(),
        (2026, Month::November, 19)
    );
    assert_eq!(event.timestamp.hour(), 12);
}

#[test]
fn current_lifecycle_fields_round_trip() {
    // Python baseline 14544c0426d857f11bd465b3febc18c5b11ec9cf.
    const OTHER_FIELDS: &str = concat!(
        r#""turn_disposition":"completed","wait_kind":"approval","wait_token":"opaque token: 1","#,
        r#""wait_resolution":"resumed","provider_turn_key":"turn-1","request_id":"request-1""#,
    );
    let cursors = [
        "null",
        r#""opaque cursor""#,
        "true",
        "false",
        "-71",
        "18446744073709551633",
        "-340282366920938463463374607431768211507",
    ];
    let mut event = event_from(&json!({"type": "before_tool"}), None, None, None);
    for cursor in cursors {
        let expected = format!(r#"{{{OTHER_FIELDS},"protocol_cursor":{cursor}}}"#);
        let input = format!(
            r#"{{"data":{{"protocol_cursor":"provider value"}},"metadata":{{"wait_token":"internal"}},"protocol_cursor":{cursor},{OTHER_FIELDS}}}"#
        );
        let Json::Object(fields) = Json::parse(&input).unwrap() else {
            panic!("normalized event object");
        };
        event.lifecycle = HookLifecycle::from_wire(&fields).unwrap();
        let encoded = dumps(&Json::Object(event.lifecycle.wire_fields()), COMPACT).unwrap();
        assert_eq!(encoded, expected, "cursor token {cursor}");
    }
}

#[test]
fn current_lifecycle_fields_emit_defaults_for_missing_inputs() {
    let expected = concat!(
        r#"{"turn_disposition":"unknown","wait_kind":null,"wait_token":null,"wait_resolution":null,"#,
        r#""provider_turn_key":null,"request_id":null,"protocol_cursor":null}"#,
    );
    let lifecycle = HookLifecycle::from_wire(&[]).unwrap();
    assert_eq!(lifecycle, HookLifecycle::default());
    let encoded = dumps(&Json::Object(lifecycle.wire_fields()), COMPACT).unwrap();
    assert_eq!(encoded, expected);
}

#[test]
fn current_lifecycle_fields_preserve_every_enum_token() {
    let vocabularies: [(&str, &[&str]); 3] = [
        (
            "turn_disposition",
            &["completed", "ended_non_user", "user_interrupted", "unknown"],
        ),
        ("wait_kind", &["input", "approval", "handoff"]),
        ("wait_resolution", &["resumed", "abandoned", "ambiguous"]),
    ];
    for (field, tokens) in vocabularies {
        for &token in tokens {
            let value = Json::Str(token.to_owned());
            let lifecycle = HookLifecycle::from_wire(&[(field.to_owned(), value.clone())]).unwrap();
            let output = lifecycle.wire_fields();
            assert!(
                output
                    .iter()
                    .any(|(name, encoded)| name == field && *encoded == value),
                "{field} token {token}"
            );
        }
    }
}

#[test]
fn current_lifecycle_fields_report_only_the_invalid_field_name() {
    let cases = [
        ("turn_disposition", "null"),
        ("wait_kind", r#""invalid kind payload""#),
        ("wait_token", "false"),
        ("protocol_cursor", "14.5"),
        ("protocol_cursor", r#"["private element"]"#),
        ("protocol_cursor", r#"{"private key":"private value"}"#),
    ];
    for (field, text) in cases {
        let value = Json::parse(text).unwrap();
        let error = HookLifecycle::from_wire(&[(field.to_owned(), value)]).unwrap_err();
        assert_eq!(error.field, field);
        assert_eq!(
            error.to_string(),
            format!("invalid hook lifecycle field {field}")
        );
    }
}
