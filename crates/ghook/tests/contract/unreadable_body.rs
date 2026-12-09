//! Pins the native denial each decision hook emits today when its body cannot be read:
//! the hook's own stdin (the daemon is never contacted), or a daemon 422 refusal.

use super::*;

const MALFORMED: &str = r#"{"session_id":"test-session","#;
const REFUSED: &str = r#"{"status":"refused","code":"hook_body_unreadable"}"#;

/// A JSON object nested 129 deep: one past serde_json's default recursion limit of 128.
fn nested_past_limit() -> String {
    format!(
        r#"{{"session_id":"test-session","nested":{}{}}}"#,
        "[".repeat(128),
        "]".repeat(128)
    )
}

/// The reason built by `DecisionHook::deny` (crates/ghook/src/decision.rs:127-130).
fn reason(detail: &str) -> String {
    format!("Gobby could not authorize the call ({detail}). The tool did not run. Retry the call.")
}

fn tool_deny(reason: &str) -> Value {
    // crates/ghook/src/decision.rs:141-143, the `(Self::Tool, _)` arm.
    serde_json::json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse", "permissionDecision": "deny",
        "permissionDecisionReason": reason
    }})
}

fn grok_deny(reason: &str) -> Value {
    // crates/ghook/src/decision.rs:136-140, the `(Self::Tool, "grok")` arm.
    serde_json::json!({"decision": "deny", "reason": reason, "hookSpecificOutput": {
        "hookEventName": "pre_tool_use", "permissionDecision": "deny",
        "permissionDecisionReason": reason
    }})
}

fn agy_deny(reason: &str) -> Value {
    // crates/ghook/src/decision.rs:135, the `(Self::Tool, "agy")` arm.
    serde_json::json!({"decision": "deny", "reason": reason})
}

fn permission_deny(reason: &str) -> Value {
    // crates/ghook/src/decision.rs:132-134, the `(Self::Permission, _)` arm.
    serde_json::json!({"hookSpecificOutput": {
        "hookEventName": "PermissionRequest",
        "decision": {"behavior": "deny", "message": reason}
    }})
}

/// `emit_action` writes the JSON and one newline and no stderr for a denial
/// (crates/ghook/src/action.rs:156; `deny` sets `stderr_message: None`, decision.rs:145-149).
fn assert_native(output: &Output, expected: &Value, label: &str) {
    assert_eq!(output.status.code(), Some(0), "{label} exit code");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{expected}\n"),
        "{label} stdout"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "",
        "{label} stderr"
    );
}

/// Row A: unreadable stdin is denied at crates/ghook/src/dispatch.rs:99-100 with the detail
/// "invalid hook input", before any request is made.
fn assert_unreadable_stdin(cli: &str, hook_type: &str, deny: fn(&str) -> Value) -> TestResult {
    let expected = deny(&reason("invalid hook input"));
    for (label, stdin) in [
        ("malformed", MALFORMED.to_owned()),
        ("nested 129 deep", nested_past_limit()),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}", listener.local_addr()?);
        let output = run_temp_ghook(cli, hook_type, &url, &stdin, &[])?;
        let label = format!("{cli} {hook_type} {label}");
        assert_native(&output, &expected, &label);
        assert_eq!(
            listener.accept().map(|_| ()).map_err(|error| error.kind()),
            Err(io::ErrorKind::WouldBlock),
            "{label} never contacted the daemon"
        );
    }
    Ok(())
}

/// Row C: a 422 is an HTTP failure (crates/ghook/src/transport.rs:398, :412-436) that is
/// neither a timeout nor a 503 retry (transport.rs:87-98), so the decision branch denies with
/// "daemon returned no usable verdict" (crates/ghook/src/dispatch.rs:281-303).
fn assert_refused_body(cli: &str, hook_type: &str, deny: fn(&str) -> Value) -> TestResult {
    let (url, daemon) = start_daemon(http_json_status(422, "Unprocessable Entity", REFUSED))?;
    let output = run_temp_ghook(cli, hook_type, &url, VALID_STDIN, &[])?;
    join_daemon(daemon)?;
    assert_native(
        &output,
        &deny(&reason("daemon returned no usable verdict")),
        &format!("{cli} {hook_type} 422"),
    );
    Ok(())
}

// Decision hooks per crates/ghook/src/decision.rs:16-26.

#[test]
fn claude_pre_tool_unreadable_stdin_is_denied_natively() -> TestResult {
    assert_unreadable_stdin("claude", "PreToolUse", tool_deny)
}

#[test]
fn codex_pre_tool_unreadable_stdin_is_denied_natively() -> TestResult {
    assert_unreadable_stdin("codex", "PreToolUse", tool_deny)
}

#[test]
fn droid_pre_tool_unreadable_stdin_is_denied_natively() -> TestResult {
    assert_unreadable_stdin("droid", "PreToolUse", tool_deny)
}

#[test]
fn grok_pre_tool_unreadable_stdin_is_denied_natively() -> TestResult {
    assert_unreadable_stdin("grok", "pre_tool_use", grok_deny)
}

#[test]
fn agy_pre_tool_unreadable_stdin_is_denied_natively() -> TestResult {
    assert_unreadable_stdin("agy", "PreToolUse", agy_deny)
}

#[test]
fn claude_permission_unreadable_stdin_is_denied_natively() -> TestResult {
    assert_unreadable_stdin("claude", "PermissionRequest", permission_deny)
}

#[test]
fn codex_permission_unreadable_stdin_is_denied_natively() -> TestResult {
    assert_unreadable_stdin("codex", "PermissionRequest", permission_deny)
}

#[test]
fn claude_pre_tool_refused_body_is_denied_natively() -> TestResult {
    assert_refused_body("claude", "PreToolUse", tool_deny)
}

#[test]
fn codex_pre_tool_refused_body_is_denied_natively() -> TestResult {
    assert_refused_body("codex", "PreToolUse", tool_deny)
}

#[test]
fn droid_pre_tool_refused_body_is_denied_natively() -> TestResult {
    assert_refused_body("droid", "PreToolUse", tool_deny)
}

#[test]
fn grok_pre_tool_refused_body_is_denied_natively() -> TestResult {
    assert_refused_body("grok", "pre_tool_use", grok_deny)
}

#[test]
fn agy_pre_tool_refused_body_is_denied_natively() -> TestResult {
    assert_refused_body("agy", "PreToolUse", agy_deny)
}

#[test]
fn claude_permission_refused_body_is_denied_natively() -> TestResult {
    assert_refused_body("claude", "PermissionRequest", permission_deny)
}

#[test]
fn codex_permission_refused_body_is_denied_natively() -> TestResult {
    assert_refused_body("codex", "PermissionRequest", permission_deny)
}
