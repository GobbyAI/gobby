use std::cell::RefCell;
use std::io::Cursor;

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::agy::{
    AgyAdapter, AgyAdmission, AgyDispatch, AgyError, AgyStartEffects, AgyStartupClaim,
};
use gobby_ingress::adapters::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use gobby_ingress::adapters::degradation::ContextError;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{claimed_outcomes, event_expect_json, response_from_row, rows};

struct NoHelp;

impl HelpRouting for NoHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

fn admission() -> AgyAdmission {
    AgyAdmission::default()
}

fn delivery(hook_type: &str, input_data: Value) -> AdapterDelivery<'_> {
    AdapterDelivery {
        source: "agy",
        hook_type,
        key: None,
        platform_session_id: None,
        enqueued_at: None,
        input_data,
    }
}

fn translate_without_transcript(
    origin: EpochScope,
    native: &AdapterDelivery<'_>,
) -> Option<HookEvent> {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(origin, "", &local, &mut backend);
    let event = AgyAdapter::new(origin, admission(), &NoHelp)
        .translate_event(native, &mut checkout, None::<&mut Cursor<Vec<u8>>>)
        .unwrap();
    assert!(backend.is_complete());
    event
}

#[test]
fn agy_cases_replay_equal() {
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp);
    let mut differences = Vec::new();
    for row in rows("agy.json") {
        let hook = row.hook_type.as_deref().expect("recorded AGY hook type");
        let (actual, expected) = match row.kind.as_str() {
            "inbound" => {
                let native = delivery(hook, row.payload.expect("recorded AGY payload"));
                let event = translate_without_transcript(EpochScope::Local, &native);
                (
                    event.as_ref().map(event_expect_json),
                    Some(json!({"event": row.expect["event"]})),
                )
            }
            "outbound" => (
                Some(Value::Object(
                    adapter
                        .translate_response(hook, response_from_row(&row.raw))
                        .expect("recorded response fits"),
                )),
                Some(row.expect["output"].clone()),
            ),
            kind => panic!("{}: unexpected AGY corpus kind {kind}", row.id),
        };
        if actual != expected {
            differences.push(format!("{}: expected {expected:?}, got {actual:?}", row.id));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn site_row_30_agy_node_no_backfill() {
    let row = rows("node_origin.json")
        .into_iter()
        .find(|row| row.id == "agy-node-prompt-backfill")
        .expect("recorded AGY node case");
    let origin = EpochScope::admit(
        Some("0f1e2d3c-4b5a-4968-8776-655443322110"),
        Some("0f1e2d3c-4b5a-4968-8776-655443322110"),
        Ok("7a1e2b3c-4d5e-4f60-8172-839405162738"),
    )
    .expect("fixture remote origin");
    let event = translate_without_transcript(
        origin,
        &delivery(row.hook_type.as_deref().unwrap(), row.payload.unwrap()),
    )
    .expect("node invocation must still translate");
    assert_eq!(event.event_type, HookEventType::BeforeAgent);
    assert!(event.data.get("prompt").is_none());
    assert_eq!(
        event_expect_json(&event),
        json!({"event": row.expect["event"]})
    );
}

fn invocation<'a>(hook: &'a str, prompt: Option<&str>, invocation_num: u32) -> AdapterDelivery<'a> {
    let mut payload = json!({
        "conversationId": "6c1d2e3f-4a5b-4c6d-8e7f-9a0b1c2d3e4f",
        "workspacePaths": ["/srv/app"],
        "invocationNum": invocation_num,
    });
    if let Some(prompt) = prompt {
        payload["prompt"] = json!(prompt);
    }
    delivery(hook, payload)
}

#[test]
fn agy_local_prompt_backfill_uses_current_user_turn() {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let mut transcript = Cursor::new(
        b"{\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"content\":\"Summarize the notes.\"}\n",
    );
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp);
    let event = adapter
        .translate_event(
            &invocation("PreInvocation", None, 0),
            &mut checkout,
            Some(&mut transcript),
        )
        .expect("ordinary transcript read")
        .expect("invocation event");
    assert_eq!(event.event_type, HookEventType::BeforeAgent);
    assert_eq!(
        event.data.get("prompt"),
        Some(&json!("Summarize the notes."))
    );
}

struct TraceEffects<'a>(&'a RefCell<Vec<String>>);

impl AgyStartEffects for TraceEffects<'_> {
    fn stage_clear_help_deferred_activation(&mut self, platform_session_id: &str) {
        self.0
            .borrow_mut()
            .push(format!("effect:{platform_session_id}"));
    }
}

