use super::live_decisions::assert_native_denial;
use super::*;

const MESSAGE: &str = "[Gobby] Daemon down. Please wait.";

#[test]
fn typed_503_pauses_spawned_but_preserves_operator_and_generic_http() -> TestResult {
    let typed =
        r#"{"status":"unavailable","backend":{"state":"starting","target":"127.0.0.1:60888"}}"#;
    for (body, is_typed) in [(typed, true), (r#"{"error":"unavailable"}"#, false)] {
        for marker in ["0", "1"] {
            let home = tempfile::tempdir()?;
            let gobby_home = tempfile::tempdir()?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
            fs::write(
                gobby_home.path().join("shutdown_intent_active.json"),
                format!(r#"{{"intent":"restart","timestamp":{now}}}"#),
            )?;
            let (url, server) = start_daemon(http_json_status(503, "Service Unavailable", body))?;
            let output = run_ghook_with_dirs(
                home.path(),
                gobby_home.path(),
                Some("codex"),
                Some("PreCompact"),
                &url,
                VALID_STDIN,
                &[
                    ("GOBBY_IS_SPAWNED_AGENT", marker),
                    ("GOBBY_PROJECT_ID", "test-project"),
                ],
            )?;
            join_daemon(server)?;
            if is_typed && marker == "0" {
                assert_eq!(output.status.code(), Some(0));
                assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
                assert_stderr_empty(&output, "operator typed 503")?;
            } else {
                assert_eq!(output.status.code(), Some(2));
                assert!(output.stdout.is_empty());
                let stderr = String::from_utf8(output.stderr)?;
                if is_typed {
                    assert_eq!(stderr.trim(), MESSAGE);
                } else {
                    assert!(
                        stderr
                            .trim()
                            .starts_with("Hook error on critical hook 'PreCompact'"),
                        "{stderr}"
                    );
                }
            }
            assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
        }
    }
    Ok(())
}

#[test]
fn spawned_reachable_preserves_success_for_every_cli() -> TestResult {
    for cli in ["claude", "codex", "droid", "grok", "agy"] {
        let mut outputs = Vec::new();
        for marker in ["0", "1"] {
            let home = tempfile::tempdir()?;
            let gobby_home = tempfile::tempdir()?;
            let body = if cli == "agy" {
                r#"{"decision":"allow"}"#
            } else {
                r#"{"continue":true}"#
            };
            let (url, server) = start_daemon(http_ok_json(body))?;
            let output = run_ghook_with_dirs(
                home.path(),
                gobby_home.path(),
                Some(cli),
                Some(if cli == "grok" {
                    "pre_tool_use"
                } else {
                    "PreToolUse"
                }),
                &url,
                VALID_STDIN,
                &[
                    ("GOBBY_IS_SPAWNED_AGENT", marker),
                    ("GOBBY_PROJECT_ID", "test-project"),
                ],
            )?;
            join_daemon(server)?;
            assert_eq!(output.status.code(), Some(0), "{cli} marker={marker}");
            assert!(inbox_envelopes(gobby_home.path())?.is_empty());
            outputs.push((output.stdout, output.stderr));
        }
        assert_eq!(outputs[0], outputs[1], "{cli} reachable behavior changed");
    }
    Ok(())
}

fn run_spawned_connect(
    hook: &str,
    planned: bool,
    broken_inbox: bool,
) -> Result<Output, Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    if planned {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        fs::write(
            gobby_home.path().join("shutdown_intent_active.json"),
            format!(r#"{{"intent":"restart","timestamp":{now}}}"#),
        )?;
    }
    if broken_inbox {
        fs::create_dir_all(gobby_home.path().join("hooks"))?;
        fs::write(gobby_home.path().join("hooks/inbox"), "not a directory")?;
    }
    run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some(hook),
        &closed_local_url()?,
        VALID_STDIN,
        &[
            ("GOBBY_IS_SPAWNED_AGENT", "1"),
            ("GOBBY_PROJECT_ID", "test-project"),
        ],
    )
}

#[test]
fn spawned_connect_blocks_before_planned_precompact_bypass() -> TestResult {
    let output = run_spawned_connect("PreCompact", true, false)?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8(output.stderr)?.trim(), MESSAGE);
    Ok(())
}

#[test]
fn spawned_connect_pre_tool_denies_even_without_an_inbox() -> TestResult {
    let output = run_spawned_connect("PreToolUse", false, true)?;
    assert_native_denial(&output, "codex")
}

#[test]
fn spawned_connect_stop_continues_without_shutdown_marker() -> TestResult {
    let output = run_spawned_connect("Stop", false, false)?;
    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
    assert_stderr_empty(&output, "spawned Stop")?;
    Ok(())
}

const BACKEND_STARTING: &str =
    r#"{"status":"unavailable","backend":{"state":"starting","target":"127.0.0.1:60888"}}"#;

