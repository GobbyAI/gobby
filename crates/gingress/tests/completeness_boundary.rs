//! A provider never supplies the tool-output completeness signal (coordinator ruling
//! 2d908f36, D106): the shared ingress boundary strips both wire keys from provider data,
//! and only an adapter's own derivation sets them. The same boundary strips the internal keys
//! that normalization computes, which Python lets a sender preset.

use std::error::Error;
use std::io::Cursor;
use std::path::Path;

use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::adapters::agy::{AgyAdapter, AgyAdmission};
use gobby_ingress::adapters::claude::ClaudeAdapter;
use gobby_ingress::adapters::codex::{
    CodexAdapter, CodexObservations, CommandExecutionResult, PendingShell,
};
use gobby_ingress::adapters::droid::DroidAdapter;
use gobby_ingress::adapters::git::GitAdapter;
use gobby_ingress::adapters::grok::GrokAdapter;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::adapters::{Adapter, shell_error};
use gobby_ingress::envelope::Envelope;
use gobby_workflows::event::HookEvent;
use gobby_workflows::normalize::ShellError;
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

struct NoHelp;

impl HelpRouting for NoHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

/// Keys that only admitted processing may set, with values a sender could gain from. The two
/// `sender_key` names exist nowhere else: both prefixes are reserved, whatever follows them.
fn internal_keys() -> Map<String, Value> {
    let Value::Object(keys) = json!({
        "canonical_git_operation_roots": ["/srv/other"],
        "canonical_read_only": true,
        "canonical_repo_mutation": true,
        "canonical_write_file_paths": ["/srv/other/b.rs"],
        "_canonical_repo_mutation_scope_unknown": true,
        "verification_execution_id": "sender-call",
        "_verification_pending": true,
        "_raw_tool_input": {"command": "sender"},
        "_original_tool_name": "delete_file",
        "original_tool_name": "Read",
        "_validated_apply_command": "sender",
        "_sender_key": true,
        "canonical_sender_key": true,
    }) else {
        unreachable!("the keys are an object")
    };
    keys
}

fn with_internal_keys(mut input: Value) -> Value {
    input.as_object_mut().unwrap().extend(internal_keys());
    input
}

