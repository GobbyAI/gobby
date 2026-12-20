use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::Adapter;
use gobby_ingress::adapters::capabilities::provider_capabilities;
use gobby_ingress::adapters::codex::{
    CodexAdapter, CodexObservations, CommandExecutionResult, PendingShell,
};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};

use super::support::{event_expect_json, response_from_row, rows};

struct FixtureObservations(Option<&'static str>);

impl CodexObservations for FixtureObservations {
    fn observed_reasoning_effort(&self, data: &Map<String, Value>) -> Option<String> {
        assert!(!data.contains_key("transcript_path"));
        assert_eq!(
            data.get("canonical_code_navigation_segments"),
            Some(&json!([]))
        );
        self.0.map(str::to_owned)
    }

    fn pending_shell_call(
        &self,
        _data: &Map<String, Value>,
        _command: &str,
    ) -> Option<PendingShell> {
        None
    }

    fn command_execution_result(
        &self,
        _data: &Map<String, Value>,
    ) -> Option<CommandExecutionResult> {
        None
    }
}

fn delivery(hook_type: &str, input_data: Value) -> AdapterDelivery<'_> {
    AdapterDelivery {
        source: "codex",
        hook_type,
        key: None,
        platform_session_id: None,
        enqueued_at: None,
        input_data,
    }
}

#[test]
fn codex_reasoning_effort_uses_caller_observation() {
    let mut payload = rows("codex.json")
        .into_iter()
        .find(|row| row.id == "codex-in-SessionStart")
        .expect("recorded session start")
        .payload
        .expect("inbound payload");
    payload["effort"] = json!("unobserved");
    payload["transcript_path"] = json!("fixture-transcript");
    for effort in [Some("high"), None] {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let observations = FixtureObservations(effort);
        let adapter = CodexAdapter::new(
            "SessionStart",
            EpochScope::Local,
            &mut checkout,
            &observations,
        );
        let event = adapter
            .translate_to_hook_event(&delivery("SessionStart", payload.clone()))
            .expect("translated event")
            .expect("session start dispatched");
        assert_eq!(event.data.get("effort").and_then(Value::as_str), effort);
    }
}