/// Runs a spawned Claude seat's hook while the daemon is unreachable: the
/// supervisor answers the typed 503 for a backend gap, or nothing listens.
/// `marker` is the planned-shutdown intent on disk and its age in seconds.
/// Returns the output and the number of envelopes left for replay.
fn run_spawned_claude_gap(
    hook: &str,
    marker: Option<(&str, f64)>,
    supervisor_up: bool,
) -> Result<(Output, usize), Box<dyn std::error::Error>> {
    run_spawned_claude_gap_with(hook, marker, supervisor_up, VALID_STDIN)
}

fn run_spawned_claude_gap_with(
    hook: &str,
    marker: Option<(&str, f64)>,
    supervisor_up: bool,
    stdin: &str,
) -> Result<(Output, usize), Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    if let Some((intent, age)) = marker {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64() - age;
        fs::write(
            gobby_home.path().join("shutdown_intent_active.json"),
            format!(r#"{{"source":"cli_restart","intent":"{intent}","timestamp":{timestamp}}}"#),
        )?;
    }
    let (url, server) = if supervisor_up {
        let (url, server) = start_daemon(http_json_status(
            503,
            "Service Unavailable",
            BACKEND_STARTING,
        ))?;
        (url, Some(server))
    } else {
        (closed_local_url()?, None)
    };
    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("claude"),
        Some(hook),
        &url,
        stdin,
        &[
            ("GOBBY_IS_SPAWNED_AGENT", "1"),
            ("GOBBY_PROJECT_ID", "test-project"),
        ],
    )?;
    if let Some(server) = server {
        join_daemon(server)?;
    }
    Ok((output, inbox_envelopes(gobby_home.path())?.len()))
}

fn assert_daemon_down(output: Output, context: &str) -> TestResult {
    assert_eq!(output.status.code(), Some(2), "{context}");
    assert!(output.stdout.is_empty(), "{context}");
    assert_eq!(
        String::from_utf8(output.stderr)?.trim(),
        MESSAGE,
        "{context}"
    );
    Ok(())
}

#[test]
fn spawned_restart_gap_continues_post_tool_batch_and_pauses_pre_tool_use() -> TestResult {
    for supervisor_up in [true, false] {
        let context = format!("restart gap, supervisor_up={supervisor_up}");
        let (batch, queued) =
            run_spawned_claude_gap("post-tool-batch", Some(("restart", 1.0)), supervisor_up)?;
        assert_eq!(batch.status.code(), Some(0), "{context}");
        assert_json_stdout(&batch, serde_json::json!({"continue": true}))?;
        assert_stderr_empty(&batch, &context)?;
        assert_eq!(queued, 1, "{context}: batch envelope kept for replay");

        let (pre_tool, _) =
            run_spawned_claude_gap("pre-tool-use", Some(("restart", 1.0)), supervisor_up)?;
        assert_native_denial(&pre_tool, "claude")?;
    }
    Ok(())
}

#[test]
fn spawned_outage_without_fresh_restart_keeps_post_tool_batch_paused() -> TestResult {
    let markers = [
        None,
        Some(("restart", 600.0)),
        Some(("stop", 1.0)),
        Some(("maintenance", 1.0)),
    ];
    for marker in markers {
        for supervisor_up in [true, false] {
            let context = format!("marker={marker:?}, supervisor_up={supervisor_up}");
            let (batch, queued) = run_spawned_claude_gap("post-tool-batch", marker, supervisor_up)?;
            assert_eq!(queued, 1, "{context}");
            assert_daemon_down(batch, &context)?;
        }
    }
    Ok(())
}

const SCHEDULE_WAKEUP: &str = r#"{"session_id":"test-session","tool_name":"ScheduleWakeup","tool_input":{"delaySeconds":300}}"#;
const SET_HANDOFF: &str = r#"{"session_id":"test-session","tool_name":"mcp__gobby__call_tool","tool_input":{"server_name":"gobby-sessions","tool_name":"set_handoff"}}"#;
const RENEW_WAIT_BATCH: &str = r#"{"session_id":"test-session","tool_calls":[{"tool_name":"mcp__gobby__call_tool","tool_input":{"server_name":"gobby-agents","tool_name":"wait_for_coordination"}}]}"#;
const TASK_WORK: &str = r#"{"session_id":"test-session","tool_name":"mcp__gobby__call_tool","tool_input":{"server_name":"gobby-tasks","tool_name":"claim_task"}}"#;

