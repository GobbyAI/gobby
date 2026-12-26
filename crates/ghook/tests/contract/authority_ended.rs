//! A 503 retry whose kind says the write authority ended mid-hook: a live tool
//! decision is denied in every seat, the git guard refuses, and any other hook
//! continues with its inbox file kept for replay under the new authority.

use super::*;

const AUTHORITY_ENDED: &str = r#"{"status":"retry","retry_kind":"authority_ended"}"#;

fn run_authority_ended(
    cli: &str,
    hook_type: &str,
    extra_env: &[(&str, &str)],
) -> Result<(Output, tempfile::TempDir), Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let (url, daemon) = start_daemon(http_json_status(
        503,
        "Service Unavailable",
        AUTHORITY_ENDED,
    ))?;
    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some(cli),
        Some(hook_type),
        &url,
        VALID_STDIN,
        extra_env,
    )?;
    let request = join_daemon(daemon)?;
    assert!(
        request.starts_with("POST "),
        "{cli} {hook_type} reached the daemon"
    );
    Ok((output, gobby_home))
}

fn assert_tool_denied(spawned: bool) -> TestResult {
    let env: &[(&str, &str)] = if spawned {
        &[("GOBBY_IS_SPAWNED_AGENT", "1")]
    } else {
        &[]
    };
    let (output, gobby_home) = run_authority_ended("codex", "PreToolUse", env)?;
    assert_eq!(output.status.code(), Some(0));
    let response: Value = serde_json::from_slice(&output.stdout)?;
    let verdict = &response["hookSpecificOutput"];
    assert_eq!(verdict["permissionDecision"], "deny", "spawned={spawned}");
    assert!(
        verdict["permissionDecisionReason"]
            .as_str()
            .is_some_and(|reason| reason.contains("tool did not run")),
        "spawned={spawned}"
    );
    assert!(inbox_envelopes(gobby_home.path())?.is_empty());
    Ok(())
}

#[test]
fn authority_ended_denies_a_live_tool_decision_in_a_spawned_seat() -> TestResult {
    assert_tool_denied(true)
}

#[test]
fn authority_ended_denies_a_live_tool_decision_in_an_unspawned_seat() -> TestResult {
    assert_tool_denied(false)
}

/// Each provider's own denial shape; whether that provider's CLI obeys it is not shown here.
fn assert_provider_denied(cli: &str) -> TestResult {
    let (_, hook) = live_decisions::PROVIDER_TOOL_HOOKS
        .into_iter()
        .find(|(name, _)| *name == cli)
        .ok_or("a provider with a tool hook")?;
    let (output, gobby_home) = run_authority_ended(cli, hook, &[])?;
    live_decisions::assert_native_denial(&output, cli)?;
    let body: Value = serde_json::from_slice(&output.stdout)?;
    let reason = match cli {
        "agy" => &body["reason"],
        _ => &body["hookSpecificOutput"]["permissionDecisionReason"],
    };
    let expected = match cli {
        "agy" => serde_json::json!({"decision": "deny", "reason": reason}),
        "grok" => serde_json::json!({"decision": "deny", "reason": reason, "hookSpecificOutput": {
            "hookEventName": "pre_tool_use",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason
        }}),
        _ => serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason
        }}),
    };
    assert_eq!(body, expected, "{cli}");
    assert!(
        reason
            .as_str()
            .is_some_and(|reason| reason.contains("tool did not run")),
        "{cli}"
    );
    assert!(inbox_envelopes(gobby_home.path())?.is_empty(), "{cli}");
    Ok(())
}

#[test]
fn authority_ended_denies_a_claude_tool_decision() -> TestResult {
    assert_provider_denied("claude")
}

#[test]
fn authority_ended_denies_an_agy_tool_decision() -> TestResult {
    assert_provider_denied("agy")
}

#[test]
fn authority_ended_denies_a_grok_tool_decision() -> TestResult {
    assert_provider_denied("grok")
}

#[test]
fn authority_ended_denies_a_droid_tool_decision() -> TestResult {
    assert_provider_denied("droid")
}

#[test]
fn authority_ended_refuses_the_git_guard() -> TestResult {
    let (output, gobby_home) = run_authority_ended("git", "PreToolUse", &[])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(inbox_envelopes(gobby_home.path())?.is_empty());
    Ok(())
}

#[test]
fn authority_ended_continues_another_hook_and_keeps_its_file() -> TestResult {
    let (output, gobby_home) = run_authority_ended("claude", "session-end", &[])?;
    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
    assert!(read_failure_artifacts(gobby_home.path())?.is_empty());
    Ok(())
}
