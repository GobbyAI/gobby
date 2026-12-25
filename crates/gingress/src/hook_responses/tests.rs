//! The graceful answer in each provider's grammar. Every expected body is Python's
//! `_graceful_error_response` output for the same provider, hook type and error.

use gobby_core::telemetry::{Sample, SampleValue, Telemetry};
use serde_json::{Value, json};

use super::{exception, graceful_recorded};

const ERROR: &str = "hook-response capability below floor";
const MESSAGE: &str = "Gobby hook error (non-fatal): hook-response capability below floor. \
                       Tool execution will proceed normally.";

/// One row per provider context channel, then the source fallbacks.
fn rows() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        // claude additionalContext: the recorded below-floor row.
        (
            "claude",
            "Notification",
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "Notification", "additionalContext": MESSAGE}}),
        ),
        // claude no channel.
        (
            "claude",
            "InstructionsLoaded",
            json!({"continue": true, "systemMessage": MESSAGE}),
        ),
        // codex additionalContext, systemMessage and no channel.
        (
            "codex",
            "SessionStart",
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "SessionStart", "additionalContext": MESSAGE}}),
        ),
        (
            "codex",
            "PreToolUse",
            json!({"continue": true, "systemMessage": MESSAGE}),
        ),
        ("codex", "SubagentStop", json!({"continue": true})),
        // grok additionalContext and no channel.
        (
            "grok",
            "PreToolUse",
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "pre_tool_use", "additionalContext": MESSAGE}}),
        ),
        ("grok", "SessionStart", json!({"continue": true})),
        // droid additionalContext and no channel.
        (
            "droid",
            "PostToolUse",
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "PostToolUse", "additionalContext": MESSAGE}}),
        ),
        (
            "droid",
            "PreToolUse",
            json!({"continue": true, "systemMessage": MESSAGE}),
        ),
        // agy injectSteps and no channel.
        (
            "agy",
            "session_start",
            json!({"injectSteps": [{"ephemeralMessage": MESSAGE}]}),
        ),
        ("agy", "pre_tool_use", json!({})),
        // The unknown provider routes by its own capabilities and renders as Claude.
        (
            "unknown",
            "Notification",
            json!({"continue": true, "systemMessage": MESSAGE}),
        ),
        // A Claude alias, an empty source and a source no provider names all take Claude's.
        (
            "claude_code",
            "Notification",
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "Notification", "additionalContext": MESSAGE}}),
        ),
        (
            "",
            "Notification",
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "Notification", "additionalContext": MESSAGE}}),
        ),
        (
            "nosuch",
            "Notification",
            json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "Notification", "additionalContext": MESSAGE}}),
        ),
    ]
}

#[test]
fn graceful_renders_each_provider_channel_as_python_does() {
    for (source, hook_type, expected) in rows() {
        let telemetry = Telemetry::new();
        let rendered = graceful_recorded(&telemetry, source, hook_type, ERROR);
        assert_eq!(Value::Object(rendered), expected, "{source:?} {hook_type}");
    }
}

/// hook_responses.py:47-53: one graceful_error degradation per answer, labelled with the
/// provider as sent (Claude for an empty source) and with the hook type only when the routed
/// provider declares it (lead 45c733fe), else "unknown".
#[test]
fn graceful_records_one_graceful_error_degradation() {
    let rows = [
        ("droid", "PreToolUse", "droid", "PreToolUse"),
        ("", "PreToolUse", "claude", "PreToolUse"),
        ("nosuch", "PreToolUse", "nosuch", "PreToolUse"),
        ("droid", "no-such-hook", "droid", "unknown"),
        ("nosuch", "no-such-hook", "nosuch", "unknown"),
    ];
    for (source, hook_type, provider, label) in rows {
        let telemetry = Telemetry::new();
        graceful_recorded(&telemetry, source, hook_type, ERROR);
        assert_eq!(
            telemetry.snapshot(),
            vec![Sample {
                name: "adapter_degradations_total",
                labels: vec![
                    ("destination_channel", "provider_capability".into()),
                    ("hook_type", label.into()),
                    ("kind", "graceful_error".into()),
                    ("provider", provider.into()),
                    ("response_field", "context".into()),
                ],
                value: SampleValue::Counter(1),
            }],
            "{source:?} {hook_type}"
        );
    }
}

/// A non-fail-safe failure degrades in the provider's grammar; a fail-safe one blocks in the
/// provider's grammar too, through its adapter (hook_responses.py:132-158, :178-192).
#[test]
fn exception_degrades_in_the_provider_grammar_and_blocks_fail_safe_hooks() {
    let message = "Gobby hook error (non-fatal): boom. Tool execution will proceed normally.";
    assert_eq!(
        Value::Object(exception("droid", "PostToolUse", false, "boom")),
        json!({"continue": true, "hookSpecificOutput": {
            "hookEventName": "PostToolUse", "additionalContext": message}})
    );
    assert_eq!(
        Value::Object(exception("claude", "Stop", false, "boom")),
        json!({"continue": true, "decision": "block", "reason":
            "Gobby hook evaluation failed: boom; blocking this critical hook for safety. \
             Try again after the daemon recovers."})
    );
}