#[cfg(unix)]
#[test]
fn direct_pane_commands_require_the_scoped_outage_policy() -> TestResult {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let bin = gobby_home.path().join("bin");
    fs::create_dir(&bin)?;
    let binary = bin.join("gclient");
    let mut fixture = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&binary)?;
    writeln!(fixture, "#!/bin/sh\nexit 99")?;
    drop(fixture);

    let run = |hook, payload: serde_json::Value| {
        run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some("claude"),
            Some(hook),
            &closed_local_url()?,
            &payload.to_string(),
            &[("GOBBY_IS_SPAWNED_AGENT", "1")],
        )
    };
    let shell = |command: &str| {
        serde_json::json!({
            "session_id": "test-session",
            "tool_name": "Bash",
            "tool_input": { "command": command },
        })
    };
    let capture = format!("{} capture-pane 3:11:7:1 --direct", binary.display());
    let send = format!(
        "{} send-keys 3:11:7:1 'draft text' --direct",
        binary.display()
    );
    let capture_lines = format!("{capture} --lines 20");
    let submit = format!("{send} --enter");
    for command in [&capture, &send, &capture_lines, &submit] {
        let output = run("pre-tool-use", shell(command))?;
        if !output.stdout.is_empty() {
            let verdict: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_ne!(verdict["hookSpecificOutput"]["permissionDecision"], "deny");
        }
        assert_continues(output, command)?;
    }

    let wrong_program = String::from("/tmp/gclient capture-pane 3:11:7:1 --direct");
    let wrong_verb = format!("{} list-workspaces --direct", binary.display());
    let missing_flag = format!("{} capture-pane 3:11:7:1", binary.display());
    let redirect = format!("{capture} > captured.txt");
    let pipeline = format!("{capture} | cat");
    let extra_command = format!("{capture}; true");
    let environment = format!("TERM=dumb {capture}");
    let substitution = format!("{capture} $(printf unused)");
    for command in [
        wrong_program,
        wrong_verb,
        missing_flag,
        redirect,
        pipeline,
        extra_command,
        environment,
        substitution,
    ] {
        assert_native_denial(&run("pre-tool-use", shell(&command))?, "claude")?;
    }
    let batch = |calls| serde_json::json!({ "session_id": "test-session", "tool_calls": calls });
    assert_continues(
        run("post-tool-batch", batch([shell(&capture), shell(&send)]))?,
        "every batched request is direct pane I/O",
    )?;
    assert_daemon_down(
        run("post-tool-batch", batch([shell(&capture), shell("true")]))?,
        "mixed batch remains paused",
    )?;

    let mut settings = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(gobby_home.path().join("hook-outage.json"))?;
    writeln!(settings, "{{\"direct_pane_io\":false}}")?;
    assert_native_denial(&run("pre-tool-use", shell(&capture))?, "claude")?;
    settings.set_len(0)?;
    let damaged = run("pre-tool-use", shell(&capture))?;
    let verdict: serde_json::Value = serde_json::from_slice(&damaged.stdout)?;
    assert_eq!(verdict["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(
        String::from_utf8(damaged.stderr)?.contains("outage setting"),
        "damaged policy has a clear diagnostic"
    );
    Ok(())
}

fn assert_continues(output: Output, context: &str) -> TestResult {
    assert_eq!(output.status.code(), Some(0), "{context}");
    assert!(
        !String::from_utf8(output.stderr)?.contains(MESSAGE),
        "{context}"
    );
    Ok(())
}

#[test]
fn spawned_outage_admits_the_seats_own_recheck_and_hold_calls() -> TestResult {
    let cases = [
        ("pre-tool-use", SCHEDULE_WAKEUP),
        ("post-tool-use", SCHEDULE_WAKEUP),
        ("pre-tool-use", SET_HANDOFF),
        ("post-tool-batch", RENEW_WAIT_BATCH),
        // A scheduled wakeup fires as a prompt; it must reach the seat to re-check.
        ("user-prompt-submit", VALID_STDIN),
    ];
    for marker in [None, Some(("restart", 1.0))] {
        for (hook, stdin) in cases {
            let context = format!("{hook} {stdin} marker={marker:?}");
            let (output, _) = run_spawned_claude_gap_with(hook, marker, false, stdin)?;
            assert_continues(output, &context)?;
        }
    }
    Ok(())
}

#[test]
fn spawned_outage_denies_other_tool_calls() -> TestResult {
    let third_party = SET_HANDOFF.replace("mcp__gobby__call_tool", "call_tool");
    let near_miss = SET_HANDOFF.replace("mcp__gobby__call_tool", "mcp__gobby_extra__call_tool");
    let wrong_method = SET_HANDOFF.replace("set_handoff", "set_handoff_extra");
    for stdin in [
        &third_party,
        &near_miss,
        &wrong_method,
        VALID_STDIN,
        TASK_WORK,
    ] {
        let (output, _) = run_spawned_claude_gap_with("pre-tool-use", None, false, stdin)?;
        assert_native_denial(&output, "claude")?;
    }
    Ok(())
}

#[test]
fn spawned_grok_outage_admits_exact_proxy_hold_call() -> TestResult {
    let output = run_grok_proxy_outage(SET_HANDOFF)?;
    assert_continues(output, "Grok proxy hold call")
}

#[test]
fn spawned_grok_outage_denies_exact_proxy_non_hold_call() -> TestResult {
    let output = run_grok_proxy_outage(TASK_WORK)?;
    assert_native_denial(&output, "grok")
}

fn run_grok_proxy_outage(stdin: &str) -> Result<Output, Box<dyn std::error::Error>> {
    let stdin = stdin.replace("mcp__gobby__call_tool", "mcp_gobby_call_tool");
    run_temp_ghook(
        "grok",
        "pre_tool_use",
        &closed_local_url()?,
        &stdin,
        &[("GOBBY_IS_SPAWNED_AGENT", "1")],
    )
}
