//! A stalled daemon cannot veto the end of a turn.

use super::*;

const ADAPTER_TIMEOUT: &str = r#"{"status":"retry","retry_kind":"adapter_timeout"}"#;
const SPAWNED: &[(&str, &str)] = &[("GOBBY_IS_SPAWNED_AGENT", "1")];

/// Runs one hook against a stub daemon answering 503 with `body`.
fn run_stop(
    gobby_home: &Path,
    cli: &str,
    hook_type: &str,
    body: &str,
    env: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let (daemon_url, daemon) = start_daemon(http_json_status(503, "Service Unavailable", body))?;
    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home,
        Some(cli),
        Some(hook_type),
        &daemon_url,
        VALID_STDIN,
        env,
    )?;
    let _request = join_daemon(daemon)?;
    Ok(output)
}

fn assert_stop_continues_and_keeps_envelope(cli: &str, hook_type: &str) -> TestResult {
    for env in [&[][..], SPAWNED] {
        let context = format!("{cli} {hook_type} spawned={}", !env.is_empty());
        let gobby_home = tempfile::tempdir()?;
        let output = run_stop(gobby_home.path(), cli, hook_type, ADAPTER_TIMEOUT, env)?;
        assert_eq!(output.status.code(), Some(0), "{context}");
        let expected = if cli == "agy" {
            serde_json::json!({})
        } else {
            serde_json::json!({"continue": true})
        };
        let stdout: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(stdout, expected, "{context}");
        assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1, "{context}");
        assert_eq!(
            read_failure_artifacts(gobby_home.path())?.len(),
            1,
            "{context}"
        );
    }
    Ok(())
}

fn assert_continues(output: &Output, context: &str) -> TestResult {
    assert_eq!(output.status.code(), Some(0), "{context}");
    assert_json_stdout(output, serde_json::json!({"continue": true}))
}

#[test]
fn claude_stop_adapter_timeout_continues() -> TestResult {
    assert_stop_continues_and_keeps_envelope("claude", "stop")
}

#[test]
fn codex_stop_adapter_timeout_continues() -> TestResult {
    assert_stop_continues_and_keeps_envelope("codex", "Stop")
}

#[test]
fn droid_stop_adapter_timeout_continues() -> TestResult {
    assert_stop_continues_and_keeps_envelope("droid", "Stop")
}

#[test]
fn grok_stop_adapter_timeout_continues() -> TestResult {
    assert_stop_continues_and_keeps_envelope("grok", "stop")
}

#[test]
fn agy_stop_adapter_timeout_continues() -> TestResult {
    assert_stop_continues_and_keeps_envelope("agy", "Stop")?;
    assert_stop_continues_and_keeps_envelope("agy", "PostInvocation")
}

/// A direct POST preserves turn completion even when the inbox is unavailable.
#[test]
fn fallback_stop_adapter_timeout_continues() -> TestResult {
    let gobby_home = tempfile::tempdir()?;
    let hooks_dir = gobby_home.path().join("hooks");
    fs::create_dir_all(&hooks_dir)?;
    fs::write(hooks_dir.join("inbox"), b"not a directory")?;
    let output = run_stop(gobby_home.path(), "claude", "stop", ADAPTER_TIMEOUT, &[])?;
    assert_continues(&output, "fallback claude stop")?;
    assert!(hooks_dir.join("inbox").is_file());
    Ok(())
}

/// Born passing: plain backpressure is not a timeout, so the stop continues.
#[test]
fn claude_stop_plain_backpressure_continues() -> TestResult {
    let gobby_home = tempfile::tempdir()?;
    let output = run_stop(
        gobby_home.path(),
        "claude",
        "stop",
        r#"{"status":"retry"}"#,
        &[],
    )?;
    assert_continues(&output, "claude stop backpressure")
}

/// Child completion also continues on a timeout.
#[test]
fn claude_subagent_stop_adapter_timeout_continues() -> TestResult {
    let gobby_home = tempfile::tempdir()?;
    let output = run_stop(
        gobby_home.path(),
        "claude",
        "subagent-stop",
        ADAPTER_TIMEOUT,
        &[],
    )?;
    assert_continues(&output, "claude subagent-stop")
}

/// Born passing: a door draining for a planned stop or restart is the daemon going down.
#[test]
fn stop_adapter_timeout_during_planned_shutdown_continues() -> TestResult {
    let gobby_home = tempfile::tempdir()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
    fs::write(
        gobby_home.path().join("shutdown_intent_active.json"),
        format!(r#"{{"intent":"restart","timestamp":{now}}}"#),
    )?;
    let output = run_stop(gobby_home.path(), "claude", "stop", ADAPTER_TIMEOUT, &[])?;
    assert_continues(&output, "claude stop planned shutdown")
}
