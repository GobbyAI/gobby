//! The fail-safe block in each provider's grammar. Every expected body is the Python
//! adapter's `translate_from_hook_response(HookResponse(decision="block", reason=...),
//! hook_type=...)` for the same source and hook type (`_hook_block_response`,
//! hook_responses.py:132-158), read from the adapter source cited on each row.

use serde_json::{Value, json};

use super::exception;

const ERROR: &str = "boom";
const REASON: &str = "Gobby hook evaluation failed: boom; blocking this critical hook for safety. \
                      Try again after the daemon recovers.";

/// The field each provider honours as the block, so no row passes on a pass-through.
#[derive(Clone, Copy, Debug)]
enum Blocks {
    /// Top-level `decision` equals the value.
    Decision(&'static str),
    /// `hookSpecificOutput.permissionDecision` is `deny`.
    PermissionDeny,
}

struct Row {
    source: &'static str,
    hook_type: &'static str,
    critical: bool,
    expected: Value,
    blocks: Blocks,
}

fn rows() -> Vec<Row> {
    vec![
        // claude_code.py:397: Stop is TOP_LEVEL_BLOCK (claude_contract.py:154-156).
        Row {
            source: "claude",
            hook_type: "Stop",
            critical: false,
            expected: json!({"continue": true, "decision": "block", "reason": REASON}),
            blocks: Blocks::Decision("block"),
        },
        // claude_code.py:401: PRE_TOOL_USE denies with its reason (claude_contract.py:78-80).
        Row {
            source: "claude",
            hook_type: "PreToolUse",
            critical: true,
            expected: json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "deny",
                "permissionDecisionReason": REASON}}),
            blocks: Blocks::PermissionDeny,
        },
        // codex hooks_adapter.py:648-652: Stop takes the hard-stop block.
        Row {
            source: "codex",
            hook_type: "Stop",
            critical: false,
            expected: json!({"continue": false, "decision": "block", "reason": REASON}),
            blocks: Blocks::Decision("block"),
        },
        // codex hooks_adapter.py:603-639: PreToolUse blocks with a deny and carries no
        // `continue`.
        Row {
            source: "codex",
            hook_type: "PreToolUse",
            critical: true,
            expected: json!({"decision": "block", "reason": REASON, "hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "deny",
                "permissionDecisionReason": REASON}}),
            blocks: Blocks::PermissionDeny,
        },
        // droid.py:393: Stop is TOP_LEVEL_BLOCK (droid_contract.py:71-74).
        Row {
            source: "droid",
            hook_type: "Stop",
            critical: false,
            expected: json!({"continue": true, "decision": "block", "reason": REASON}),
            blocks: Blocks::Decision("block"),
        },
        // droid.py:397: PRE_TOOL_USE denies with its reason (droid_contract.py:47-50).
        Row {
            source: "droid",
            hook_type: "PreToolUse",
            critical: true,
            expected: json!({"continue": true, "hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": "deny",
                "permissionDecisionReason": REASON}}),
            blocks: Blocks::PermissionDeny,
        },
        // grok.py:240: a stop hook blocks and keeps the agent working.
        Row {
            source: "grok",
            hook_type: "Stop",
            critical: false,
            expected: json!({"continue": true, "decision": "block", "reason": REASON}),
            blocks: Blocks::Decision("block"),
        },
        // grok.py:266-271 over acp_hook_adapter.py:285-314: a BEFORE_TOOL denial is
        // recoverable, so `continue` stays true.
        Row {
            source: "grok",
            hook_type: "PreToolUse",
            critical: true,
            expected: json!({"decision": "deny", "continue": true, "reason": REASON}),
            blocks: Blocks::Decision("deny"),
        },
        // agy.py:259: Stop blocks the stop with `decision: continue`.
        Row {
            source: "agy",
            hook_type: "Stop",
            critical: false,
            expected: json!({"decision": "continue", "reason": REASON}),
            blocks: Blocks::Decision("continue"),
        },
        // agy.py:302-309: PreToolUse denies (agy_contract.py:124-128).
        Row {
            source: "agy",
            hook_type: "PreToolUse",
            critical: true,
            expected: json!({"decision": "deny", "reason": REASON}),
            blocks: Blocks::Decision("deny"),
        },
        // git.py:90: every decision but an explicit allow refuses the update.
        Row {
            source: "git",
            hook_type: "Stop",
            critical: false,
            expected: json!({"decision": "block", "reason": REASON}),
            blocks: Blocks::Decision("block"),
        },
        Row {
            source: "git",
            hook_type: "PreToolUse",
            critical: true,
            expected: json!({"decision": "block", "reason": REASON}),
            blocks: Blocks::Decision("block"),
        },
    ]
}

/// A post-claim fail-safe failure blocks in the source's own grammar, and the provider's
/// blocking field is present (hook_responses.py:175-190 through :132-158). Every row is
/// checked before the assertion, so a failure names each row that misses.
#[test]
fn a_fail_safe_failure_blocks_in_the_providers_grammar() {
    let mut missed = Vec::new();
    for row in rows() {
        let answer = Value::Object(exception(row.source, row.hook_type, row.critical, ERROR));
        let blocking = match row.blocks {
            Blocks::Decision(value) => answer["decision"] == json!(value),
            Blocks::PermissionDeny => {
                answer["hookSpecificOutput"]["permissionDecision"] == json!("deny")
            }
        };
        if !blocking {
            missed.push(format!(
                "{} {}: no blocking field in {answer}",
                row.source, row.hook_type
            ));
        }
        if answer != row.expected {
            missed.push(format!(
                "{} {}: {answer} != {}",
                row.source, row.hook_type, row.expected
            ));
        }
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}

/// R5. Agy renders a critical PostToolUse block as `{}` (agy.py:256-257), and Python sends that
/// empty translation as is (hook_responses.py:146-158). PostToolUse observes, so it never
/// blocks (ruling 44).
#[test]
fn a_critical_agy_post_tool_use_failure_answers_its_adapters_empty_translation() {
    assert_eq!(
        Value::Object(exception("agy", "PostToolUse", true, ERROR)),
        json!({})
    );
}

/// CONTROL (born passing). A source with no adapter answers the neutral block, as Python's
/// `_hook_block_response` does with no adapter (hook_responses.py:142-143).
#[test]
fn a_fail_safe_failure_from_a_source_with_no_adapter_answers_the_neutral_block() {
    assert_eq!(
        Value::Object(exception("other", "PreToolUse", true, ERROR)),
        json!({"continue": false, "decision": "block", "reason": REASON})
    );
}
