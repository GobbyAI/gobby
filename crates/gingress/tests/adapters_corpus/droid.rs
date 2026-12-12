// Prepared against the admitted-origin and caller-provided checkout/read seams.
use std::io::Cursor;

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::droid::DroidAdapter;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::event::{HookEvent, HookEventType, TurnDisposition};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};
use serde_json::{Value, json};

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

fn delivery(hook_type: &str, input_data: Value) -> AdapterDelivery<'_> {
    AdapterDelivery {
        source: "droid",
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
    let event = DroidAdapter::new(origin, &NoHelp)
        .translate_event(native, &mut checkout, None::<&mut Cursor<Vec<u8>>>)
        .unwrap();
    assert!(backend.is_complete());
    event
}

#[test]
fn droid_cases_replay_equal() {
    let adapter = DroidAdapter::new(EpochScope::Local, &NoHelp);
    let mut differences = Vec::new();
    for row in rows("droid.json") {
        let hook = row.hook_type.as_deref().expect("recorded Droid hook type");
        let (actual, expected) = match row.kind.as_str() {
            "inbound" => {
                let native = delivery(hook, row.payload.expect("recorded Droid payload"));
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
            kind => panic!("{}: unexpected Droid corpus kind {kind}", row.id),
        };
        if actual != expected {
            differences.push(format!("{}: expected {expected:?}, got {actual:?}", row.id));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

fn remote_origin() -> EpochScope {
    EpochScope::admit(
        Some("0f1e2d3c-4b5a-4968-8776-655443322110"),
        Some("0f1e2d3c-4b5a-4968-8776-655443322110"),
        Ok("7a1e2b3c-4d5e-4f60-8172-839405162738"),
    )
    .expect("fixture remote origin")
}

fn node_case(id: &str) -> HookEvent {
    let row = rows("node_origin.json")
        .into_iter()
        .find(|row| row.id == id)
        .expect("recorded Droid node case");
    let event = translate_without_transcript(
        remote_origin(),
        &delivery(row.hook_type.as_deref().unwrap(), row.payload.unwrap()),
    )
    .expect("node notification must still translate");
    assert_eq!(
        event_expect_json(&event),
        json!({"event": row.expect["event"]})
    );
    event
}

#[test]
fn site_row_28_droid_node_wait_unset() {
    let event = node_case("droid-node-permission-wait");
    assert_eq!(event.event_type, HookEventType::Notification);
    assert_eq!(event.lifecycle.wait_kind, None);
    assert_eq!(event.lifecycle.wait_token.as_deref(), Some("toolu_5"));
}

#[test]
fn site_row_29_droid_node_no_interrupt() {
    let event = node_case("droid-node-idle-cancel");
    assert_eq!(event.event_type, HookEventType::Notification);
    assert_eq!(event.lifecycle.turn_disposition, TurnDisposition::Unknown);
}

// The pinned reader API is consumed by the next greens. This closure is type
// checked, not invoked, and opens no files.
const _: fn() = || {
    use gobby_sessions::transcripts::{
        agy::read_current_user_prompt,
        droid::{droid_transcript_confirms_turn_cancellation, droid_transcript_has_tool_id},
    };
    let mut reader = Cursor::new(b"{}\n");
    let _: bool = droid_transcript_has_tool_id(&mut reader, "fixture-tool");
    let _: bool =
        droid_transcript_confirms_turn_cancellation(&mut reader, Some("fixture-turn"), None);
    let _: Option<String> = read_current_user_prompt(&mut reader);
};

#[test]
fn droid_local_wait_and_cancel_require_matching_transcript() {
    use gobby_workflows::event::WaitKind;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let adapter = DroidAdapter::new(EpochScope::Local, &NoHelp);
    for (kind, expected) in [
        ("permission_prompt", WaitKind::Approval),
        ("ask_user_question", WaitKind::Input),
    ] {
        let native = delivery(
            "Notification",
            json!({
                "hook_event_name":"Notification", "session_id":"fixture-session",
                "notification_type":kind, "tool_use_id":"fixture-tool",
            }),
        );
        // A short, complete record without a terminal newline is valid.
        let mut reader = Cursor::new(br#"{"type":"tool_use","tool_use_id":"fixture-tool"}"#);
        let event = adapter
            .translate_event(&native, &mut checkout, Some(&mut reader))
            .unwrap()
            .expect("local notification");
        assert_eq!(event.lifecycle.wait_kind, Some(expected));
    }
    let native = delivery(
        "Notification",
        json!({
            "hook_event_name":"Notification", "session_id":"fixture-session",
            "notification_type":"idle_prompt", "reason":"cancelled",
            "turn_id":"fixture-turn",
        }),
    );
    let mut reader = Cursor::new(br#"{"type":"turn_cancelled","turn_id":"fixture-turn"}"#);
    let event = adapter
        .translate_event(&native, &mut checkout, Some(&mut reader))
        .unwrap()
        .expect("local cancellation notification");
    assert_eq!(event.event_type, HookEventType::Interrupt);
    assert_eq!(
        event.lifecycle.turn_disposition,
        TurnDisposition::UserInterrupted
    );
    assert!(backend.is_complete());
}

#[test]
fn droid_block_wins_and_does_not_rewrite() {
    use gobby_workflows::event::{HookDecision, HookResponse};
    let actual = DroidAdapter::new(EpochScope::Local, &NoHelp)
        .translate_response(
            "PreToolUse",
            HookResponse {
                decision: HookDecision::Block,
                reason: Some("Fixture policy block.".into()),
                ..HookResponse::default()
            },
        )
        .expect("short response fits");
    assert_eq!(
        Value::Object(actual),
        json!({
            "continue":true,
            "hookSpecificOutput":{
                "hookEventName":"PreToolUse", "permissionDecision":"deny",
                "permissionDecisionReason":"Fixture policy block."
            }
        })
    );
}

#[test]
fn droid_observing_response_never_blocks() {
    use gobby_workflows::event::{HookDecision, HookResponse};
    let adapter = DroidAdapter::new(EpochScope::Local, &NoHelp);
    let cases = [
        (
            "droid-r44-PostToolUse-block",
            "PostToolUse",
            json!({"continue":true,
            "hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"Fixture context."}}),
        ),
        (
            "droid-r44-SubagentStop-block",
            "SubagentStop",
            json!({"continue":true}),
        ),
        (
            "droid-ctl-Stop-block",
            "Stop",
            json!({"continue":true,"decision":"block","reason":"Fixture policy block."}),
        ),
        (
            "droid-ctl-UserPromptSubmit-block",
            "UserPromptSubmit",
            json!({"continue":true,"decision":"block","reason":"Fixture policy block.",
            "hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"Fixture context."}}),
        ),
    ];
    let mut differences = Vec::new();
    for (id, hook, expected) in cases {
        let actual = Value::Object(
            adapter
                .translate_response(
                    hook,
                    HookResponse {
                        decision: HookDecision::Block,
                        reason: Some("Fixture policy block.".into()),
                        context: Some("Fixture context.".into()),
                        ..HookResponse::default()
                    },
                )
                .expect("short response fits"),
        );
        if actual != expected {
            differences.push(format!("{id}: expected {expected}, got {actual}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

struct ExampleHelp;
impl HelpRouting for ExampleHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }
    fn rewrite_skill_expansion(&self, expansion: &SkillExpansion<'_>) -> Option<String> {
        if expansion.name == "example-router" && matches!(expansion.trailing.trim(), "" | "help") {
            assert_eq!(expansion.file_path, "example.md");
            assert_eq!(expansion.description, "Example routing");
            assert_eq!(expansion.body.trim(), "Example instructions.");
            Some("Example help.".into())
        } else {
            None
        }
    }
}

#[test]
fn droid_help_uses_generic_routing_seam() {
    const ENVELOPE: &str = "<system-notification>\n<skill filePath=\"example.md\">\n<name>example-router</name>\n<description>Example routing</description>\nExample instructions.\n</skill>\n</system-notification>";
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let adapter = DroidAdapter::new(EpochScope::Local, &ExampleHelp);
    let cases = [
        ("UserPromptSubmit", format!("{ENVELOPE}\nhelp"), true),
        ("UserPromptSubmit", ENVELOPE.into(), true),
        ("UserPromptSubmit", format!("{ENVELOPE}\nstatus"), false),
        (
            "UserPromptSubmit",
            "<system-notification>ordinary text".into(),
            false,
        ),
        ("Notification", format!("{ENVELOPE}\nhelp"), false),
    ];
    for (hook, prompt, rewritten) in cases {
        let native = delivery(
            hook,
            json!({"hook_event_name":hook,"session_id":"fixture-session","prompt":prompt}),
        );
        let event = adapter
            .translate_event(&native, &mut checkout, None::<&mut Cursor<Vec<u8>>>)
            .unwrap()
            .expect("Droid event");
        let expected = if rewritten {
            "Example help."
        } else {
            prompt.as_str()
        };
        assert_eq!(event.data["prompt"], expected);
    }
    assert!(backend.is_complete());
}

#[test]
fn droid_unqueued_overflow_returns_typed_error() {
    use gobby_ingress::adapters::{
        context_delivery::ADDITIONAL_CONTEXT_LIMIT, degradation::ContextError,
    };
    use gobby_workflows::event::HookResponse;
    let paragraph = "Example context paragraph.\n\n";
    let response = HookResponse {
        context: Some(paragraph.repeat(ADDITIONAL_CONTEXT_LIMIT / paragraph.len() + 1)),
        ..HookResponse::default()
    };
    let actual =
        DroidAdapter::new(EpochScope::Local, &NoHelp).translate_response("PostToolUse", response);
    assert!(
        matches!(actual, Err(ContextError::QueueUnavailable(_))),
        "context without a queue must not be silently shortened"
    );
}

#[test]
fn droid_without_context_channel_keeps_pending() {
    use gobby_ingress::adapters::degradation::ContextPiece;
    use gobby_workflows::event::HookResponse;

    let pending = vec![ContextPiece {
        part: "note".into(),
        body: "A pending note.".into(),
        number: 0,
        total: 0,
    }];
    let mut effects = Vec::new();
    let result = DroidAdapter::new(EpochScope::Local, &NoHelp)
        .render_with_context(
            "Notification",
            &HookResponse::default(),
            Some(pending),
            96,
            |effect| {
                effects.push(effect);
                Ok(())
            },
        )
        .expect("render notification");

    assert_eq!(Value::Object(result), json!({"continue": true}));
    assert!(effects.is_empty(), "unexpected paging effects: {effects:?}");
}

#[test]
fn droid_outcome_ignores_provider_claims() {
    let (observed, expected) = claimed_outcomes("droid", |native| {
        translate_without_transcript(EpochScope::Local, native)
    });
    assert_eq!(observed, expected);
}
