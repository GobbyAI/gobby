#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::hook_ledger::EpochScope;
#[cfg(unix)]
use gobby_ingress::adapters::grok::names_overflow;
use gobby_ingress::adapters::grok::{GrokAdapter, GrokSpillReader};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};
use serde_json::{Value, json};

use super::support::{claimed_outcomes, event_expect_json, response_from_row, rows};

fn delivery(hook_type: &str, input_data: Value) -> AdapterDelivery<'_> {
    AdapterDelivery {
        source: "grok",
        hook_type,
        key: None,
        platform_session_id: None,
        enqueued_at: None,
        input_data,
    }
}

fn translate(
    origin: EpochScope,
    native: &AdapterDelivery<'_>,
    spill: Option<&GrokSpillReader>,
) -> Option<HookEvent> {
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut reads = CheckoutReads::new(origin, "", &local, &mut backend);
    let event = GrokAdapter::new(origin)
        .translate_event(native, &mut reads, spill)
        .unwrap();
    assert!(backend.is_complete());
    event
}

#[test]
fn grok_cases_replay_equal() {
    let adapter = GrokAdapter::new(EpochScope::Local);
    let mut differences = Vec::new();
    for row in rows("grok.json") {
        let hook_type = row.hook_type.as_deref().expect("recorded Grok hook type");
        let (actual, expected) = match row.kind.as_str() {
            "inbound" => {
                let native = delivery(hook_type, row.payload.expect("recorded Grok payload"));
                let event = translate(EpochScope::Local, &native, None);
                (
                    event.as_ref().map(event_expect_json),
                    Some(json!({"event": row.expect["event"]})),
                )
            }
            "outbound" => (
                Some(Value::Object(
                    adapter
                        .translate_response(hook_type, response_from_row(&row.raw))
                        .expect("recorded response fits"),
                )),
                Some(row.expect["output"].clone()),
            ),
            kind => panic!("{}: unexpected Grok corpus kind {kind}", row.id),
        };
        if actual != expected {
            differences.push(format!("{}: expected {expected:?}, got {actual:?}", row.id));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));

    let mut replay = delivery(
        "",
        json!({
            "hookEventName": "unknown_fixture_hook",
            "sessionId": "fixture-session",
            "timestamp": "2026-12-05T10:00:00Z"
        }),
    );
    replay.enqueued_at = Some("2026-12-05T09:00:00Z".into());
    let event = translate(EpochScope::Local, &replay, None)
        .expect("unknown observing event is delivered as a notification");
    assert_eq!(event.event_type, HookEventType::Notification);
    assert_eq!(event.metadata["_native_hook_type"], "unknown_fixture_hook");
    assert_eq!(event.timestamp.unix_timestamp(), 1_796_461_200);
}

fn remote_origin() -> EpochScope {
    EpochScope::admit(
        Some("0f1e2d3c-4b5a-4968-8776-655443322110"),
        Some("0f1e2d3c-4b5a-4968-8776-655443322110"),
        Ok("7a1e2b3c-4d5e-4f60-8172-839405162738"),
    )
    .expect("fixture remote origin")
}

#[test]
fn site_row_20_grok_node_skips_spill() {
    let row = rows("node_origin.json")
        .into_iter()
        .find(|row| row.id == "grok-node-spill-pointer")
        .expect("recorded Grok Site row 20");
    let origin = remote_origin();
    assert!(matches!(origin, EpochScope::Remote(_)));
    let mut payload = row.payload.expect("recorded Grok spill payload");
    payload["origin"] = json!("local");
    let event = translate(
        origin,
        &delivery(row.hook_type.as_deref().unwrap(), payload),
        None,
    )
    .expect("node spill emits the original truncated output");
    let projected = event_expect_json(&event);
    assert_eq!(
        projected["event"]["data"]["tool_output"],
        row.expect["event"]["data"]["tool_output"]
    );
    assert_eq!(projected["event"]["event_type"], "after_tool");
    assert_eq!(projected["event"]["wait_token"], "call_7");
}

