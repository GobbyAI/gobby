//! A provider never supplies the tool-output completeness signal (coordinator ruling
//! 2d908f36, D106): the shared ingress boundary strips both wire keys from provider data,
//! and only an adapter's own derivation sets them.

use std::path::Path;

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::Adapter;
use gobby_ingress::adapters::claude::ClaudeAdapter;
use gobby_ingress::adapters::codex::{
    CodexAdapter, CodexObservations, CommandExecutionResult, PendingShell,
};
use gobby_ingress::adapters::git::GitAdapter;
use gobby_ingress::adapters::grok::GrokAdapter;
use gobby_ingress::envelope::Envelope;
use gobby_workflows::event::HookEvent;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};

const COMPLETENESS: &str = "tool_output_completeness";
const REFERENCE: &str = "tool_output_reference";

/// A recorded inbound payload from the shared adapter corpus, plus provider-supplied
/// completeness keys.
fn recorded_with_provider_keys(file: &str, id: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/adapters/cases")
        .join(file);
    let corpus: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut payload = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("recorded case {id}"))["payload"]
        .clone();
    let object = payload.as_object_mut().unwrap();
    object.insert(COMPLETENESS.into(), json!("complete"));
    object.insert(REFERENCE.into(), json!("/provider/said.json"));
    payload
}

fn envelope(source: &str, hook_type: &str, input_data: Value) -> Envelope {
    Envelope {
        source: source.into(),
        hook_type: hook_type.into(),
        input_data,
        critical: false,
        enqueued_at: None,
        response_capability: Value::Null,
    }
}

fn assert_no_provider_keys(event: &HookEvent) {
    assert!(!event.data.contains_key(COMPLETENESS), "{:?}", event.data);
    assert!(!event.data.contains_key(REFERENCE), "{:?}", event.data);
}

struct NoObservations;

impl CodexObservations for NoObservations {
    fn observed_reasoning_effort(&self, _data: &Map<String, Value>) -> Option<String> {
        None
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

#[test]
fn envelope_delivery_strips_provider_completeness() {
    let input = json!({
        "tool_name": "mcp__example__read",
        COMPLETENESS: "complete",
        REFERENCE: "/provider/said.json",
        "tool_output": {"nested": {COMPLETENESS: "kept"}},
    });
    let wire = envelope("grok", "post_tool_use", input);
    for header in [None, Some("header-id")] {
        let delivery = wire.delivery(header, None, None);
        let data = delivery.input_data.as_object().unwrap();
        assert!(!data.contains_key(COMPLETENESS), "{header:?}");
        assert!(!data.contains_key(REFERENCE), "{header:?}");
        assert_eq!(data["tool_name"], "mcp__example__read");
        // Only the top-level wire keys are the signal; nested provider output is data.
        assert_eq!(
            data["tool_output"],
            json!({"nested": {COMPLETENESS: "kept"}})
        );
    }
    let list = envelope("grok", "post_tool_use", json!([COMPLETENESS]));
    assert_eq!(
        list.delivery(None, None, None).input_data,
        json!([COMPLETENESS])
    );
}

#[test]
fn claude_event_drops_provider_completeness() {
    let input = recorded_with_provider_keys("claude.json", "claude-in-post-tool-use");
    let wire = envelope("claude", "post-tool-use", input);
    let delivery = wire.delivery(None, None, None);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
    let event = ClaudeAdapter::new("post-tool-use", EpochScope::Local, &mut checkout)
        .translate_to_hook_event(&delivery)
        .unwrap()
        .expect("recorded Claude PostToolUse becomes an event");
    assert_no_provider_keys(&event);
}

#[test]
fn codex_event_drops_provider_completeness() {
    let input = recorded_with_provider_keys("codex.json", "codex-in-PostToolUse");
    let wire = envelope("codex", "PostToolUse", input);
    let delivery = wire.delivery(None, None, None);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
    let event = CodexAdapter::new(
        "PostToolUse",
        EpochScope::Local,
        &mut checkout,
        &NoObservations,
    )
    .translate_to_hook_event(&delivery)
    .unwrap()
    .expect("recorded Codex PostToolUse becomes an event");
    assert_no_provider_keys(&event);
}

#[test]
fn git_event_drops_provider_completeness() {
    let input = json!({
        "session_id": "s1",
        "cwd": "/srv/app",
        "staged_paths": ["a.rs"],
        COMPLETENESS: "complete",
        REFERENCE: "/provider/said.json",
    });
    let wire = envelope("git", "PreToolUse", input);
    let event = GitAdapter
        .translate_to_hook_event(&wire.delivery(None, None, None))
        .unwrap()
        .expect("Git guard input becomes an event");
    assert_no_provider_keys(&event);
}

fn grok_event(input: Value) -> HookEvent {
    let wire = envelope("grok", "post_tool_use", input);
    let delivery = wire.delivery(None, None, None);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::new([]);
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    GrokAdapter::new(EpochScope::Local)
        .translate_event(&delivery, &mut reads, None)
        .unwrap()
        .expect("Grok PostToolUse becomes an event")
}

#[test]
fn grok_event_drops_provider_completeness_without_notice() {
    let event = grok_event(recorded_with_provider_keys(
        "grok.json",
        "grok-in-post_tool_use",
    ));
    assert_no_provider_keys(&event);
}

#[test]
fn grok_notice_reference_is_the_adapters_not_the_providers() {
    let notice = "partial\n\n[MCP output truncated: 10 of 20 bytes shown. Full output written \
                  to: /s/mcp/call_7.json. The full output is valid JSON]";
    let event = grok_event(json!({
        "toolName": "mcp__example__read",
        "toolUseId": "call_7",
        "toolResult": {"type": "MCP", "output": {"OkayOutput": notice}},
        COMPLETENESS: "complete",
        REFERENCE: "/provider/said.json",
    }));
    assert_eq!(event.data["tool_output"], notice);
    assert_eq!(event.data[COMPLETENESS], "incomplete");
    assert_eq!(event.data[REFERENCE], "/s/mcp/call_7.json");
}