#[test]
fn agy_pre_invocation_orders_start_and_original() {
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let trace = RefCell::new(Vec::new());
    let mut effects = TraceEffects(&trace);
    let output = adapter
        .handle_invocation(
            &invocation("PreInvocation", Some("Summarize the notes."), 0),
            &mut checkout,
            None::<&mut Cursor<Vec<u8>>>,
            |event| {
                let (label, context, message, platform_session_id) = match event.event_type {
                    HookEventType::SessionStart => (
                        "start",
                        "Start context.",
                        "Start message.",
                        Some("fixture-session".to_owned()),
                    ),
                    HookEventType::BeforeAgent => {
                        ("original", "Turn context.", "Turn message.", None)
                    }
                    kind => panic!("unexpected event {kind:?}"),
                };
                trace.borrow_mut().push(label.into());
                Ok(AgyDispatch {
                    response: HookResponse {
                        decision: HookDecision::Allow,
                        context: Some(context.into()),
                        system_message: Some(message.into()),
                        ..HookResponse::default()
                    },
                    platform_session_id,
                })
            },
            Some(&mut effects),
        )
        .expect("ordinary invocation dispatch");
    assert_eq!(
        *trace.borrow(),
        ["start", "effect:fixture-session", "original"]
    );
    assert_eq!(
        output,
        json!({"injectSteps":[
            {"ephemeralMessage":"Start context.\n\nTurn context."},
            {"userMessage":"Start message.\n\nTurn message."}
        ]}),
    );
}

#[test]
fn agy_context_overflow_retains_merged_response() {
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let trace = RefCell::new(Vec::new());
    let mut effects = TraceEffects(&trace);
    // Word-broken text pages; the pages that do not fit wait for a queue the caller lacks.
    let start_context = "word ".repeat(ADDITIONAL_CONTEXT_LIMIT / 5);
    let original_response = HookResponse {
        decision: HookDecision::Deny,
        reason: Some("Original reason.".into()),
        context: Some("Turn context.".into()),
        system_message: Some("Turn message.".into()),
        ..HookResponse::default()
    };
    let error = adapter
        .handle_invocation(
            &invocation("PreInvocation", Some("Summarize the notes."), 0),
            &mut checkout,
            None::<&mut Cursor<Vec<u8>>>,
            |event| {
                let (label, response, platform_session_id) = match event.event_type {
                    HookEventType::SessionStart => (
                        "start",
                        HookResponse {
                            decision: HookDecision::Allow,
                            context: Some(start_context.clone()),
                            system_message: Some("Start message.".into()),
                            ..HookResponse::default()
                        },
                        Some("fixture-session".to_owned()),
                    ),
                    HookEventType::BeforeAgent => ("original", original_response.clone(), None),
                    kind => panic!("unexpected event {kind:?}"),
                };
                trace.borrow_mut().push(label.into());
                Ok(AgyDispatch {
                    response,
                    platform_session_id,
                })
            },
            Some(&mut effects),
        )
        .expect_err("merged context exceeds one delivery without a queue");
    let AgyError::Context { response, cause } = error else {
        panic!("expected a context error, got {error:?}");
    };
    assert!(
        matches!(cause, ContextError::QueueUnavailable(_)),
        "{cause:?}"
    );
    let expected = HookResponse {
        context: Some(format!("{start_context}\n\nTurn context.")),
        system_message: Some("Start message.\n\nTurn message.".into()),
        ..original_response
    };
    assert_eq!(*response, expected);
    assert_eq!(
        response.context_contributors(),
        [
            ("response.context".to_owned(), start_context),
            ("response.context".to_owned(), "Turn context.".to_owned()),
        ]
    );
    assert_eq!(
        *trace.borrow(),
        ["start", "effect:fixture-session", "original"]
    );
}

#[test]
fn agy_single_dispatch_overflow_retains_response() {
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let dispatched = HookResponse {
        decision: HookDecision::Allow,
        context: Some("word ".repeat(ADDITIONAL_CONTEXT_LIMIT / 5 + 1)),
        system_message: Some("Start message.".into()),
        ..HookResponse::default()
    };
    let mut dispatches = 0;
    let error = adapter
        .handle_invocation(
            &invocation("SessionStart", Some("Summarize the notes."), 0),
            &mut checkout,
            None::<&mut Cursor<Vec<u8>>>,
            |_| {
                dispatches += 1;
                Ok(AgyDispatch {
                    response: dispatched.clone(),
                    platform_session_id: None,
                })
            },
            None,
        )
        .expect_err("start context exceeds one delivery without a queue");
    let AgyError::Context { response, cause } = error else {
        panic!("expected a context error, got {error:?}");
    };
    assert!(
        matches!(cause, ContextError::QueueUnavailable(_)),
        "{cause:?}"
    );
    assert_eq!(*response, dispatched);
    assert_eq!(dispatches, 1);
}