#[cfg(unix)]
struct SpillFixture(PathBuf);

#[cfg(unix)]
impl SpillFixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "gingress-grok-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => {
                    let path = path.canonicalize().unwrap();
                    builder
                        .recursive(true)
                        .create(path.join("project/session/mcp"))
                        .unwrap();
                    return Self(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create isolated spill fixture: {error}"),
            }
        }
    }

    fn reader(&self) -> GrokSpillReader {
        GrokSpillReader::new(&self.0, "session").unwrap()
    }

    fn spill_path(&self) -> PathBuf {
        self.0.join("project/session/mcp/call_7.json")
    }
}

#[cfg(unix)]
impl Drop for SpillFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn spill_input(path: &str) -> (String, Value) {
    let notice = format!(
        "partial\n\n[MCP output truncated: 10 of 20 bytes shown. Full output written to: {path}. The full output is valid JSON]"
    );
    let input = json!({
        "toolName": "mcp__example__read",
        "toolUseId": "call_7",
        "toolResult": {"type": "MCP", "output": {"OkayOutput": notice}}
    });
    (notice, input)
}

#[cfg(unix)]
const SPILL_WAIVER: &str = "hooks.execute.grok-trusted-spill-hydration";

/// D48 form: the lane's copy of the waiver entries its cases cite. The entries move to
/// docs/contracts/parity-waivers.json in the activation commit of their surface (D84).
#[cfg(unix)]
fn assert_waived(id: &str) {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/hook_adapt_2/waivers.json"))
            .expect("waivers");
    let cited = fixture["waivers"]
        .as_array()
        .expect("waiver entries")
        .iter()
        .any(|entry| entry["id"] == id);
    assert!(cited, "no lane waiver {id}");
}

#[cfg(unix)]
#[test]
fn grok_local_matching_spill_replaces_mcp_output() {
    // Native hydration is stricter than Python's open of any named path; the divergence
    // is the lane's D48 waiver.
    assert_waived(SPILL_WAIVER);
    let fixture = SpillFixture::new();
    let path = fixture.spill_path();
    let full = r#"{"complete":true}"#;
    fs::write(&path, full).unwrap();
    let reader = fixture.reader();
    let (notice, input) = spill_input(path.to_str().unwrap());
    let native = delivery("post_tool_use", input);
    let actual = translate(EpochScope::Local, &native, Some(&reader))
        .expect("local trusted spill emits the full output");
    // Shared MCP normalization parses the hydrated object text, as Python does.
    assert_eq!(actual.data["tool_output"], json!({"complete": true}));
    assert_eq!(actual.data["tool_output_completeness"], "complete");

    for (origin, binding) in [(EpochScope::Local, None), (remote_origin(), Some(&reader))] {
        let event = translate(origin, &native, binding).expect("no admitted local read");
        assert_eq!(event.data["tool_output"], notice);
    }
    fs::remove_file(&path).unwrap();
    let missing = translate(EpochScope::Local, &native, Some(&reader))
        .expect("unreadable spill keeps the truncated output");
    assert_eq!(missing.data["tool_output"], notice);
}

#[cfg(unix)]
#[test]
fn grok_spill_refuses_wrong_parent_or_name() {
    let fixture = SpillFixture::new();
    let reader = fixture.reader();
    for path in [
        fixture.0.join("project/session/other/call_7.json"),
        fixture.0.join("project/session/mcp/another_call.json"),
    ] {
        // The file is there, so only the refusal keeps the truncated text.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{}").unwrap();
        let (notice, input) = spill_input(path.to_str().unwrap());
        let event = translate(
            EpochScope::Local,
            &delivery("post_tool_use", input),
            Some(&reader),
        )
        .expect("unadmitted notice retains its truncated text");
        assert_eq!(event.data["tool_output"], notice);
    }
    let (notice, input) = spill_input(r"C:\fixture\session\mcp\call_7.json");
    let event = translate(
        EpochScope::Local,
        &delivery("post_tool_use", input),
        Some(&reader),
    )
    .expect("drive-native notice retains its truncated text");
    assert_eq!(event.data["tool_output"], notice);
}

