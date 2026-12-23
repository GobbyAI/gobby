//! A Stop hook the daemon answers with `adapter_timeout` blocks the stop, except when the
//! daemon is down or going down. The door already treats Stop as fail-safe on an adapter
//! failure; these rows hold the hook client to the same rule on an adapter timeout.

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

/// The stdout block a host that reads Stop JSON receives; the decision is checked first.
fn assert_stdout_block(output: &Output, context: &str) -> TestResult {
    let stdout: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(stdout["decision"], "block", "{context} stdout: {stdout}");
    assert_eq!(stdout["continue"], true, "{context}");
    assert!(
        stdout["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("timed out")),
        "{context} reason: {}",
        stdout["reason"]
    );
    assert_eq!(output.status.code(), Some(0), "{context}");
    Ok(())
}

fn assert_stdout_block_kept(cli: &str, hook_type: &str, env: &[(&str, &str)]) -> TestResult {
    let context = format!("{cli} {hook_type} spawned={}", !env.is_empty());
    let gobby_home = tempfile::tempdir()?;
    let output = run_stop(gobby_home.path(), cli, hook_type, ADAPTER_TIMEOUT, env)?;
    assert_stdout_block(&output, &context)?;
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1, "{context}");
    assert_eq!(
        read_failure_artifacts(gobby_home.path())?.len(),
        1,
        "{context}"
    );
    Ok(())
}

fn assert_continues(output: &Output, context: &str) -> TestResult {
    assert_eq!(output.status.code(), Some(0), "{context}");
    assert_json_stdout(output, serde_json::json!({"continue": true}))
}

#[test]
fn claude_stop_adapter_timeout_blocks_the_stop() -> TestResult {
    assert_stdout_block_kept("claude", "stop", &[])
}

#[test]
fn codex_stop_adapter_timeout_blocks_the_stop() -> TestResult {
    let gobby_home = tempfile::tempdir()?;
    let output = run_stop(gobby_home.path(), "codex", "Stop", ADAPTER_TIMEOUT, &[])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr)?.contains("timed out"));
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
    assert_eq!(read_failure_artifacts(gobby_home.path())?.len(), 1);
    Ok(())
}

#[test]
fn droid_stop_adapter_timeout_blocks_the_stop() -> TestResult {
    assert_stdout_block_kept("droid", "Stop", &[])
}

#[test]
fn grok_stop_adapter_timeout_blocks_the_stop() -> TestResult {
    assert_stdout_block_kept("grok", "stop", &[])
}

#[test]
fn spawned_claude_stop_adapter_timeout_blocks_the_stop() -> TestResult {
    assert_stdout_block_kept("claude", "stop", SPAWNED)
}

/// Enqueue fails, so the hook posts directly; that arm blocks the same way.
#[test]
fn fallback_stop_adapter_timeout_blocks_the_stop() -> TestResult {
    let gobby_home = tempfile::tempdir()?;
    let hooks_dir = gobby_home.path().join("hooks");
    fs::create_dir_all(&hooks_dir)?;
    fs::write(hooks_dir.join("inbox"), b"not a directory")?;
    let output = run_stop(gobby_home.path(), "claude", "stop", ADAPTER_TIMEOUT, &[])?;
    assert_stdout_block(&output, "fallback claude stop")?;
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

/// Born passing: SubagentStop is out of scope and keeps continuing on a timeout.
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