struct SyntheticHelp;

impl HelpRouting for SyntheticHelp {
    fn help_prefix(&self, prompt: &str) -> Option<String> {
        prompt
            .starts_with("/example-help")
            .then(|| "/example-help".into())
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

#[test]
fn agy_help_dispatches_only_original() {
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &SyntheticHelp);
    for (hook, prompt, expected) in [
        ("SessionStart", "/example-help", vec![]),
        (
            "SessionStart",
            "Summarize the notes.",
            vec![HookEventType::SessionStart],
        ),
        (
            "PreInvocation",
            "/example-help",
            vec![HookEventType::BeforeAgent],
        ),
        (
            "PreInvocation",
            "Summarize the notes.",
            vec![HookEventType::SessionStart, HookEventType::BeforeAgent],
        ),
    ] {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::new([]);
        let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
        let mut trace = Vec::new();
        adapter
            .handle_invocation(
                &invocation(hook, Some(prompt), 0),
                &mut checkout,
                None::<&mut Cursor<Vec<u8>>>,
                |event| {
                    trace.push(event.event_type);
                    Ok(AgyDispatch {
                        response: HookResponse::default(),
                        platform_session_id: None,
                    })
                },
                None,
            )
            .expect("ordinary help dispatch");
        assert_eq!(trace, expected, "{hook}: {prompt}");
    }
}

#[test]
fn agy_later_invocation_translates_before_model() {
    let event = translate_without_transcript(
        EpochScope::Local,
        &invocation("PreInvocation", Some("Summarize notes."), 1),
    )
    .expect("later invocation event");
    assert_eq!(event.event_type, HookEventType::BeforeModel);
}

#[test]
fn agy_start_effect_requires_complete_start_result() {
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp);
    for (id, context, decision, writer) in [
        (None, Some("Start context."), HookDecision::Allow, true),
        (Some(""), Some("Start context."), HookDecision::Allow, true),
        (Some("fixture-session"), None, HookDecision::Allow, true),
        (
            Some("fixture-session"),
            Some("Start context."),
            HookDecision::Allow,
            false,
        ),
    ] {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::new([]);
        let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
        let trace = RefCell::new(Vec::new());
        let mut effects = TraceEffects(&trace);
        let effects: Option<&mut dyn AgyStartEffects> =
            if writer { Some(&mut effects) } else { None };
        adapter
            .handle_invocation(
                &invocation("PreInvocation", Some("Summarize the notes."), 0),
                &mut checkout,
                None::<&mut Cursor<Vec<u8>>>,
                |event| {
                    if event.event_type == HookEventType::SessionStart {
                        trace.borrow_mut().push("start".into());
                        Ok(AgyDispatch {
                            response: HookResponse {
                                decision,
                                context: context.map(str::to_owned),
                                ..HookResponse::default()
                            },
                            platform_session_id: id.map(str::to_owned),
                        })
                    } else {
                        trace.borrow_mut().push("original".into());
                        Ok(AgyDispatch {
                            response: HookResponse::default(),
                            platform_session_id: None,
                        })
                    }
                },
                effects,
            )
            .expect("ordinary invocation dispatch");
        assert_eq!(*trace.borrow(), ["start", "original"]);
    }
}

#[test]
fn agy_startup_carries_admitted_claim() {
    let session_id = Uuid::from_u128(42);
    let adapter = AgyAdapter::new(
        EpochScope::Local,
        AgyAdmission {
            startup_claim: Some(AgyStartupClaim {
                session_id,
                generation: 1,
                owner_token: "synthetic-owner".into(),
            }),
            hint_rejected: false,
        },
        &NoHelp,
    );
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let mut events = Vec::new();
    adapter
        .handle_invocation(
            &invocation("SessionStart", Some("Summarize the notes."), 0),
            &mut checkout,
            None::<&mut Cursor<Vec<u8>>>,
            |event| {
                events.push(event);
                Ok(AgyDispatch {
                    response: HookResponse::default(),
                    platform_session_id: None,
                })
            },
            None,
        )
        .expect("ordinary startup");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, HookEventType::SessionStart);
    assert_eq!(
        events[0].metadata.get("_gobby_startup_claim"),
        Some(&json!({
            "session_id": session_id.to_string(),
            "generation": 1,
            "owner_token": "synthetic-owner",
        }))
    );
}