#[cfg(unix)]
#[test]
fn only_a_post_tool_notice_names_an_overflow() {
    let (_, input) = spill_input("/fixture/project/session/mcp/call_7.json");
    let mut canonical = input.clone();
    canonical["tool_output"] = canonical["toolResult"].take();
    let mut whole = input.clone();
    whole["toolResult"]["output"]["OkayOutput"] = json!("{}");
    for (hook_type, input, expected) in [
        ("post_tool_use", &input, true),
        ("PostToolUse", &input, true),
        ("post_tool_use_failure", &input, true),
        ("post_tool_use", &canonical, true),
        ("pre_tool_use", &input, false),
        ("post_tool_use", &whole, false),
    ] {
        assert_eq!(
            names_overflow(hook_type, input),
            expected,
            "{hook_type}: {input}"
        );
    }
}

#[cfg(unix)]
#[test]
fn grok_spill_requires_complete_valid_bounded_json() {
    const CAP: usize = 16 * 1024 * 1024;
    let fixture = SpillFixture::new();
    let path = fixture.spill_path();
    let (notice, input) = spill_input(path.to_str().unwrap());
    let native = delivery("post_tool_use", input);
    let reader = fixture.reader();
    let mut valid = vec![b' '; CAP];
    valid[..2].copy_from_slice(b"{}");
    fs::write(&path, &valid).unwrap();
    let event = translate(EpochScope::Local, &native, Some(&reader))
        .expect("cap-inclusive valid JSON is hydrated");
    assert_eq!(event.data["tool_output"], json!({}));
    assert_eq!(event.data["tool_output_completeness"], "complete");
    valid.push(b' ');
    for bytes in [valid.as_slice(), b"not JSON", &[0xff]] {
        fs::write(&path, bytes).unwrap();
        let event = translate(EpochScope::Local, &native, Some(&reader))
            .expect("unreadable or invalid spill retains the original output");
        assert_eq!(event.data["tool_output"], notice);
    }
}

#[cfg(unix)]
#[test]
fn grok_spill_hydrates_a_complete_scalar_document() {
    let fixture = SpillFixture::new();
    let path = fixture.spill_path();
    let (notice, input) = spill_input(path.to_str().unwrap());
    let native = delivery("post_tool_use", input.clone());
    let reader = fixture.reader();
    // A whole scalar spill normalizes exactly as the same text delivered inline.
    for scalar in ["123", "-4.5e3", "\"text\"", "true", "false", "null", " 7\n"] {
        fs::write(&path, scalar).unwrap();
        let mut inline = input.clone();
        inline["toolResult"]["output"]["OkayOutput"] = json!(scalar);
        let expected = translate(EpochScope::Local, &delivery("post_tool_use", inline), None)
            .expect("inline scalar output");
        let event = translate(EpochScope::Local, &native, Some(&reader))
            .expect("complete scalar spill is hydrated");
        assert_eq!(
            event.data["tool_output"], expected.data["tool_output"],
            "{scalar:?}"
        );
        assert_eq!(
            event.data["tool_output_completeness"], "complete",
            "{scalar:?}"
        );
        assert_eq!(event.data.get("tool_output_reference"), None, "{scalar:?}");
    }
    // An incomplete or invalid scalar keeps the truncated text, marked incomplete.
    for refused in ["tru", "\"open", "1 2", "12abc", " \n"] {
        fs::write(&path, refused).unwrap();
        let event = translate(EpochScope::Local, &native, Some(&reader))
            .expect("invalid scalar spill retains the original output");
        assert_eq!(event.data["tool_output"], notice, "{refused:?}");
        assert_eq!(
            event.data["tool_output_completeness"], "incomplete",
            "{refused:?}"
        );
    }
}