#[test]
fn codex_cases_replay_equal() {
    let mut mismatches = Vec::new();
    let mut replayed = 0;
    for row in rows("codex.json") {
        let hook = row.hook_type.as_deref().expect("recorded Codex hook type");
        if matches!(hook, "PreModelRequest" | "PostModelRequest") {
            continue;
        }
        replayed += 1;
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = CodexAdapter::new(
            hook,
            EpochScope::Local,
            &mut checkout,
            &FixtureObservations(None),
        );
        let actual = match row.kind.as_str() {
            "inbound" => adapter
                .translate_to_hook_event(&delivery(hook, row.payload.expect("inbound payload")))
                .map(|event| event.as_ref().map(event_expect_json)),
            "outbound" => adapter
                .translate_from_hook_response(response_from_row(&row.raw))
                .map(|output| Some(json!({"output": output}))),
            kind => panic!("unexpected Codex row kind {kind:?}"),
        };
        match actual {
            Ok(value) if value.as_ref() == Some(&row.expect) => {}
            Ok(value) => mismatches.push(format!(
                "{}: expected {}, got {value:?}",
                row.id, row.expect
            )),
            Err(error) => mismatches.push(format!("{}: {error}", row.id)),
        }
    }
    assert_eq!(replayed, 26);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn codex_retired_model_request_hooks_are_absent() {
    let capabilities = provider_capabilities("codex").expect("Codex capabilities");
    let mut retired = Vec::new();
    for row in rows("codex.json") {
        let hook = row.hook_type.as_deref().expect("recorded Codex hook type");
        if !matches!(hook, "PreModelRequest" | "PostModelRequest") {
            continue;
        }
        retired.push(row.id);
        assert!(capabilities.get_hook(hook).is_none());
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = CodexAdapter::new(
            hook,
            EpochScope::Local,
            &mut checkout,
            &FixtureObservations(None),
        );
        let output = adapter
            .handle_native(
                &delivery(hook, row.payload.unwrap_or_else(|| json!({}))),
                |_| panic!("retired model request dispatched"),
            )
            .expect("retired delivery ignored");
        assert!(output.is_empty());
    }
    let divergence: Value =
        serde_json::from_str(include_str!("../fixtures/adapter_divergences.json"))
            .expect("lane fixture");
    let retirement = divergence["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "codex-model-request-retirement")
        .expect("retirement accounting");
    assert_eq!(json!(retired), retirement["adapter_cases"]);
    assert_eq!(
        retirement["pipeline_cases"],
        json!(["codex-pre-model-request", "codex-post-model-request"])
    );
    assert_eq!(
        retired,
        [
            "codex-in-PreModelRequest",
            "codex-in-PostModelRequest",
            "codex-out-PreModelRequest",
            "codex-out-PostModelRequest",
        ]
    );
}

#[test]
fn codex_lifecycle_keeps_wait_and_turn_evidence() {
    use gobby_ingress::adapters::codex::lifecycle::annotate_codex_app_event;
    use gobby_workflows::event::{
        HookEvent, HookEventType, SessionSource, TurnDisposition, WaitKind, WaitResolution,
    };
    use time::OffsetDateTime;

    let mut mismatches = Vec::new();
    let mut check = |name: &str,
                     method: &str,
                     params: Value,
                     data: Value,
                     disposition: TurnDisposition,
                     kind: Option<WaitKind>,
                     resolution: Option<WaitResolution>,
                     event_type: HookEventType| {
        let mut event = HookEvent {
            event_type: HookEventType::SessionStart,
            session_id: "session".into(),
            source: SessionSource::Codex,
            timestamp: OffsetDateTime::UNIX_EPOCH,
            data: data.as_object().unwrap().clone(),
            machine_id: None,
            cwd: None,
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata: Default::default(),
            lifecycle: Default::default(),
        };
        annotate_codex_app_event(&mut event, method, params.as_object().unwrap());
        if event.event_type != event_type
            || event.lifecycle.turn_disposition != disposition
            || event.lifecycle.wait_kind != kind
            || event.lifecycle.wait_resolution != resolution
            || event.lifecycle.provider_turn_key.as_deref() != Some("turn")
            || event.lifecycle.wait_token.as_deref() != data["request_id"].as_str()
        {
            mismatches.push(name.to_owned());
        }
    };
    let data = json!({"turn_id": "turn", "request_id": "request"});
    for status in [
        "completed",
        "failed",
        "cancelled",
        "canceled",
        "interrupted",
    ] {
        let (disposition, event_type) = match status {
            "completed" => (TurnDisposition::Completed, HookEventType::SessionStart),
            "interrupted" => (TurnDisposition::UserInterrupted, HookEventType::Interrupt),
            _ => (TurnDisposition::EndedNonUser, HookEventType::SessionStart),
        };
        check(
            status,
            "turn/completed",
            json!({"turn": {"status": status}}),
            data.clone(),
            disposition,
            None,
            None,
            event_type,
        );
    }
    for method in [
        "item/tool/requestUserInput",
        "item/requestUserInput",
        "turn/requestUserInput",
        "mcpServer/elicitation/request",
    ] {
        check(
            method,
            method,
            json!({}),
            data.clone(),
            TurnDisposition::Unknown,
            Some(WaitKind::Input),
            None,
            HookEventType::SessionStart,
        );
    }
    check(
        "approval",
        "item/commandExecution/requestApproval",
        json!({}),
        data.clone(),
        TurnDisposition::Unknown,
        Some(WaitKind::Approval),
        None,
        HookEventType::SessionStart,
    );
    check(
        "resolved",
        "serverRequest/resolved",
        json!({}),
        data.clone(),
        TurnDisposition::Unknown,
        None,
        Some(WaitResolution::Ambiguous),
        HookEventType::SessionStart,
    );
    check(
        "thread-input",
        "thread/status/changed",
        json!({"status": {"activeFlags": ["awaiting-input"]}}),
        data.clone(),
        TurnDisposition::Unknown,
        Some(WaitKind::Input),
        None,
        HookEventType::SessionStart,
    );
    check(
        "thread-approval",
        "thread/status/changed",
        json!({"status": "waiting-on-approval"}),
        data.clone(),
        TurnDisposition::Unknown,
        Some(WaitKind::Approval),
        None,
        HookEventType::SessionStart,
    );
    check(
        "thread-interruption",
        "thread/status/changed",
        json!({"status": {"type": "user-interrupted"}}),
        data.clone(),
        TurnDisposition::UserInterrupted,
        None,
        None,
        HookEventType::Interrupt,
    );
    check(
        "no-request",
        "item/requestUserInput",
        json!({}),
        json!({"turn_id": "turn"}),
        TurnDisposition::Unknown,
        None,
        None,
        HookEventType::SessionStart,
    );
    assert!(
        mismatches.is_empty(),
        "lifecycle mismatches: {mismatches:?}"
    );
}

const COMMAND_APPROVAL: &str = "item/commandExecution/requestApproval";
const FILE_APPROVAL: &str = "item/fileChange/requestApproval";
const USER_INPUT: &str = "item/tool/requestUserInput";
const ELICITATION: &str = "mcpServer/elicitation/request";
const RESOLVED: &str = "serverRequest/resolved";

fn app_event(method: &str, params: Value, data: Value) -> gobby_workflows::event::HookEvent {
    use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};

    let mut event = HookEvent {
        event_type: if method == RESOLVED {
            HookEventType::Notification
        } else {
            HookEventType::BeforeTool
        },
        session_id: "session".into(),
        source: SessionSource::Codex,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().unwrap().clone(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    };
    gobby_ingress::adapters::codex::lifecycle::annotate_codex_app_event(
        &mut event,
        method,
        params.as_object().unwrap(),
    );
    event
}

/// `serverRequest/resolved` names the JSON-RPC id, so the wait must open under it.
#[test]
fn codex_app_waits_open_under_the_json_rpc_id() {
    use gobby_workflows::event::WaitKind;

    let mut mismatches = Vec::new();
    for (method, kind) in [
        (COMMAND_APPROVAL, WaitKind::Approval),
        (FILE_APPROVAL, WaitKind::Approval),
        (USER_INPUT, WaitKind::Input),
        (ELICITATION, WaitKind::Input),
    ] {
        let lifecycle = app_event(
            method,
            json!({"_gobby_request_id": "rpc", "itemId": "item"}),
            json!({"turn_id": "turn", "item_id": "item"}),
        )
        .lifecycle;
        if lifecycle.wait_token.as_deref() != Some("rpc") || lifecycle.wait_kind != Some(kind) {
            mismatches.push((method, lifecycle.wait_token));
        }
    }
    assert!(mismatches.is_empty(), "wait mismatches: {mismatches:?}");
}

#[test]
fn codex_app_integer_request_id_matches_its_resolved_notification() {
    use gobby_workflows::event::WaitResolution;

    let opened = app_event(
        COMMAND_APPROVAL,
        json!({"_gobby_request_id": 7, "itemId": "item"}),
        json!({"turn_id": "turn", "item_id": "item"}),
    )
    .lifecycle;
    let resolved = app_event(
        RESOLVED,
        json!({"threadId": "session", "requestId": 7}),
        json!({"threadId": "session", "requestId": 7}),
    )
    .lifecycle;
    assert_eq!(
        (
            opened.wait_token.as_deref(),
            resolved.wait_token.as_deref(),
            resolved.wait_resolution,
        ),
        (Some("7"), Some("7"), Some(WaitResolution::Ambiguous))
    );
}

#[test]
fn codex_app_elicitation_without_its_own_id_opens_a_wait() {
    use gobby_workflows::event::WaitKind;

    let lifecycle = app_event(
        ELICITATION,
        json!({"_gobby_request_id": 7, "mode": "form"}),
        json!({"turn_id": "turn", "item_id": ""}),
    )
    .lifecycle;
    assert_eq!(
        (
            lifecycle.wait_token.as_deref(),
            lifecycle.wait_kind,
            lifecycle.request_id.as_deref(),
        ),
        (Some("7"), Some(WaitKind::Input), None)
    );
}

#[test]
fn codex_app_request_without_a_json_rpc_id_keeps_the_item_token() {
    for method in [COMMAND_APPROVAL, FILE_APPROVAL, USER_INPUT, ELICITATION] {
        for params in [json!({}), json!({"_gobby_request_id": null})] {
            let lifecycle = app_event(
                method,
                params.clone(),
                json!({"turn_id": "turn", "item_id": "item"}),
            )
            .lifecycle;
            assert_eq!(
                lifecycle.wait_token.as_deref(),
                Some("item"),
                "{method} {params}"
            );
            assert!(lifecycle.wait_kind.is_some(), "{method} {params}");
        }
    }
}

/// The provider writes a request's own `requestId`, so it must not name the wait.
#[test]
fn codex_app_request_ignores_the_providers_own_request_id() {
    for method in [COMMAND_APPROVAL, FILE_APPROVAL, USER_INPUT, ELICITATION] {
        let lifecycle = app_event(
            method,
            json!({"_gobby_request_id": "rpc", "requestId": "provider"}),
            json!({"turn_id": "turn", "item_id": "item"}),
        )
        .lifecycle;
        assert_eq!(lifecycle.wait_token.as_deref(), Some("rpc"), "{method}");
    }
}

#[test]
fn codex_app_request_id_of_another_type_keeps_the_item_token() {
    for id in [
        json!(""),
        json!(true),
        json!(1.5),
        json!([7]),
        json!({"id": 7}),
    ] {
        let lifecycle = app_event(
            COMMAND_APPROVAL,
            json!({"_gobby_request_id": id, "requestId": "provider"}),
            json!({"turn_id": "turn", "item_id": "item"}),
        )
        .lifecycle;
        assert_eq!(lifecycle.wait_token.as_deref(), Some("item"), "{id}");
    }
}

/// Tool starts and finishes pair by `request_id`, so the wait token must not replace it.
#[test]
fn codex_app_request_id_stays_the_item_id() {
    for method in [COMMAND_APPROVAL, FILE_APPROVAL, USER_INPUT, ELICITATION] {
        let opened = app_event(
            method,
            json!({"_gobby_request_id": "rpc", "itemId": "item"}),
            json!({"turn_id": "turn", "item_id": "item"}),
        )
        .lifecycle;
        let finished = app_event(
            "item/completed",
            json!({"item": {"id": "item"}}),
            json!({"turn_id": "turn", "item_id": "item"}),
        )
        .lifecycle;
        assert_eq!(opened.request_id.as_deref(), Some("item"), "{method}");
        assert_eq!(opened.request_id, finished.request_id, "{method}");
    }
}

#[test]
fn codex_shared_tool_aliases_match_python() {
    use gobby_ingress::adapters::codex::shared::TOOL_MAP;
    assert_eq!(
        TOOL_MAP,
        &[
            ("read_file", "Read"),
            ("ReadFile", "Read"),
            ("write_file", "Write"),
            ("WriteFile", "Write"),
            ("edit_file", "Edit"),
            ("EditFile", "Edit"),
            ("run_shell_command", "Bash"),
            ("RunShellCommand", "Bash"),
            ("commandExecution", "Bash"),
            ("glob", "Glob"),
            ("grep", "Grep"),
            ("GlobTool", "Glob"),
            ("GrepTool", "Grep"),
        ]
    );
}

#[test]
fn codex_translates_non_shell_tool_alias() {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
    let adapter = CodexAdapter::new(
        "PreToolUse",
        EpochScope::Local,
        &mut checkout,
        &FixtureObservations(None),
    );
    let event = adapter
        .translate_to_hook_event(&delivery(
            "PreToolUse",
            json!({"tool_name": "GlobTool", "tool_input": {"pattern": "*.txt"}}),
        ))
        .expect("translated event")
        .expect("tool event dispatched");

    assert_eq!(
        (
            event.data.get("tool_name").and_then(Value::as_str),
            event
                .metadata
                .get("original_tool_name")
                .and_then(Value::as_str),
        ),
        (Some("Glob"), Some("GlobTool")),
    );
}

#[test]
fn codex_without_context_channel_leaves_pending_page_untouched() {
    use gobby_ingress::adapters::degradation::ContextPiece;
    use gobby_workflows::event::HookResponse;

    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
    let adapter = CodexAdapter::new(
        "SessionEnd",
        EpochScope::Local,
        &mut checkout,
        &FixtureObservations(None),
    );
    let pending = vec![ContextPiece {
        part: "note".into(),
        body: "A pending note".into(),
        number: 0,
        total: 0,
    }];
    let mut effects = Vec::new();
    let output = adapter
        .render_with_context(HookResponse::default(), Some(pending), 100, |effect| {
            effects.push(effect);
            Ok(())
        })
        .expect("render session end");

    assert_eq!(Value::Object(output), json!({"continue": true}));
    assert!(effects.is_empty(), "unexpected paging effects: {effects:?}");
}

#[test]
fn codex_context_degradation_matches_python() {
    use gobby_ingress::adapters::degradation::{
        AdapterDegradationKind, ContextEffect, ContextPiece, record_unsupported_response_fields,
    };
    use gobby_workflows::event::HookResponse;

    let first = "a".repeat(400);
    let second = "b".repeat(400);
    let mut initial = HookResponse::default();
    initial.add_context(
        [
            ("first".into(), first.clone()),
            ("second".into(), second.clone()),
        ],
        false,
    );
    let queued = || {
        vec![ContextPiece {
            part: "second".into(),
            body: second.clone(),
            number: 0,
            total: 0,
        }]
    };
    let mut mismatches = Vec::new();
    for (name, hook, response, pending, limit, expected, expected_effects) in [
        (
            "first-page",
            "SessionStart",
            initial,
            Vec::new(),
            650,
            json!({"continue": true, "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": format!("{first}\n\ncontext continues on the next delivery: second")}}),
            vec![
                ContextEffect::Report("aggregate_len=802 limit=650 paged_parts=1".into()),
                ContextEffect::Stage(queued()),
            ],
        ),
        (
            "continuation",
            "PostToolUse",
            HookResponse::default(),
            queued(),
            650,
            json!({"continue": true, "hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": second}}),
            vec![ContextEffect::Stage(Vec::new())],
        ),
        (
            "visible-message",
            "PostCompact",
            HookResponse {
                system_message: Some("Notice".into()),
                context: Some("Context".into()),
                ..HookResponse::default()
            },
            Vec::new(),
            100,
            json!({"continue": true, "systemMessage": "Notice\n\nContext"}),
            Vec::new(),
        ),
        (
            "diagnostic",
            "Interrupt",
            HookResponse {
                system_message: Some("Notice".into()),
                context: Some("Context".into()),
                ..HookResponse::default()
            },
            Vec::new(),
            100,
            json!({"systemMessage": "Notice"}),
            Vec::new(),
        ),
        (
            "unsupported-display",
            "SessionEnd",
            HookResponse {
                display_content: Some("Display".into()),
                ..HookResponse::default()
            },
            Vec::new(),
            100,
            json!({"continue": true}),
            Vec::new(),
        ),
    ] {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = CodexAdapter::new(
            hook,
            EpochScope::Local,
            &mut checkout,
            &FixtureObservations(None),
        );
        let mut effects = Vec::new();
        let output = adapter
            .render_with_context(response, Some(pending), limit, |effect| {
                effects.push(effect);
                Ok(())
            })
            .map(Value::Object);
        match output {
            Ok(output) if output == expected => {}
            Ok(output) => mismatches.push(format!("{name}: expected {expected}, got {output}")),
            Err(error) => mismatches.push(format!("{name}: {error}")),
        }
        if effects != expected_effects {
            mismatches.push(format!(
                "{name}: expected effects {expected_effects:?}, got {effects:?}"
            ));
        }
    }
    let mut fields = Vec::new();
    let dropped = record_unsupported_response_fields(
        &json!({"display_content": "Display"}),
        "codex",
        Some("SessionEnd"),
        |record| {
            fields.push((
                record.kind,
                record.response_field.to_owned(),
                record.destination_channel == "none",
            ));
        },
    );
    if dropped != ["display_content"]
        || fields
            != [(
                AdapterDegradationKind::DroppedField,
                "display_content".to_owned(),
                true,
            )]
    {
        mismatches.push(format!("unsupported display: {dropped:?} {fields:?}"));
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn codex_records_unsupported_response_fields() {
    use gobby_ingress::adapters::degradation::AdapterDegradation;
    use gobby_workflows::event::HookResponse;
    use std::cell::RefCell;

    let mut mismatches = Vec::new();
    for (hook, response, expected_output, expected_field) in [
        (
            "SessionEnd",
            HookResponse {
                display_content: Some("Display".into()),
                ..HookResponse::default()
            },
            json!({"continue": true}),
            "display_content",
        ),
        (
            "Interrupt",
            HookResponse {
                system_message: Some("Notice".into()),
                context: Some("Context".into()),
                ..HookResponse::default()
            },
            json!({"systemMessage": "Notice"}),
            "context",
        ),
    ] {
        let records = RefCell::new(Vec::new());
        let recorder = |record: AdapterDegradation<'_>| {
            records
                .borrow_mut()
                .push(serde_json::to_value(record).expect("degradation record"))
        };
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        let adapter = CodexAdapter::new(
            hook,
            EpochScope::Local,
            &mut checkout,
            &FixtureObservations(None),
        )
        .with_degradation_recorder(&recorder);
        let output = adapter
            .render_with_context(response, Some(Vec::new()), 650, |_| Ok(()))
            .map(Value::Object);
        if output.as_ref().ok() != Some(&expected_output) {
            mismatches.push(format!("{hook}: output {output:?}"));
        }
        let expected_record = json!({"provider": "codex", "hook_type": hook, "kind": "dropped_field", "response_field": expected_field, "destination_channel": "none", "detail": null});
        if *records.borrow() != [expected_record] {
            mismatches.push(format!("{hook}: records {:?}", records.borrow()));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