#[test]
fn agy_first_and_repeated_start_banner() {
    let adapter = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp);
    let banner = "Gobby Session ID: synthetic-app#42";
    for first in [true, false] {
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::new([]);
        let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
        let output = adapter
            .handle_invocation(
                &invocation("PreInvocation", Some("Summarize the notes."), 0),
                &mut checkout,
                None::<&mut Cursor<Vec<u8>>>,
                |event| {
                    let response = if event.event_type == HookEventType::SessionStart {
                        HookResponse {
                            system_message: Some(banner.into()),
                            metadata: serde_json::Map::from_iter([(
                                "_first_hook_for_session".into(),
                                json!(first),
                            )]),
                            ..HookResponse::default()
                        }
                    } else {
                        HookResponse {
                            system_message: Some("Turn message.".into()),
                            ..HookResponse::default()
                        }
                    };
                    Ok(AgyDispatch {
                        response,
                        platform_session_id: None,
                    })
                },
                None,
            )
            .expect("ordinary banner rendering");
        let expected = if first {
            format!("{banner}\n\nTurn message.")
        } else {
            "Turn message.".into()
        };
        assert_eq!(output, json!({"injectSteps":[{"userMessage":expected}]}));
    }
}

#[test]
fn agy_inbound_hook_names_match_exact_provider_spelling() {
    for (hook, expected) in [
        ("PostInvocation", HookEventType::AfterAgent),
        ("after_agent", HookEventType::Notification),
    ] {
        let event = translate_without_transcript(
            EpochScope::Local,
            &invocation(hook, Some("Summarize the notes."), 0),
        )
        .expect("ordinary completion event");
        assert_eq!(event.event_type, expected, "{hook}");
        assert_eq!(event.metadata.get("_native_hook_type"), Some(&json!(hook)));
    }
}

#[test]
fn native_hook_ingress_has_no_completed_after_agent_stop_pairing() {
    use gobby_ingress::adapters::capabilities::provider_capabilities;
    use gobby_workflows::event::TurnDisposition;

    let mut hooks = Vec::new();
    for source in ["agy", "claude", "codex", "droid", "grok", "unknown"] {
        let profile = provider_capabilities(source).expect("hook provider capabilities");
        for hook in profile.hook_events {
            if hook.event_type == "after_agent" {
                hooks.push((source, hook.hook_name));
            }
        }
    }
    assert_eq!(
        hooks,
        [("agy", "PostInvocation")],
        "audit each new AfterAgent disposition and Stop pairing: NativeStop has no one-job-per-turn dedup"
    );
    let mut completed = Vec::new();
    for (source, hook) in hooks {
        let event = translate_without_transcript(EpochScope::Local, &invocation(hook, None, 1))
            .expect("declared AfterAgent hook translates");
        assert_eq!(event.event_type, HookEventType::AfterAgent);
        if event.lifecycle.turn_disposition == TurnDisposition::Completed {
            let profile = provider_capabilities(source).expect("hook provider capabilities");
            assert!(
                !profile
                    .hook_events
                    .iter()
                    .any(|hook| hook.event_type == "stop"),
                "{source} pairs Completed AfterAgent with Stop, but NativeStop has no one-job-per-turn dedup"
            );
            completed.push(source);
        }
    }
    assert!(
        completed.is_empty(),
        "new Completed AfterAgent producers require a pairing review: {completed:?}"
    );
}

#[test]
fn agy_without_context_channel_keeps_pending() {
    use gobby_ingress::adapters::degradation::ContextPiece;

    let pending = vec![ContextPiece {
        part: "note".into(),
        body: "A pending note.".into(),
        number: 0,
        total: 0,
    }];
    let mut effects = Vec::new();
    let result = AgyAdapter::new(EpochScope::Local, admission(), &NoHelp)
        .render_with_context(
            "PostToolUse",
            &HookResponse::default(),
            Some(pending),
            96,
            |effect| {
                effects.push(effect);
                Ok(())
            },
        )
        .expect("render post-tool observation");

    assert!(result.is_empty());
    assert!(effects.is_empty(), "unexpected paging effects: {effects:?}");
}

#[test]
fn agy_outcome_ignores_provider_claims() {
    let (observed, expected) = claimed_outcomes("agy", |native| {
        translate_without_transcript(EpochScope::Local, native)
    });
    assert_eq!(observed, expected);
}

fn recorded_file_calls() -> Vec<Value> {
    // Field names are from the supervised AGY 1.6.4 run. Values are synthetic.
    serde_json::from_str(include_str!("agy_file_tools_1_6_4.json")).unwrap()
}

