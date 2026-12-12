use gobby_core::json::Json;
use gobby_workflows::event::{
    HookEvent, HookEventType, HookLifecycle, ProtocolCursor, SessionSource,
    correlate_hook_lifecycle,
};
use serde_json::{Value, json};
use time::OffsetDateTime;

#[test]
fn correlation_matches_python_precedence() {
    let mut mismatches = Vec::new();
    let mut check = |name: &str, data: Value, initial: HookLifecycle, expected: HookLifecycle| {
        let mut event = HookEvent {
            event_type: HookEventType::SessionStart,
            session_id: "session".into(),
            source: SessionSource::Claude,
            timestamp: OffsetDateTime::UNIX_EPOCH,
            data: data.as_object().unwrap().clone(),
            machine_id: None,
            cwd: None,
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata: Default::default(),
            lifecycle: initial,
        };
        correlate_hook_lifecycle(&mut event);
        if event.lifecycle != expected {
            mismatches.push(format!(
                "{name}: expected {expected:?}, got {:?}",
                event.lifecycle
            ));
        }
    };

    check(
        "toolUseId alone",
        json!({"toolUseId": "tool-use"}),
        HookLifecycle::default(),
        HookLifecycle {
            request_id: Some("tool-use".into()),
            wait_token: Some("tool-use".into()),
            ..HookLifecycle::default()
        },
    );

    let turn_keys = ["turn_id", "turnId", "prompt_id", "promptId"];
    let request_keys = [
        "request_id",
        "requestId",
        "interaction_id",
        "interactionId",
        "elicitation_id",
        "elicitationId",
        "item_id",
        "itemId",
        "tool_call_id",
        "toolCallId",
        "tool_use_id",
        "toolUseId",
    ];
    for (keys, is_turn) in [
        (turn_keys.as_slice(), true),
        (request_keys.as_slice(), false),
    ] {
        for (selected, name) in keys.iter().enumerate() {
            let data = Value::Object(
                keys.iter()
                    .enumerate()
                    .map(|(index, &key)| {
                        let value = if index >= selected {
                            json!(key)
                        } else if index % 2 == 0 {
                            json!("")
                        } else {
                            json!(7)
                        };
                        (key.into(), value)
                    })
                    .collect(),
            );
            let expected = if is_turn {
                HookLifecycle {
                    provider_turn_key: Some((*name).into()),
                    ..HookLifecycle::default()
                }
            } else {
                HookLifecycle {
                    request_id: Some((*name).into()),
                    wait_token: Some((*name).into()),
                    ..HookLifecycle::default()
                }
            };
            check(name, data, HookLifecycle::default(), expected);
        }
    }

    let from_data = json!({"turn_id": "payload-turn", "requestId": "payload-request"});
    check(
        "empty prefilled fields use payload",
        from_data.clone(),
        HookLifecycle {
            provider_turn_key: Some(String::new()),
            request_id: Some(String::new()),
            wait_token: Some(String::new()),
            ..HookLifecycle::default()
        },
        HookLifecycle {
            provider_turn_key: Some("payload-turn".into()),
            request_id: Some("payload-request".into()),
            wait_token: Some("payload-request".into()),
            ..HookLifecycle::default()
        },
    );
    let prefilled = HookLifecycle {
        provider_turn_key: Some("prefilled-turn".into()),
        request_id: Some("prefilled-request".into()),
        wait_token: Some("prefilled-wait".into()),
        ..HookLifecycle::default()
    };
    check(
        "prefilled values win",
        from_data.clone(),
        prefilled.clone(),
        prefilled,
    );
    check(
        "wait defaults to the prefilled request",
        from_data,
        HookLifecycle {
            request_id: Some("prefilled-request".into()),
            ..HookLifecycle::default()
        },
        HookLifecycle {
            provider_turn_key: Some("payload-turn".into()),
            request_id: Some("prefilled-request".into()),
            wait_token: Some("prefilled-request".into()),
            ..HookLifecycle::default()
        },
    );

    for (name, data, expected) in [
        (
            "string cursor wins",
            json!({"transcript_cursor": "cursor", "protocol_cursor": 1}),
            Some(json!("cursor")),
        ),
        (
            "empty string cursor is valid",
            json!({"transcript_cursor": "", "protocol_cursor": 1}),
            Some(json!("")),
        ),
        (
            "integer cursor",
            json!({"transcript_cursor": -2}),
            Some(json!(-2)),
        ),
        (
            "bool cursor",
            json!({"transcript_cursor": false}),
            Some(json!(false)),
        ),
        (
            "absent transcript cursor",
            json!({"protocol_cursor": 1}),
            Some(json!(1)),
        ),
        (
            "null masks fallback",
            json!({"transcript_cursor": null, "protocol_cursor": 1}),
            None,
        ),
        (
            "float masks fallback",
            json!({"transcript_cursor": 1.0, "protocol_cursor": 1}),
            None,
        ),
        (
            "object masks fallback",
            json!({"transcript_cursor": {}, "protocol_cursor": 1}),
            None,
        ),
        ("no valid cursor", json!({"protocol_cursor": [1]}), None),
    ] {
        check(
            name,
            data,
            HookLifecycle::default(),
            HookLifecycle {
                protocol_cursor: expected
                    .map(|value| ProtocolCursor::try_from(&Json::from(&value)).unwrap()),
                ..HookLifecycle::default()
            },
        );
    }
    let prefilled = HookLifecycle {
        protocol_cursor: Some(ProtocolCursor::try_from(&Json::Str("prefilled".into())).unwrap()),
        ..HookLifecycle::default()
    };
    check(
        "prefilled cursor wins",
        json!({"transcript_cursor": "payload"}),
        prefilled.clone(),
        prefilled,
    );

    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