#[test]
fn grok_pre_tool_denial_beats_allow_and_rewrite() {
    let response = HookResponse {
        decision: HookDecision::Block,
        reason: Some("Fixture policy refused this tool.".into()),
        permission_decision: Some(PermissionDecision::Allow),
        auto_approve: true,
        modified_input: Some(serde_json::Map::from_iter([(
            "argument".into(),
            json!("replacement"),
        )])),
        context: Some("Denied-call context is suppressed.".into()),
        ..HookResponse::default()
    };
    let actual = GrokAdapter::new(EpochScope::Local)
        .translate_response("pre_tool_use", response)
        .expect("short response fits");
    assert_eq!(
        Value::Object(actual),
        json!({
            "decision": "deny",
            "continue": true,
            "reason": "Fixture policy refused this tool.",
            "hookSpecificOutput": {"hookEventName": "pre_tool_use", "permissionDecision": "deny"}
        })
    );
}

#[test]
fn grok_observing_response_never_blocks() {
    let adapter = GrokAdapter::new(EpochScope::Local);
    let recorded = rows("grok.json");
    let mut cases = Vec::new();
    for row in &recorded {
        if row.kind != "outbound" {
            continue;
        }
        let hook = row.hook_type.as_deref().unwrap();
        if matches!(
            hook,
            "pre_tool_use" | "stop" | "subagent_stop" | "user_prompt_submit"
        ) {
            continue;
        }
        cases.push((row.id.as_str(), hook, row.expect["output"].clone()));
    }
    cases.extend([
        ("grok-r44-subagent_stop-block", "subagent_stop", json!({
            "continue": true,
            "hookSpecificOutput": {"hookEventName": "SubagentStop", "additionalContext": "Fixture context."}
        })),
        ("grok-ctl-stop-block", "stop", json!({
            "continue": true, "decision": "block", "reason": "Fixture policy block.",
            "hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": "Fixture context."}
        })),
        ("grok-ctl-user_prompt_submit-block", "user_prompt_submit", json!({
            "decision": "block", "reason": "Fixture policy block."
        })),
    ]);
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

#[test]
fn grok_unqueued_overflow_returns_typed_error() {
    use gobby_ingress::adapters::{
        context_delivery::ADDITIONAL_CONTEXT_LIMIT, degradation::ContextError,
    };
    let paragraph = "Example context paragraph.\n\n";
    let response = HookResponse {
        context: Some(paragraph.repeat(ADDITIONAL_CONTEXT_LIMIT / paragraph.len() + 1)),
        ..HookResponse::default()
    };
    let actual = GrokAdapter::new(EpochScope::Local).translate_response("stop", response);
    assert!(
        matches!(actual, Err(ContextError::QueueUnavailable(_))),
        "context without a queue must not be silently shortened"
    );
}

#[test]
fn grok_refusal_without_context_channel_keeps_pending() {
    use gobby_ingress::adapters::degradation::ContextPiece;

    let responses = [
        HookResponse {
            decision: HookDecision::Block,
            reason: Some("Fixture policy refused this tool.".into()),
            ..HookResponse::default()
        },
        HookResponse {
            permission_decision: Some(PermissionDecision::Deny),
            ..HookResponse::default()
        },
    ];
    let adapter = GrokAdapter::new(EpochScope::Local);
    let effects = responses.map(|response| {
        let pending = vec![ContextPiece {
            part: "note".into(),
            body: "A pending note.".into(),
            number: 0,
            total: 0,
        }];
        let mut effects = Vec::new();
        let result = adapter
            .render_with_context("pre_tool_use", &response, Some(pending), 96, |effect| {
                effects.push(effect);
                Ok(())
            })
            .expect("render pre-tool refusal");
        assert_eq!(result.get("decision"), Some(&json!("deny")));
        assert!(
            result
                .get("hookSpecificOutput")
                .and_then(|output| output.get("additionalContext"))
                .is_none()
        );
        effects
    });

    assert!(
        effects.iter().all(Vec::is_empty),
        "unexpected paging effects for block and permission deny: {effects:?}"
    );
}

#[test]
fn grok_outcome_ignores_provider_claims() {
    let (observed, expected) =
        claimed_outcomes("grok", |native| translate(EpochScope::Local, native, None));
    assert_eq!(observed, expected);
}