#[test]
fn agy_current_write_resolves_path_and_content() {
    let calls = recorded_file_calls();
    let write = &calls[0];
    let native = delivery("PreToolUse", json!({"toolCall": write}));
    let event = translate_without_transcript(EpochScope::Local, &native).unwrap();

    assert_eq!(event.data["tool_name"], "Write");
    assert_eq!(event.data["canonical_tool_kind"], "write");
    assert_eq!(
        event.data["canonical_file_paths"],
        json!(["src/example.rs"])
    );
    assert_eq!(event.data["tool_input"]["file_path"], "src/example.rs");
    assert_eq!(event.data["tool_input"]["content"], "fn example() {}\n");
    assert_eq!(event.data["_raw_tool_input"], write["args"]);
}

#[test]
fn agy_current_edit_resolves_only_the_path_on_both_hook_phases() {
    let args = json!({"Path": "agy-check.txt", "Target": "beta", "Replacement": "gamma"});
    for hook_type in ["PreToolUse", "PostToolUse"] {
        let native = delivery(
            hook_type,
            json!({"toolCall": {"name": "edit_file", "args": args}}),
        );
        let event = translate_without_transcript(EpochScope::Local, &native).unwrap();

        assert_eq!(event.data["tool_name"], "Edit", "{hook_type}");
        assert_eq!(event.data["canonical_tool_kind"], "write", "{hook_type}");
        assert_eq!(
            event.data["canonical_file_paths"],
            json!(["agy-check.txt"]),
            "{hook_type}"
        );
        assert_eq!(event.data["tool_input"]["file_path"], "agy-check.txt");
        assert_eq!(event.data["tool_input"]["Target"], "beta");
        assert_eq!(event.data["tool_input"]["Replacement"], "gamma");
        assert_eq!(event.data["_raw_tool_input"], args);
    }
}

#[test]
fn agy_current_read_resolves_path_with_or_without_line_bounds() {
    let calls = recorded_file_calls();
    for read in &calls[1..] {
        let native = delivery("PreToolUse", json!({"toolCall": read}));
        let event = translate_without_transcript(EpochScope::Local, &native).unwrap();

        assert_eq!(event.data["tool_name"], "Read");
        assert_eq!(event.data["canonical_tool_kind"], "read");
        assert_eq!(
            event.data["canonical_file_paths"],
            json!(["src/example.rs"])
        );
        assert_eq!(event.data["tool_input"]["file_path"], "src/example.rs");
        assert_eq!(event.data["_raw_tool_input"], read["args"]);
    }
}

#[test]
fn agy_current_write_keeps_every_path_in_the_normalized_input() {
    for (args, expected) in [
        (
            json!({"Path": "notes.rs", "file_path": "Dockerfile"}),
            vec!["notes.rs", "Dockerfile"],
        ),
        (
            json!({"Path": "Dockerfile", "file_path": "notes.rs", "file_paths": ["extra.rs"]}),
            vec!["Dockerfile", "notes.rs", "extra.rs"],
        ),
        (
            json!({"Path": "notes.rs", "TargetFile": "Dockerfile", "file_paths": ["extra.rs"]}),
            vec!["notes.rs", "Dockerfile", "extra.rs"],
        ),
    ] {
        let native = delivery(
            "PreToolUse",
            json!({"toolCall": {"name": "write_file", "args": args}}),
        );
        let event = translate_without_transcript(EpochScope::Local, &native).unwrap();
        let paths = event.data["tool_input"]["file_paths"].as_array().unwrap();
        assert_eq!(paths.len(), expected.len(), "{args}: {paths:?}");
        for path in expected {
            assert!(
                paths.contains(&json!(path)),
                "{path} missing from {paths:?}"
            );
        }
        assert_eq!(event.data["_raw_tool_input"], args);
    }
}

#[test]
fn agy_legacy_file_tools_share_canonical_path_tracking() {
    for (name, field, canonical) in [
        ("write_to_file", "TargetFile", "Write"),
        ("view_file", "AbsolutePath", "Read"),
        ("replace_file_content", "TargetFile", "Edit"),
        ("list_dir", "DirectoryPath", "Ls"),
    ] {
        let native = delivery(
            "PreToolUse",
            json!({"toolCall": {"name": name, "args": {field: "src/example.rs"}}}),
        );
        let event = translate_without_transcript(EpochScope::Local, &native).unwrap();
        assert_eq!(event.data["tool_name"], canonical, "{name}");
        assert_eq!(
            event.data["tool_input"]["file_path"], "src/example.rs",
            "{name}"
        );
        assert_eq!(
            event.data["canonical_file_path"], "src/example.rs",
            "{name}"
        );
    }
}