fn tool_calls() -> [(&'static str, Value); 3] {
    [
        ("Bash", json!({"command": "echo ready"})),
        ("mcp__example__read", json!({"id": "1"})),
        (
            "Edit",
            json!({"file_path": "/srv/app/a.rs", "old_string": "a", "new_string": "b"}),
        ),
    ]
}

/// The shape Claude, Codex, Grok and Droid all accept.
fn flat_call(tool: &str, input: &Value) -> Value {
    json!({
        "session_id": "s1",
        "cwd": "/srv/app",
        "tool_use_id": "call_1",
        "tool_name": tool,
        "tool_input": input,
    })
}

/// Every event.data key that differs once the sender adds the internal keys to a call.
fn changed_by_sender(
    payload: impl Fn(&str, &Value) -> Value,
    event: impl Fn(Value) -> HookEvent,
) -> Vec<(&'static str, String)> {
    let mut changed = Vec::new();
    for (tool, input) in tool_calls() {
        let plain = event(payload(tool, &input)).data;
        assert!(
            plain.contains_key("canonical_tool_kind"),
            "{tool}: {plain:?}"
        );
        let preset = event(with_internal_keys(payload(tool, &input))).data;
        let mut keys: Vec<&String> = plain.keys().chain(preset.keys()).collect();
        keys.sort_unstable();
        keys.dedup();
        changed.extend(
            keys.into_iter()
                .filter(|key| plain.get(*key) != preset.get(*key))
                .map(|key| (tool, key.clone())),
        );
    }
    changed
}

fn claude_event(hook_type: &str, input: Value) -> HookEvent {
    let wire = envelope("claude", hook_type, input);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
    ClaudeAdapter::new(hook_type, EpochScope::Local, &mut checkout)
        .translate_to_hook_event(&wire.delivery(None, None, None))
        .unwrap()
        .expect("a Claude tool call becomes an event")
}

#[test]
fn envelope_delivery_strips_internal_keys() {
    let nested = json!({"canonical_read_only": true, "_raw_tool_input": "kept"});
    let mut input = with_internal_keys(json!({
        "tool_name": "Bash",
        "canonicalPath": "/srv/app",
        "tool_input": nested,
    }));
    input["source_event_id"] = json!("sender");
    let wire = envelope("claude", "pre-tool-use", input);
    // Only top-level keys are ours; nested input and similar names are the provider's data.
    assert_eq!(
        wire.delivery(None, None, None).input_data,
        json!({
            "tool_name": "Bash",
            "canonicalPath": "/srv/app",
            "tool_input": nested,
        })
    );
}

#[test]
fn claude_internal_keys_never_come_from_the_sender() {
    let changed = changed_by_sender(flat_call, |input| claude_event("pre-tool-use", input));
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn codex_internal_keys_never_come_from_the_sender() {
    let changed = changed_by_sender(flat_call, |input| {
        let wire = envelope("codex", "PreToolUse", input);
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut checkout = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        CodexAdapter::new(
            "PreToolUse",
            EpochScope::Local,
            &mut checkout,
            &NoObservations,
        )
        .translate_to_hook_event(&wire.delivery(None, None, None))
        .unwrap()
        .expect("a Codex tool call becomes an event")
    });
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn grok_internal_keys_never_come_from_the_sender() {
    let changed = changed_by_sender(flat_call, |input| {
        let wire = envelope("grok", "pre_tool_use", input);
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        GrokAdapter::new(EpochScope::Local)
            .translate_event(&wire.delivery(None, None, None), &mut reads, None)
            .unwrap()
            .expect("a Grok tool call becomes an event")
    });
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn droid_internal_keys_never_come_from_the_sender() {
    let changed = changed_by_sender(flat_call, |input| {
        let wire = envelope("droid", "PreToolUse", input);
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        DroidAdapter::new(EpochScope::Local, &NoHelp)
            .translate_event(
                &wire.delivery(None, None, None),
                &mut reads,
                None::<&mut Cursor<Vec<u8>>>,
            )
            .unwrap()
            .expect("a Droid tool call becomes an event")
    });
    assert!(changed.is_empty(), "{changed:?}");
}

type Translated = Result<Option<HookEvent>, Box<dyn Error + Send + Sync>>;

/// One shell call through a provider's own adapter.
fn shell_call(provider: &str, command: &str) -> Translated {
    let args = json!({"command": command});
    let input = match provider {
        "agy" => json!({
            "conversationId": "s1",
            "workspacePaths": ["/srv/app"],
            "toolCall": {"name": "Bash", "args": args},
        }),
        _ => flat_call("Bash", &args),
    };
    let hook_type = match provider {
        "claude" => "pre-tool-use",
        "grok" => "pre_tool_use",
        _ => "PreToolUse",
    };
    let wire = envelope(provider, hook_type, input);
    let delivery = wire.delivery(None, None, None);
    let scope = EpochScope::Local;
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(scope, "/srv/app", &local, &mut backend);
    let transcript = None::<&mut Cursor<Vec<u8>>>;
    match provider {
        "claude" => {
            ClaudeAdapter::new(hook_type, scope, &mut reads).translate_to_hook_event(&delivery)
        }
        "codex" => CodexAdapter::new(hook_type, scope, &mut reads, &NoObservations)
            .translate_to_hook_event(&delivery),
        "droid" => {
            Ok(DroidAdapter::new(scope, &NoHelp)
                .translate_event(&delivery, &mut reads, transcript)?)
        }
        "grok" => Ok(GrokAdapter::new(scope).translate_event(&delivery, &mut reads, None)?),
        _ => Ok(AgyAdapter::new(scope, AgyAdmission::default(), &NoHelp)
            .translate_event(&delivery, &mut reads, transcript)?),
    }
}

/// Only a command that never parses is final. A checkout read can succeed later.
#[cfg(unix)]
#[test]
fn every_adapter_keeps_the_type_of_a_shell_error() {
    let home = tempfile::tempdir().unwrap();
    let looping = home.path().join("looping");
    std::os::unix::fs::symlink(&looping, &looping).unwrap();
    let unreadable = format!("git -C {} merge x", looping.display());
    for provider in ["claude", "codex", "droid", "grok", "agy"] {
        assert!(shell_call(provider, "echo ready").is_ok(), "{provider}");
        for (command, never_parses) in [("cat <(( )", true), (unreadable.as_str(), false)] {
            let error = shell_call(provider, command).expect_err(provider);
            let shell = shell_error(error.as_ref()).expect(provider);
            assert_eq!(
                matches!(shell, ShellError::Parse(_)),
                never_parses,
                "{provider}: {error}"
            );
        }
    }
}

#[test]
fn agy_internal_keys_never_come_from_the_sender() {
    let payload = |tool: &str, input: &Value| {
        json!({
            "conversationId": "s1",
            "workspacePaths": ["/srv/app"],
            "toolCall": {"name": tool, "args": input},
        })
    };
    let changed = changed_by_sender(payload, |input| {
        let wire = envelope("agy", "PreToolUse", input);
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, "/srv/app", &local, &mut backend);
        AgyAdapter::new(EpochScope::Local, AgyAdmission::default(), &NoHelp)
            .translate_event(
                &wire.delivery(None, None, None),
                &mut reads,
                None::<&mut Cursor<Vec<u8>>>,
            )
            .unwrap()
            .expect("an AGY tool call becomes an event")
    });
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn a_sender_cannot_mark_a_finished_call_pending() {
    let mut input = flat_call("Bash", &json!({"command": "echo ready"}));
    input["tool_response"] = json!({"stdout": "ready", "stderr": ""});
    let event = claude_event("post-tool-use", with_internal_keys(input));
    assert_eq!(event.data.get("_verification_pending"), None);
}

#[test]
fn a_sender_cannot_replace_the_raw_tool_input() {
    let input = json!({"command": "echo ready"});
    let event = claude_event(
        "pre-tool-use",
        with_internal_keys(flat_call("Bash", &input)),
    );
    assert_eq!(event.data["_raw_tool_input"], input);
}

/// A successful hook proves only that the call arrived; a Gobby tool's payload says whether it
/// worked. The outcome reads the original tool name before the tool name.
#[test]
fn a_sender_cannot_hide_a_failed_tool_payload() {
    let mut input = flat_call("mcp__gobby__list_tools", &json!({"server_name": "example"}));
    input["tool_response"] = json!({"success": false, "error": "refused"});
    let plain = claude_event("post-tool-use", input.clone());
    assert_eq!(plain.data["tool_outcome"]["status"], "failed");
    input["original_tool_name"] = json!("Read");
    let preset = claude_event("post-tool-use", input);
    assert_eq!(preset.data["tool_outcome"], plain.data["tool_outcome"]);
}

/// The normalizer reads the original tool name while it works out the write paths, and a
/// deletion has none.
#[test]
fn a_sender_cannot_empty_an_edits_write_paths() {
    let [.., (tool, input)] = tool_calls();
    let event = claude_event("pre-tool-use", with_internal_keys(flat_call(tool, &input)));
    assert_eq!(
        event.data["canonical_write_file_paths"],
        json!(["/srv/app/a.rs"])
    );
}
