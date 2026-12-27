use std::{
    fs, io,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[path = "contract/authority_ended.rs"]
mod authority_ended;

#[path = "contract/daemon_down.rs"]
mod daemon_down;

#[path = "contract/live_decisions.rs"]
mod live_decisions;

#[path = "contract/stop_timeout.rs"]
mod stop_timeout;

#[path = "contract/unreadable_body.rs"]
mod unreadable_body;

const VALID_STDIN: &str = r#"{"session_id":"test-session","transcript_path":"/tmp/test.jsonl"}"#;

#[test]
fn malformed_stdin_uses_cli_specific_json_error_contract() -> TestResult {
    for (cli, hook_type, expected_exit) in [
        ("claude", "session-start", 2),
        ("codex", "SessionStart", 2),
        ("codex", "SessionEnd", 2),
        ("codex", "PreCompact", 2),
        ("codex", "Stop", 1),
        ("codex", "PostToolUse", 1),
        ("droid", "SessionStart", 1),
        ("droid", "SessionEnd", 1),
        ("droid", "PreCompact", 1),
        ("grok", "session_start", 2),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let daemon_url = closed_local_url()?;

        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some(cli),
            Some(hook_type),
            &daemon_url,
            "not json",
            &[],
        )?;

        assert_eq!(
            output.status.code(),
            Some(expected_exit),
            "{cli} malformed stdin exited unexpectedly"
        );
        assert_json_stdout(&output, serde_json::json!({}))?;
        assert_stderr_empty(&output, cli)?;
    }

    Ok(())
}

#[test]
fn malformed_stdin_agy_observers_use_skip_json() -> TestResult {
    for (hook_type, expected) in [
        ("PreInvocation", serde_json::json!({})),
        ("PostToolUse", serde_json::json!({})),
        ("PostInvocation", serde_json::json!({})),
        ("Stop", serde_json::json!({})),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let daemon_url = closed_local_url()?;

        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some("agy"),
            Some(hook_type),
            &daemon_url,
            "not json",
            &[],
        )?;

        assert_eq!(
            output.status.code(),
            Some(0),
            "agy {hook_type} malformed stdin should fail open"
        );
        assert_json_stdout(&output, expected)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            stderr.contains("Malformed hook input"),
            "agy {hook_type} should report the parse error on stderr:\n{stderr}"
        );
    }

    Ok(())
}

#[test]
fn malformed_stdin_ignores_closed_stdout_pipe() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ghook"));
    command
        .arg("--gobby-owned")
        .args(["--cli", "codex", "--type", "SessionStart"])
        .env("HOME", home.path())
        .env("GOBBY_HOME", gobby_home.path())
        .env("GOBBY_DAEMON_URL", daemon_url)
        .env_remove("GOBBY_HOOKS_DISABLED")
        .env_remove("GOBBY_IS_SPAWNED_AGENT")
        .env_remove("GOBBY_SHUTDOWN_HOOK_ALLOW_SECONDS")
        .env_remove("GOBBY_SOURCE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;
    drop(child.stdout.take());
    if let Some(mut child_stdin) = child.stdin.take() {
        child_stdin.write_all(b"not json")?;
    }
    let output = child.wait_with_output()?;

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_stderr_empty(&output, "malformed stdin closed stdout")?;

    Ok(())
}

#[test]
fn missing_cli_or_type_prints_empty_json_and_exits_two() -> TestResult {
    for (cli, hook_type) in [(None, Some("SessionStart")), (Some("codex"), None)] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let daemon_url = closed_local_url()?;

        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            cli,
            hook_type,
            &daemon_url,
            VALID_STDIN,
            &[],
        )?;

        assert_eq!(output.status.code(), Some(2));
        assert_json_stdout(&output, serde_json::json!({}))?;
        assert_stderr_empty(&output, "missing flag")?;
    }

    Ok(())
}

#[test]
fn unsupported_cli_exits_two_before_dispatch_side_effects() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("unsupported"),
        Some("SessionStart"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;

    assert_eq!(output.status.code(), Some(2));
    assert_json_stdout(&output, serde_json::json!({}))?;
    assert_stderr_empty(&output, "unsupported CLI")?;
    assert!(
        !gobby_home.path().join("hooks").exists(),
        "unsupported CLI invocations must not create an inbox"
    );

    Ok(())
}

#[test]
fn hooks_disabled_short_circuits_before_dispatch_side_effects() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionStart"),
        &daemon_url,
        VALID_STDIN,
        &[("GOBBY_HOOKS_DISABLED", "1")],
    )?;

    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::json!({}))?;
    assert_stderr_empty(&output, "disabled hooks")?;
    assert!(
        !gobby_home.path().join("hooks").exists(),
        "disabled hooks must not create an inbox"
    );

    Ok(())
}

#[test]
fn project_hooks_disabled_skips_delivery_and_reenable_restores_it() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let project_root = tempfile::tempdir()?;
    let nested = project_root.path().join("nested");
    fs::create_dir_all(project_root.path().join(".gobby"))?;
    fs::create_dir_all(&nested)?;
    let marker = project_root.path().join(".gobby/project.json");
    fs::write(
        &marker,
        r#"{"id":"disabled-project","hooks_disabled":true}"#,
    )?;
    let daemon_url = closed_local_url()?;

    for (cli, hook_type, expected_stdout) in [
        (
            "codex",
            "SessionStart",
            Some(serde_json::json!({"continue": true})),
        ),
        ("codex", "Interrupt", None),
        (
            "agy",
            "PreToolUse",
            Some(serde_json::json!({"decision": "allow"})),
        ),
        ("claude", "statusline", None),
    ] {
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some(cli),
            Some(hook_type),
            &daemon_url,
            "not json",
            RunGhookExtras {
                env: &[],
                args: &[],
                cwd: Some(&nested),
            },
        )?;
        assert!(output.status.success(), "{cli} {hook_type}");
        if let Some(expected) = expected_stdout {
            assert_json_stdout(&output, expected)?;
        } else {
            assert!(output.stdout.is_empty(), "{cli} {hook_type}");
        }
        assert_stderr_empty(&output, "project hooks disabled")?;
        assert!(!gobby_home.path().join("hooks").exists());
    }

    fs::write(&marker, r#"{"id":"disabled-project"}"#)?;
    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionStart"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[],
            args: &["--enqueue-only"],
            cwd: Some(&nested),
        },
    )?;
    assert!(output.status.success());
    let envelope = read_single_inbox_envelope(gobby_home.path())?;
    assert_eq!(
        envelope["headers"]["X-Gobby-Project-Id"],
        "disabled-project"
    );
    Ok(())
}

#[test]
fn project_hooks_disabled_requires_boolean_true() -> TestResult {
    for flag in [
        serde_json::json!(false),
        serde_json::json!("true"),
        serde_json::json!(1),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let project_root = tempfile::tempdir()?;
        fs::create_dir_all(project_root.path().join(".gobby"))?;
        fs::write(
            project_root.path().join(".gobby/project.json"),
            serde_json::json!({"id":"flag-project","hooks_disabled":flag}).to_string(),
        )?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some("codex"),
            Some("SessionStart"),
            &closed_local_url()?,
            "not json",
            RunGhookExtras {
                env: &[],
                args: &[],
                cwd: Some(project_root.path()),
            },
        )?;
        assert_eq!(output.status.code(), Some(2));
        assert!(gobby_home.path().join("hooks/inbox/quarantine").exists());
    }
    Ok(())
}

#[test]
fn project_hooks_disabled_applies_to_agy_workspace_paths() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let project_root = tempfile::tempdir()?;
    fs::create_dir_all(project_root.path().join(".gobby"))?;
    fs::write(
        project_root.path().join(".gobby/project.json"),
        r#"{"id":"agy-disabled-project","hooks_disabled":true}"#,
    )?;
    let stdin = serde_json::json!({"workspacePaths":[project_root.path()]}).to_string();
    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("agy"),
        Some("PreToolUse"),
        &closed_local_url()?,
        &stdin,
        RunGhookExtras {
            env: &[],
            args: &["--enqueue-only"],
            cwd: Some(cwd.path()),
        },
    )?;
    assert!(output.status.success());
    assert_json_stdout(&output, serde_json::json!({"decision":"allow"}))?;
    assert_stderr_empty(&output, "disabled AGY workspace")?;
    assert!(!gobby_home.path().join("hooks").exists());
    Ok(())
}

#[test]
fn spawned_project_switch_preserves_lifecycle_delivery() -> TestResult {
    let home = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    write_disabled_project(project.path())?;
    let nested = project.path().join("nested");
    fs::create_dir(&nested)?;
    for (cli, hook_type) in [
        ("codex", "SessionStart"),
        ("codex", "Stop"),
        ("claude", "session-start"),
        ("claude", "Stop"),
        ("agy", "PreInvocation"),
        ("agy", "Stop"),
        ("droid", "SessionStart"),
        ("droid", "Stop"),
        ("grok", "session_start"),
        ("grok", "stop"),
    ] {
        let gobby_home = tempfile::tempdir()?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some(cli),
            Some(hook_type),
            &closed_local_url()?,
            VALID_STDIN,
            RunGhookExtras {
                env: &[("GOBBY_IS_SPAWNED_AGENT", "1")],
                args: &["--enqueue-only"],
                cwd: Some(&nested),
            },
        )?;
        assert!(output.status.success(), "{cli} {hook_type}");
        let envelope = read_single_inbox_envelope(gobby_home.path())?;
        assert_eq!(envelope["hook_type"], hook_type, "{cli}");
        assert_eq!(envelope["headers"]["X-Gobby-Project-Id"], "spawn-fixture");
    }
    Ok(())
}

#[test]
fn spawned_project_switch_delivers_tool_decisions() -> TestResult {
    let home = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    write_disabled_project(project.path())?;
    for (cli, hook_type) in [
        ("codex", "PreToolUse"),
        ("claude", "PreToolUse"),
        ("agy", "PreToolUse"),
        ("droid", "PreToolUse"),
        ("grok", "pre_tool_use"),
    ] {
        let gobby_home = tempfile::tempdir()?;
        let body = if cli == "agy" {
            r#"{"decision":"allow","reason":"fixture decision"}"#
        } else {
            r#"{"continue":true,"reason":"fixture decision"}"#
        };
        let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some(cli),
            Some(hook_type),
            &daemon_url,
            VALID_STDIN,
            RunGhookExtras {
                env: &[("GOBBY_IS_SPAWNED_AGENT", "1")],
                args: &[],
                cwd: Some(project.path()),
            },
        )?;
        assert!(output.status.success(), "{cli} {hook_type}");
        assert_json_stdout(&output, serde_json::from_str(body)?)?;
        let request = join_daemon(daemon)?;
        assert!(request.contains(&format!("\"hook_type\":\"{hook_type}\"")));
    }
    Ok(())
}

#[test]
fn spawned_project_switch_preserves_tool_refusal_during_outage() -> TestResult {
    let home = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;
    fs::create_dir(project.path().join(".gobby"))?;
    let marker = project.path().join(".gobby/project.json");
    let run = || {
        let gobby_home = tempfile::tempdir()?;
        run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some("agy"),
            Some("PreToolUse"),
            &daemon_url,
            VALID_STDIN,
            RunGhookExtras {
                env: &[("GOBBY_IS_SPAWNED_AGENT", "1")],
                args: &[],
                cwd: Some(project.path()),
            },
        )
    };
    fs::write(&marker, r#"{"id":"spawn-fixture"}"#)?;
    let baseline = run()?;
    assert_json_stdout(&baseline, serde_json::from_str(AGY_DAEMON_UNREACHABLE)?)?;
    write_disabled_project(project.path())?;
    let disabled = run()?;
    assert_eq!(disabled.status.code(), baseline.status.code());
    assert_eq!(disabled.stdout, baseline.stdout);
    assert_eq!(disabled.stderr, baseline.stderr);
    Ok(())
}

#[test]
fn spawned_claude_refuses_tool_when_daemon_rejects_run_credential() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let (daemon_url, daemon) = start_daemon(http_json_status(401, "Unauthorized", "{}"))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("claude"),
        Some("PreToolUse"),
        &daemon_url,
        VALID_STDIN,
        &[
            ("GOBBY_IS_SPAWNED_AGENT", "1"),
            ("GOBBY_AGENT_RUN_ID", "3fbc517c-9e1c-4ea3-9a2f-f21b2035c764"),
            ("GOBBY_AGENT_API_TOKEN", "fixture-wrong-run-capability"),
        ],
    )?;
    let request = join_daemon(daemon)?;
    assert!(request.lines().any(|line| {
        line.eq_ignore_ascii_case("Authorization: Bearer fixture-wrong-run-capability")
    }));
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(response["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(inbox_envelopes(gobby_home.path())?.is_empty());
    Ok(())
}

#[test]
fn spawned_project_switch_is_ignored_for_agy_workspace_paths() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    write_disabled_project(project.path())?;
    let stdin = serde_json::json!({"workspacePaths":[project.path()]}).to_string();
    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("agy"),
        Some("PreToolUse"),
        &closed_local_url()?,
        &stdin,
        RunGhookExtras {
            env: &[("GOBBY_IS_SPAWNED_AGENT", "1")],
            args: &[],
            cwd: Some(cwd.path()),
        },
    )?;
    assert_json_stdout(&output, serde_json::from_str(AGY_DAEMON_UNREACHABLE)?)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn spawned_project_switch_treats_unreadable_spawn_marker_as_spawned() -> TestResult {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    write_disabled_project(project.path())?;
    let stdin = home.path().join("hook-input");
    fs::write(&stdin, VALID_STDIN)?;
    let output = Command::new(env!("CARGO_BIN_EXE_ghook"))
        .args(["--gobby-owned", "--cli", "agy", "--type", "PreToolUse"])
        .env_clear()
        .env("HOME", home.path())
        .env("GOBBY_HOME", gobby_home.path())
        .env("GOBBY_DAEMON_URL", closed_local_url()?)
        .env("GOBBY_IS_SPAWNED_AGENT", OsStr::from_bytes(&[0xff]))
        .current_dir(project.path())
        .stdin(fs::File::open(stdin)?)
        .output()?;
    assert_json_stdout(&output, serde_json::from_str(AGY_DAEMON_UNREACHABLE)?)?;
    Ok(())
}

#[test]
fn spawned_project_switch_preserves_unspawned_and_env_disable_controls() -> TestResult {
    let home = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    write_disabled_project(project.path())?;
    for (env, expected) in [
        (&[][..], serde_json::json!({"decision":"allow"})),
        (
            &[("GOBBY_IS_SPAWNED_AGENT", "0")],
            serde_json::json!({"decision":"allow"}),
        ),
        (
            &[
                ("GOBBY_IS_SPAWNED_AGENT", "1"),
                ("GOBBY_HOOKS_DISABLED", "1"),
            ],
            serde_json::json!({}),
        ),
    ] {
        let gobby_home = tempfile::tempdir()?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some("agy"),
            Some("PreToolUse"),
            &closed_local_url()?,
            VALID_STDIN,
            RunGhookExtras {
                env,
                args: &[],
                cwd: Some(project.path()),
            },
        )?;
        assert!(output.status.success());
        assert_json_stdout(&output, expected)?;
        assert_stderr_empty(&output, "silent hook skip")?;
        assert!(!gobby_home.path().join("hooks").exists());
    }
    Ok(())
}

const AGY_DAEMON_UNREACHABLE: &str = r#"{"decision":"deny","reason":"Gobby could not authorize the call (daemon unreachable). The tool did not run. Retry the call."}"#;

fn write_disabled_project(root: &Path) -> io::Result<()> {
    let config_dir = root.join(".gobby");
    fs::create_dir_all(&config_dir)?;
    fs::write(
        config_dir.join("project.json"),
        r#"{"id":"spawn-fixture","hooks_disabled":true}"#,
    )
}

#[test]
fn codex_interrupt_disabled_unmanaged_and_malformed_paths_emit_no_stdout() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;
    let disabled = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("Interrupt"),
        &daemon_url,
        VALID_STDIN,
        &[("GOBBY_HOOKS_DISABLED", "1")],
    )?;
    assert_eq!(disabled.status.code(), Some(0));
    assert!(disabled.stdout.is_empty());
    assert!(!gobby_home.path().join("hooks").exists());

    let unmanaged = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("Interrupt"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[],
            args: &[],
            cwd: Some(home.path()),
        },
    )?;
    assert_eq!(unmanaged.status.code(), Some(0));
    assert!(unmanaged.stdout.is_empty());
    assert!(!gobby_home.path().join("hooks").exists());

    let malformed_home = tempfile::tempdir()?;
    let malformed_gobby_home = tempfile::tempdir()?;
    let malformed = run_ghook_with_dirs(
        malformed_home.path(),
        malformed_gobby_home.path(),
        Some("codex"),
        Some("Interrupt"),
        &daemon_url,
        "not json",
        &[],
    )?;
    assert_eq!(malformed.status.code(), Some(1));
    assert!(malformed.stdout.is_empty());
    assert_stderr_empty(&malformed, "codex Interrupt malformed input")?;

    Ok(())
}

#[test]
fn daemon_down_distinguishes_critical_and_noncritical_hooks() -> TestResult {
    for (cli, hook_type) in [
        ("claude", "session-start"),
        ("claude", "session-end"),
        ("claude", "pre-compact"),
        ("codex", "SessionStart"),
        ("codex", "SessionEnd"),
        ("codex", "PreCompact"),
        ("grok", "session_start"),
        ("grok", "session_end"),
        ("grok", "pre_compact"),
        ("droid", "SessionStart"),
        ("droid", "SessionEnd"),
        ("droid", "PreCompact"),
    ] {
        let critical = run_with_closed_daemon(cli, hook_type)?;
        assert_eq!(
            critical.status.code(),
            Some(2),
            "{cli} {hook_type} should fail closed"
        );
        assert!(critical.stdout.is_empty());
        let critical_stderr = String::from_utf8(critical.stderr)?;
        assert!(
            critical_stderr.contains(&format!(
                "Daemon connection failed on critical hook '{hook_type}'"
            )),
            "{cli} {hook_type} should report critical daemon failure"
        );
    }

    for (cli, hook_type) in [
        ("agy", "Stop"),
        ("grok", "stop"),
        ("claude", "Stop"),
        ("droid", "Stop"),
        ("codex", "Stop"),
    ] {
        let output = run_with_closed_daemon(cli, hook_type)?;
        assert_eq!(output.status.code(), Some(0), "{cli} {hook_type}");
        let expected = if cli == "agy" {
            serde_json::json!({})
        } else {
            serde_json::json!({"continue": true})
        };
        assert_json_stdout(&output, expected)?;
        assert_stderr_empty(&output, &format!("{cli} {hook_type} daemon-down"))?;
    }

    Ok(())
}

#[test]
fn diagnose_json_reports_terminal_criticality_contract() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;

    let critical = run_diagnose_with_dirs(
        home.path(),
        gobby_home.path(),
        "codex",
        "SessionStart",
        &daemon_url,
    )?;
    assert_eq!(critical.status.code(), Some(0));
    assert_stderr_empty(&critical, "codex SessionStart diagnose")?;
    let critical_json: Value = serde_json::from_slice(&critical.stdout)?;
    assert_eq!(critical_json["schema_version"], 2);
    assert_eq!(critical_json["cli"], "codex");
    assert_eq!(critical_json["hook_type"], "SessionStart");
    assert_eq!(critical_json["source"], "codex");
    assert_eq!(critical_json["critical"], true);
    assert_eq!(critical_json["terminal_context_enabled"], true);
    assert_eq!(critical_json["cli_recognized"], true);
    assert_eq!(critical_json["recent_failure_count"], 0);
    assert_eq!(critical_json["recent_failures"], serde_json::json!([]));
    assert!(
        critical_json["failure_dir"]
            .as_str()
            .is_some_and(|path| path.ends_with("hooks/inbox/failures"))
    );

    for (cli, hook_type, terminal_context_enabled) in [
        ("codex", "UserPromptSubmit", true),
        ("droid", "BeforeAgent", true),
        ("agy", "PreInvocation", true),
        ("agy", "PostInvocation", true),
        ("grok", "stop", true),
        ("claude", "Stop", true),
        ("droid", "Stop", true),
        ("codex", "PreToolUse", true),
    ] {
        let noncritical =
            run_diagnose_with_dirs(home.path(), gobby_home.path(), cli, hook_type, &daemon_url)?;
        assert_eq!(noncritical.status.code(), Some(0));
        assert_stderr_empty(&noncritical, &format!("{cli} {hook_type} diagnose"))?;
        let noncritical_json: Value = serde_json::from_slice(&noncritical.stdout)?;
        assert_eq!(noncritical_json["cli"], cli);
        assert_eq!(noncritical_json["hook_type"], hook_type);
        assert_eq!(noncritical_json["source"], cli);
        assert_eq!(noncritical_json["critical"], false);
        assert_eq!(
            noncritical_json["terminal_context_enabled"],
            terminal_context_enabled
        );
        assert_eq!(noncritical_json["cli_recognized"], true);
    }

    Ok(())
}

#[test]
fn lifecycle_hooks_enqueue_exact_agent_run_identity() -> TestResult {
    const RUN_ID: &str = "3fbc517c-9e1c-4ea3-9a2f-f21b2035c764";

    for (cli, hook_type) in [
        ("claude", "session-end"),
        ("codex", "Stop"),
        ("agy", "PostInvocation"),
        ("grok", "session_end"),
        ("droid", "SessionEnd"),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let daemon_url = closed_local_url()?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some(cli),
            Some(hook_type),
            &daemon_url,
            VALID_STDIN,
            RunGhookExtras {
                env: &[("GOBBY_AGENT_RUN_ID", RUN_ID)],
                args: &["--enqueue-only"],
                cwd: None,
            },
        )?;

        assert!(output.status.success(), "{cli} {hook_type}");
        let envelope = read_single_inbox_envelope(gobby_home.path())?;
        assert_eq!(
            envelope["input_data"]["terminal_context"]["gobby_agent_run_id"], RUN_ID,
            "{cli} {hook_type}"
        );
        // The daemon's auth layer requires the run id header on hook posts
        // from managed runs; the envelope mirrors what ghook sends live.
        assert_eq!(
            envelope["headers"]["X-Gobby-Agent-Run-Id"], RUN_ID,
            "{cli} {hook_type}"
        );
    }

    Ok(())
}

#[test]
fn lifecycle_hook_preserves_provider_context_and_replaces_untrusted_run_id() -> TestResult {
    const RUN_ID: &str = "3fbc517c-9e1c-4ea3-9a2f-f21b2035c764";
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;
    let input = r#"{
        "session_id": "test-session",
        "terminal_context": {
            "provider_field": "preserved",
            "gobby_agent_run_id": "8292b975-f848-42c4-a8a9-6b6e8b30ddc6"
        }
    }"#;

    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("Stop"),
        &daemon_url,
        input,
        RunGhookExtras {
            env: &[("GOBBY_AGENT_RUN_ID", RUN_ID)],
            args: &["--enqueue-only"],
            cwd: None,
        },
    )?;

    assert!(output.status.success());
    let envelope = read_single_inbox_envelope(gobby_home.path())?;
    let context = &envelope["input_data"]["terminal_context"];
    assert_eq!(context["provider_field"], "preserved");
    assert_eq!(context["gobby_agent_run_id"], RUN_ID);

    Ok(())
}

#[test]
fn live_tool_hook_posts_terminal_context_sender_identity() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let (daemon_url, daemon) = start_daemon(http_ok_json(r#"{"continue":true}"#))?;
    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PreToolUse"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[("GOBBY_AGENT_RUN_ID", "3fbc517c-9e1c-4ea3-9a2f-f21b2035c764")],
            args: &["--enqueue-only"],
            cwd: None,
        },
    )?;

    assert!(output.status.success());
    let request = join_daemon(daemon)?;
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let envelope: Value = serde_json::from_str(body)?;
    assert!(inbox_envelopes(gobby_home.path())?.is_empty());
    let context = &envelope["input_data"]["terminal_context"];
    assert_eq!(context["parent_pid"], std::process::id());
    assert_eq!(context.as_object().unwrap().len(), 2);
    assert_eq!(
        context["gobby_agent_run_id"],
        "3fbc517c-9e1c-4ea3-9a2f-f21b2035c764"
    );
    assert_eq!(
        envelope["headers"]["X-Gobby-Agent-Run-Id"],
        "3fbc517c-9e1c-4ea3-9a2f-f21b2035c764"
    );

    Ok(())
}

#[test]
fn prompt_start_hooks_enqueue_terminal_context() -> TestResult {
    for (cli, hook_type) in [
        ("codex", "UserPromptSubmit"),
        ("droid", "BeforeAgent"),
        ("agy", "PreInvocation"),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let daemon_url = closed_local_url()?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some(cli),
            Some(hook_type),
            &daemon_url,
            VALID_STDIN,
            RunGhookExtras {
                env: &[],
                args: &["--enqueue-only"],
                cwd: None,
            },
        )?;

        assert!(output.status.success(), "{cli} {hook_type}");
        let envelope = read_single_inbox_envelope(gobby_home.path())?;
        let context = envelope["input_data"]["terminal_context"]
            .as_object()
            .expect("context");
        assert_eq!(context.len(), 11, "{cli} {hook_type}");
        assert!(context["parent_pid"].as_i64().expect("parent pid") > 0);
    }

    Ok(())
}

#[test]
fn unmanaged_hook_returns_continue_without_side_effects() -> TestResult {
    for stdin in [VALID_STDIN, "not json"] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let cwd = tempfile::tempdir()?;
        let daemon_url = closed_local_url()?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some("codex"),
            Some("PreToolUse"),
            &daemon_url,
            stdin,
            RunGhookExtras {
                env: &[],
                args: &["--enqueue-only"],
                cwd: Some(cwd.path()),
            },
        )?;

        assert!(output.status.success());
        assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
        assert_stderr_empty(&output, "unmanaged hook")?;
        assert!(inbox_envelopes(gobby_home.path())?.is_empty());
        assert!(read_failure_artifacts(gobby_home.path())?.is_empty());
        assert!(!gobby_home.path().join("hooks/inbox/quarantine").exists());
    }

    Ok(())
}

#[test]
fn unmanaged_agy_skip_stdout_is_protojson_legal() -> TestResult {
    for (hook_type, expected) in [
        ("PreToolUse", serde_json::json!({"decision": "allow"})),
        ("PreInvocation", serde_json::json!({})),
        ("Stop", serde_json::json!({})),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let cwd = tempfile::tempdir()?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some("agy"),
            Some(hook_type),
            &closed_local_url()?,
            VALID_STDIN,
            RunGhookExtras {
                env: &[],
                args: &["--enqueue-only"],
                cwd: Some(cwd.path()),
            },
        )?;

        assert!(output.status.success(), "{hook_type}");
        assert_json_stdout(&output, expected.clone())?;
        assert_stderr_empty(&output, &format!("unmanaged agy {hook_type}"))?;
        assert!(
            inbox_envelopes(gobby_home.path())?.is_empty(),
            "{hook_type}"
        );
    }

    Ok(())
}

#[test]
fn agy_workspace_paths_manage_when_cwd_is_not_a_project() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let project_root = tempfile::tempdir()?;
    fs::create_dir_all(project_root.path().join(".gobby"))?;
    fs::write(
        project_root.path().join(".gobby/project.json"),
        r#"{"id":"agy-workspace-project"}"#,
    )?;
    let stdin = serde_json::json!({
        "conversationId": "probe",
        "workspacePaths": [project_root.path()],
    })
    .to_string();

    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("agy"),
        Some("PostToolUse"),
        &closed_local_url()?,
        &stdin,
        RunGhookExtras {
            env: &[],
            args: &["--enqueue-only"],
            cwd: Some(cwd.path()),
        },
    )?;

    assert!(output.status.success());
    assert_json_stdout(&output, serde_json::json!({}))?;
    let envelope = read_single_inbox_envelope(gobby_home.path())?;
    assert_eq!(envelope["source"], "agy");
    assert_eq!(
        envelope["headers"]
            .get("X-Gobby-Project-Id")
            .and_then(Value::as_str),
        Some("agy-workspace-project")
    );

    Ok(())
}

#[test]
fn unmanaged_statusline_never_emits_hook_action_json() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;

    let with_downstream = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("claude"),
        Some("statusline"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[("GOBBY_STATUSLINE_DOWNSTREAM", "printf 'MY-STATUS'")],
            args: &[],
            cwd: Some(cwd.path()),
        },
    )?;

    assert!(with_downstream.status.success());
    assert_eq!(with_downstream.stdout, b"MY-STATUS");
    assert_stderr_empty(&with_downstream, "unmanaged statusline with downstream")?;

    let without_downstream = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("claude"),
        Some("statusline"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[],
            args: &[],
            cwd: Some(cwd.path()),
        },
    )?;

    assert!(without_downstream.status.success());
    assert!(without_downstream.stdout.is_empty());
    assert_stderr_empty(
        &without_downstream,
        "unmanaged statusline without downstream",
    )?;
    let inbox = gobby_home.path().join("hooks").join("inbox");
    assert!(
        !inbox.exists()
            || std::fs::read_dir(&inbox)
                .map(|entries| entries.filter_map(Result::ok).next().is_none())
                .unwrap_or(true),
        "statusline must not construct an inbox envelope"
    );

    Ok(())
}

#[test]
fn malformed_project_markers_manage_and_fail_closed() -> TestResult {
    for marker in ["project.json", "gcode.json"] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let project_root = tempfile::tempdir()?;
        let nested = project_root.path().join("nested");
        fs::create_dir_all(project_root.path().join(".gobby"))?;
        fs::create_dir_all(&nested)?;
        fs::write(project_root.path().join(".gobby").join(marker), "{not json")?;

        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some("codex"),
            Some("SessionStart"),
            &closed_local_url()?,
            "not json",
            RunGhookExtras {
                env: &[],
                args: &[],
                cwd: Some(&nested),
            },
        )?;

        assert_eq!(output.status.code(), Some(2), "{marker}");
        assert_json_stdout(&output, serde_json::json!({}))?;
        assert!(
            gobby_home.path().join("hooks/inbox/quarantine").exists(),
            "{marker}"
        );
    }

    Ok(())
}

#[test]
fn managed_identity_evidence_enqueues_outside_project_folders() -> TestResult {
    for (env, stdin, expected_project_id) in [
        (
            vec![("GOBBY_PROJECT_ID", "environment-project")],
            VALID_STDIN,
            Some("environment-project"),
        ),
        (
            vec![("GOBBY_SESSION_ID", "managed-session")],
            VALID_STDIN,
            None,
        ),
        (
            vec![("GOBBY_AGENT_RUN_ID", "managed-run")],
            VALID_STDIN,
            None,
        ),
        (
            vec![],
            r#"{"project_id":"payload-project","session_id":"provider-session"}"#,
            Some("payload-project"),
        ),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let cwd = tempfile::tempdir()?;
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            gobby_home.path(),
            Some("codex"),
            Some("PostToolUse"),
            &closed_local_url()?,
            stdin,
            RunGhookExtras {
                env: &env,
                args: &["--enqueue-only"],
                cwd: Some(cwd.path()),
            },
        )?;

        assert!(output.status.success());
        let envelope = read_single_inbox_envelope(gobby_home.path())?;
        assert_eq!(
            envelope["headers"]
                .get("X-Gobby-Project-Id")
                .and_then(Value::as_str),
            expected_project_id
        );
    }

    Ok(())
}

#[test]
fn environment_project_id_overrides_filesystem_identity() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let project_root = tempfile::tempdir()?;
    fs::create_dir_all(project_root.path().join(".gobby"))?;
    fs::write(
        project_root.path().join(".gobby/project.json"),
        r#"{"id":"filesystem-project"}"#,
    )?;

    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PostToolUse"),
        &closed_local_url()?,
        VALID_STDIN,
        RunGhookExtras {
            env: &[("GOBBY_PROJECT_ID", "environment-project")],
            args: &["--enqueue-only"],
            cwd: Some(project_root.path()),
        },
    )?;

    assert!(output.status.success());
    let envelope = read_single_inbox_envelope(gobby_home.path())?;
    assert_eq!(
        envelope["headers"]["X-Gobby-Project-Id"],
        "environment-project"
    );

    Ok(())
}

#[test]
fn managed_hook_without_agent_run_env_omits_agent_run_header() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;
    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PostToolUse"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[],
            args: &["--enqueue-only"],
            cwd: None,
        },
    )?;

    assert!(output.status.success());
    let envelope = read_single_inbox_envelope(gobby_home.path())?;
    assert!(envelope["headers"].get("X-Gobby-Agent-Run-Id").is_none());

    Ok(())
}

#[test]
fn detached_noncritical_action_ignores_closed_stdout_pipe() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ghook"));
    command
        .arg("--gobby-owned")
        .arg("--detach")
        .args(["--cli", "codex", "--type", "PreToolUse"])
        .env("HOME", home.path())
        .env("GOBBY_HOME", gobby_home.path())
        .env("GOBBY_DAEMON_URL", daemon_url)
        .env_remove("GOBBY_HOOKS_DISABLED")
        .env_remove("GOBBY_IS_SPAWNED_AGENT")
        .env_remove("GOBBY_SHUTDOWN_HOOK_ALLOW_SECONDS")
        .env_remove("GOBBY_SOURCE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;
    drop(child.stdout.take());
    if let Some(mut child_stdin) = child.stdin.take() {
        child_stdin.write_all(VALID_STDIN.as_bytes())?;
    }
    let output = child.wait_with_output()?;

    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    assert_stderr_empty(&output, "detached closed stdout")?;

    Ok(())
}

#[test]
fn daemon_success_maps_deny_and_block_bodies() -> TestResult {
    let deny_body = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"policy"}}"#;
    let deny_response = http_ok_json(deny_body);
    let (deny_url, deny_daemon) = start_daemon(deny_response)?;
    let deny_output = run_temp_ghook("codex", "PreToolUse", &deny_url, VALID_STDIN, &[])?;
    let deny_request = join_daemon(deny_daemon)?;

    assert_eq!(deny_output.status.code(), Some(0));
    assert_json_stdout(&deny_output, serde_json::from_str(deny_body)?)?;
    assert_stderr_empty(&deny_output, "deny response")?;
    assert!(deny_request.contains("POST /api/hooks/execute HTTP/1.1"));
    assert!(deny_request.contains("\"hook_type\":\"PreToolUse\""));

    let block_body = r#"{"decision":"block","reason":"stop now"}"#;
    let block_response = http_ok_json(block_body);
    let (block_url, block_daemon) = start_daemon(block_response)?;
    let block_output = run_temp_ghook("codex", "Stop", &block_url, VALID_STDIN, &[])?;
    let block_request = join_daemon(block_daemon)?;

    assert_eq!(block_output.status.code(), Some(2));
    assert!(block_output.stdout.is_empty());
    let block_stderr = String::from_utf8(block_output.stderr)?;
    assert!(block_stderr.contains("stop now"));
    assert!(block_request.contains("\"hook_type\":\"Stop\""));

    let grok_stop_body = r#"{"decision":"block","reason":"stop grok"}"#;
    let grok_stop_response = http_ok_json(grok_stop_body);
    let (grok_stop_url, grok_stop_daemon) = start_daemon(grok_stop_response)?;
    let grok_stop_output = run_temp_ghook("grok", "stop", &grok_stop_url, VALID_STDIN, &[])?;
    let grok_stop_request = join_daemon(grok_stop_daemon)?;

    assert_eq!(grok_stop_output.status.code(), Some(0));
    assert_json_stdout(&grok_stop_output, serde_json::from_str(grok_stop_body)?)?;
    assert_stderr_empty(&grok_stop_output, "grok stop response")?;
    assert!(grok_stop_request.contains("\"hook_type\":\"stop\""));

    let grok_pre_tool_body = r#"{"decision":"block","reason":"policy"}"#;
    let grok_pre_tool_response = http_ok_json(grok_pre_tool_body);
    let (grok_pre_tool_url, grok_pre_tool_daemon) = start_daemon(grok_pre_tool_response)?;
    let grok_pre_tool_output =
        run_temp_ghook("grok", "pre_tool_use", &grok_pre_tool_url, VALID_STDIN, &[])?;
    let grok_pre_tool_request = join_daemon(grok_pre_tool_daemon)?;

    assert_eq!(grok_pre_tool_output.status.code(), Some(0));
    assert_json_stdout(
        &grok_pre_tool_output,
        serde_json::from_str(grok_pre_tool_body)?,
    )?;
    assert_stderr_empty(&grok_pre_tool_output, "grok pre_tool_use block")?;
    assert!(grok_pre_tool_request.contains("\"hook_type\":\"pre_tool_use\""));

    for hook_type in [
        "SessionStart",
        "UserPromptSubmit",
        "PreToolUse",
        "PostToolUse",
        "Stop",
    ] {
        let body = r#"{"decision":"allow","reason":"ok"}"#;
        let (agy_url, agy_daemon) = start_daemon(http_ok_json(body))?;
        let agy_output = run_temp_ghook("agy", hook_type, &agy_url, VALID_STDIN, &[])?;
        let agy_request = join_daemon(agy_daemon)?;

        assert_eq!(agy_output.status.code(), Some(0), "{hook_type}");
        assert_json_stdout(&agy_output, serde_json::from_str(body)?)?;
        assert_stderr_empty(&agy_output, "agy accepted hook")?;
        assert!(agy_request.contains("\"source\":\"agy\""), "{hook_type}");
        assert!(
            agy_request.contains(&format!("\"hook_type\":\"{hook_type}\"")),
            "{hook_type}"
        );
    }

    Ok(())
}

#[test]
fn chat_tool_ignores_project_hook_disable() -> TestResult {
    let home = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let root = project.path();
    fs::create_dir(root.join(".gobby"))?;
    fs::write(
        root.join(".gobby/project.json"),
        r#"{"id":"fixture-project","hooks_disabled":true}"#,
    )?;
    let input = serde_json::json!({
        "session_id": "fixture-chat",
        "tool_name": "fixture_tool",
        "tool_input": {},
        "workspacePaths": [root],
    })
    .to_string();

    for (cli, cwd, decision) in [
        ("agy", root, "/decision"),
        ("agy", home.path(), "/decision"),
        ("droid", root, "/hookSpecificOutput/permissionDecision"),
    ] {
        let run = |url: &str| {
            run_ghook_with_dirs_and_args(
                home.path(),
                state.path(),
                Some(cli),
                Some("PreToolUse"),
                url,
                &input,
                RunGhookExtras {
                    cwd: Some(cwd),
                    args: &[],
                    env: &[
                        ("GOBBY_WEB_CHAT_CHILD", "1"),
                        ("GOBBY_PROJECT_ID", "fixture-project"),
                    ],
                },
            )
        };
        let (url, daemon) = start_daemon(http_ok_json(
            r#"{"decision":"deny","reason":"fixture decision"}"#,
        ))?;
        let output = run(&url)?;
        assert!(output.status.success(), "{cli}");
        let answer: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            answer.pointer(decision),
            Some(&Value::from("deny")),
            "{cli}"
        );
        assert!(join_daemon(daemon)?.contains("fixture_tool"), "{cli}");

        let output = run(&closed_local_url()?)?;
        assert!(output.status.success(), "{cli}");
        let answer: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            answer.pointer(decision),
            Some(&Value::from("deny")),
            "{cli}"
        );
    }
    Ok(())
}

#[test]
fn chat_tool_remains_gated_when_project_hook_disable_changes() -> TestResult {
    let home = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let root = home.path();
    fs::create_dir(root.join(".gobby"))?;
    let marker = root.join(".gobby/project.json");
    let run = |url: &str| {
        run_ghook_with_dirs_and_args(
            root,
            state.path(),
            Some("agy"),
            Some("PreToolUse"),
            url,
            r#"{"session_id":"fixture-chat","tool_name":"fixture_tool","tool_input":{}}"#,
            RunGhookExtras {
                cwd: Some(root),
                args: &[],
                env: &[
                    ("GOBBY_WEB_CHAT_CHILD", "1"),
                    ("GOBBY_PROJECT_ID", "fixture-project"),
                ],
            },
        )
    };

    fs::write(&marker, r#"{"id":"fixture-project"}"#)?;
    let (url, daemon) = start_daemon(http_ok_json(r#"{"decision":"allow"}"#))?;
    let output = run(&url)?;
    assert!(output.status.success());
    assert_json_stdout(&output, serde_json::json!({"decision":"allow"}))?;
    assert!(join_daemon(daemon)?.contains("fixture_tool"));

    fs::write(&marker, r#"{"id":"fixture-project","hooks_disabled":true}"#)?;
    for remove_marker in [false, true] {
        if remove_marker {
            fs::remove_file(&marker)?;
        }
        let output = run(&closed_local_url()?)?;
        assert!(output.status.success());
        let answer: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(answer["decision"], "deny", "removed={remove_marker}");
    }
    Ok(())
}

#[test]
fn chat_project_hook_disable_still_applies_outside_tool_gate() -> TestResult {
    let home = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    fs::create_dir(home.path().join(".gobby"))?;
    fs::write(
        home.path().join(".gobby/project.json"),
        r#"{"id":"fixture-project","hooks_disabled":true}"#,
    )?;
    let closed = closed_local_url()?;
    for (event, env) in [
        ("PreToolUse", &[][..]),
        ("PreToolUse", &[("GOBBY_WEB_CHAT_CHILD", "0")][..]),
        ("SessionStart", &[("GOBBY_WEB_CHAT_CHILD", "1")][..]),
    ] {
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            state.path(),
            Some("agy"),
            Some(event),
            &closed,
            "not json",
            RunGhookExtras {
                cwd: Some(home.path()),
                args: &[],
                env,
            },
        )?;
        assert!(output.status.success(), "{event}");
        if event == "PreToolUse" {
            assert_json_stdout(&output, serde_json::json!({"decision":"allow"}))?;
        }
        assert_stderr_empty(&output, "project disabled outside chat tool")?;
        assert!(!state.path().join("hooks").exists(), "{event}");
    }
    Ok(())
}

#[test]
fn chat_tool_hooks_disabled_env_refuses_agy_and_preserves_droid() -> TestResult {
    let home = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let closed = closed_local_url()?;
    for cli in ["droid", "agy"] {
        let output = run_ghook_with_dirs_and_args(
            home.path(),
            state.path(),
            Some(cli),
            Some("PreToolUse"),
            &closed,
            r#"{"session_id":"fixture-chat","tool_name":"fixture_tool","tool_input":{}}"#,
            RunGhookExtras {
                cwd: Some(home.path()),
                args: &[],
                env: &[("GOBBY_WEB_CHAT_CHILD", "1"), ("GOBBY_HOOKS_DISABLED", "1")],
            },
        )?;
        assert!(output.status.success(), "{cli}");
        let answer: Value = serde_json::from_slice(&output.stdout)?;
        if cli == "agy" {
            assert_eq!(answer["decision"], "deny");
        } else {
            assert_eq!(answer, serde_json::json!({}));
        }
        assert_stderr_empty(&output, "chat tool with hooks disabled in environment")?;
        assert!(!state.path().join("hooks").exists(), "{cli}");
    }
    Ok(())
}

#[test]
fn agy_chat_pre_tool_use_denies_when_daemon_is_unavailable() -> TestResult {
    let (exit, output, ran) = run_agy_chat_gate(&closed_local_url()?)?;
    assert_eq!(exit, Some(0));
    assert_eq!(output["decision"], "deny");
    assert!(!ran);
    Ok(())
}

#[test]
fn agy_chat_pre_tool_use_denies_when_daemon_times_out() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let daemon = thread::spawn(move || -> io::Result<String> {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(40)))?;
        let request = read_http_request(&mut stream)?;
        stream.read_to_end(&mut Vec::new())?;
        Ok(request)
    });
    let (exit, output, ran) = run_agy_chat_gate(&url)?;
    assert_eq!(exit, Some(0));
    assert_eq!(output["decision"], "deny");
    assert!(!ran);
    assert!(join_daemon(daemon)?.contains("\"hook_type\":\"PreToolUse\""));
    Ok(())
}

/// The launch's own wait replaces the 30 s window, and its end still denies the tool.
#[test]
fn agy_chat_pre_tool_use_denies_at_the_launch_answer_wait() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let daemon = thread::spawn(move || -> io::Result<String> {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(40)))?;
        let request = read_http_request(&mut stream)?;
        stream.read_to_end(&mut Vec::new())?;
        Ok(request)
    });
    let started = Instant::now();
    let (exit, output, ran) =
        run_agy_chat_gate_with(&url, &[("GOBBY_HOOK_ANSWER_WAIT_SECONDS", "1")])?;
    let waited = started.elapsed();
    assert_eq!(exit, Some(0));
    assert_eq!(output["decision"], "deny");
    assert!(!ran);
    assert!(join_daemon(daemon)?.contains("\"hook_type\":\"PreToolUse\""));
    assert!(
        waited < Duration::from_secs(20),
        "ghook waited {waited:?} for a 1 s answer wait"
    );
    Ok(())
}

#[test]
fn agy_chat_pre_tool_use_denies_when_daemon_refuses() -> TestResult {
    let (url, daemon) = start_daemon(http_ok_json(
        r#"{"decision":"deny","reason":"fixture refusal"}"#,
    ))?;
    let (exit, output, ran) = run_agy_chat_gate(&url)?;
    assert_eq!(exit, Some(0));
    assert_eq!(output["decision"], "deny");
    assert_eq!(output["reason"], "fixture refusal");
    assert!(!ran);
    assert!(join_daemon(daemon)?.contains("\"hook_type\":\"PreToolUse\""));
    Ok(())
}

#[test]
fn agy_chat_pre_tool_use_allow_control_runs_the_fake_tool() -> TestResult {
    let (url, daemon) = start_daemon(http_ok_json(
        r#"{"decision":"allow","reason":"fixture allowance"}"#,
    ))?;
    let (exit, output, ran) = run_agy_chat_gate(&url)?;
    assert_eq!(exit, Some(0));
    assert_eq!(output["decision"], "allow");
    assert_eq!(output["reason"], "fixture allowance");
    assert!(ran);
    assert!(join_daemon(daemon)?.contains("\"hook_type\":\"PreToolUse\""));
    Ok(())
}

fn run_agy_chat_gate(
    daemon_url: &str,
) -> Result<(Option<i32>, Value, bool), Box<dyn std::error::Error>> {
    run_agy_chat_gate_with(daemon_url, &[])
}

fn run_agy_chat_gate_with(
    daemon_url: &str,
    extra: &[(&str, &str)],
) -> Result<(Option<i32>, Value, bool), Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let mut env = vec![
        ("GOBBY_WEB_CHAT_CHILD", "1"),
        ("GOBBY_SESSION_ID", "22222222-0000-4000-8000-000000000001"),
        ("GOBBY_PROJECT_ID", "33333333-0000-4000-8000-000000000001"),
        (
            "GOBBY_AGY_LAUNCH_NONCE",
            "ad65d6e6-a9f2-40db-b552-20e653a948d1",
        ),
    ];
    env.extend_from_slice(extra);
    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("agy"),
        Some("PreToolUse"),
        daemon_url,
        r#"{"session_id":"fixture-agy","tool_name":"fixture_tool","tool_input":{}}"#,
        RunGhookExtras {
            cwd: Some(home.path()),
            args: &[],
            env: &env,
        },
    )?;
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    let marker = home.path().join("fake-tool-ran");
    if output.status.success() && answer["decision"] != "deny" {
        fs::write(&marker, b"ran")?;
    }
    Ok((output.status.code(), answer, marker.exists()))
}

#[test]
fn daemon_post_includes_local_machine_identity() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    fs::write(gobby_home.path().join("machine_id"), "machine-client\n")?;
    let body = r#"{"continue":true}"#;
    let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;
    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PreToolUse"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::from_str(body)?)?;
    assert_stderr_empty(&output, "machine identity success")?;
    assert!(request.contains("\"machine_id\":\"machine-client\""));
    assert!(request.contains("\"os\":\""));
    assert!(!request.contains("machine_id_error"));

    Ok(())
}

#[test]
fn daemon_post_uses_bootstrap_daemon_url_when_env_url_is_empty() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let body = r#"{"continue":true}"#;
    let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;
    fs::write(
        gobby_home.path().join("bootstrap.yaml"),
        format!("daemon_url: {daemon_url}/\n"),
    )?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PreToolUse"),
        "",
        VALID_STDIN,
        &[],
    )?;
    let request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::from_str(body)?)?;
    assert_stderr_empty(&output, "bootstrap daemon_url success")?;
    assert!(request.contains("\"source\":\"codex\""));

    Ok(())
}

#[test]
fn valid_daemon_success_removes_envelope_and_writes_no_failure() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let body = r#"{"continue":true}"#;
    let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PreToolUse"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::from_str(body)?)?;
    assert_stderr_empty(&output, "valid daemon success")?;
    assert!(
        inbox_envelopes(gobby_home.path())?.is_empty(),
        "valid parsed success should remove the queued envelope"
    );
    assert!(
        read_failure_artifacts(gobby_home.path())?.is_empty(),
        "valid parsed success should not write failure diagnostics"
    );

    Ok(())
}

#[test]
fn codex_interrupt_success_and_stale_daemon_json_filter_stdout() -> TestResult {
    for (body, expected_stdout) in [
        (
            r#"{"continue":true,"decision":"block","context":"stale"}"#,
            None,
        ),
        (
            r#"{"systemMessage":"Interruption recorded","continue":false,"reason":"drop"}"#,
            Some(serde_json::json!({"systemMessage": "Interruption recorded"})),
        ),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;
        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some("codex"),
            Some("Interrupt"),
            &daemon_url,
            VALID_STDIN,
            &[],
        )?;
        let request = join_daemon(daemon)?;

        assert_eq!(output.status.code(), Some(0));
        match expected_stdout {
            Some(expected) => assert_json_stdout(&output, expected)?,
            None => assert!(output.stdout.is_empty()),
        }
        assert_stderr_empty(&output, "codex Interrupt success")?;
        assert!(request.contains("\"hook_type\":\"Interrupt\""));
        assert!(inbox_envelopes(gobby_home.path())?.is_empty());
        assert!(read_failure_artifacts(gobby_home.path())?.is_empty());
    }

    Ok(())
}

#[test]
fn daemon_success_with_invalid_json_writes_failure_and_keeps_envelope() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let (daemon_url, daemon) = start_daemon(http_ok_json("not json"))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("Interrupt"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("daemon 2xx response could not be mapped"));
    assert_eq!(
        inbox_envelopes(gobby_home.path())?.len(),
        1,
        "invalid 2xx body should retain the envelope for recovery"
    );

    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure["failure_kind"], "invalid_success_json");
    assert_eq!(failure["status_code"], 200);
    assert_eq!(failure["response_body_preview"], "not json");
    assert_eq!(failure["response_body_truncated"], false);
    assert_eq!(failure["hook_type"], "Interrupt");
    assert_eq!(failure["source"], "codex");
    assert_eq!(failure["critical"], false);
    assert!(
        failure["envelope_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );

    Ok(())
}

#[test]
fn grok_stop_block_writes_complete_json_before_removing_envelope() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let body = r#"{"continue":true,"decision":"block","reason":"Keep working","hookSpecificOutput":{"hookEventName":"Stop","additionalContext":"Run tests"}}"#;
    let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("grok"),
        Some("stop"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::from_str(body)?)?;
    assert_stderr_empty(&output, "grok stop block")?;
    assert!(inbox_envelopes(gobby_home.path())?.is_empty());

    Ok(())
}

#[test]
fn stdout_failure_leaves_no_live_tool_request_or_acknowledgment() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let body = r#"{"decision":"deny","reason":"retry","_gobby_delivery_receipt":{"receipt_id":"abc","original_envelope_id":"first","delivery_generation":1}}"#;
    let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;
    let output = run_ghook_with_closed_stdout(
        home.path(),
        gobby_home.path(),
        "grok",
        "pre_tool_use",
        &daemon_url,
        VALID_STDIN,
    )?;
    let _request = join_daemon(daemon)?;

    assert!(inbox_envelopes(gobby_home.path())?.is_empty());
    assert!(output.stderr.is_empty());

    Ok(())
}

#[test]
fn daemon_http_error_writes_failure_and_keeps_envelope_for_replay() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let body = r#"{"error":"down"}"#;
    let (daemon_url, daemon) = start_daemon(http_json_status(500, "Internal Server Error", body))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionStart"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("Hook error on critical hook 'SessionStart'"));
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);

    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure["failure_kind"], "http");
    assert_eq!(failure["status_code"], 500);
    assert_eq!(failure["response_body_preview"], body);
    assert!(
        failure["envelope_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );

    Ok(())
}

#[test]
fn daemon_retry_backpressure_continues_critical_hook_and_keeps_envelope() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let (daemon_url, daemon) = start_daemon(http_json_status(
        503,
        "Service Unavailable",
        r#"{"status":"retry"}"#,
    ))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("claude"),
        Some("session-end"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
    assert_stderr_empty(&output, "critical retry backpressure")?;
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
    assert!(read_failure_artifacts(gobby_home.path())?.is_empty());

    Ok(())
}

#[test]
fn daemon_retry_backpressure_denies_live_tool_without_enqueuing_it() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let (daemon_url, daemon) = start_daemon(http_json_status(
        503,
        "Service Unavailable",
        r#"{"status":"retry"}"#,
    ))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("droid"),
        Some("PreToolUse"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(0));
    let response: Value = serde_json::from_slice(&output.stdout)?;
    let verdict = &response["hookSpecificOutput"];
    assert_eq!(verdict["permissionDecision"], "deny");
    assert!(
        verdict["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("tool did not run")
    );
    assert!(inbox_envelopes(gobby_home.path())?.is_empty());

    Ok(())
}

#[test]
fn daemon_adapter_timeout_fails_closed_on_critical_hook() -> TestResult {
    for hook_type in ["session-start", "session-end"] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let (daemon_url, daemon) = start_daemon(http_json_status(
            503,
            "Service Unavailable",
            r#"{"status":"retry","retry_kind":"adapter_timeout"}"#,
        ))?;

        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some("claude"),
            Some(hook_type),
            &daemon_url,
            VALID_STDIN,
            &[],
        )?;
        let _request = join_daemon(daemon)?;

        assert_eq!(output.status.code(), Some(2), "{hook_type}");
        assert!(output.stdout.is_empty(), "{hook_type}");
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            stderr.contains(&format!("Hook error on critical hook '{hook_type}'")),
            "{hook_type} stderr:\n{stderr}"
        );
        assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1, "{hook_type}");
    }

    Ok(())
}

#[test]
fn daemon_adapter_timeout_agy_skip_stdout_is_protojson_legal() -> TestResult {
    for (hook_type, expected) in [
        (
            "PreToolUse",
            serde_json::json!({"reason": "Gobby timed out before checking this call. Continuing with the host's normal permissions."}),
        ),
        ("PreInvocation", serde_json::json!({})),
        ("PostInvocation", serde_json::json!({})),
        ("PostToolUse", serde_json::json!({})),
        ("Stop", serde_json::json!({})),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let (daemon_url, daemon) = start_daemon(http_json_status(
            503,
            "Service Unavailable",
            r#"{"status":"retry","retry_kind":"adapter_timeout"}"#,
        ))?;
        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some("agy"),
            Some(hook_type),
            &daemon_url,
            VALID_STDIN,
            &[],
        )?;
        let _request = join_daemon(daemon)?;
        let stdout: Value = serde_json::from_slice(&output.stdout)?;

        assert_eq!(output.status.code(), Some(0), "{hook_type}");
        assert_json_stdout(&output, expected.clone())?;
        assert_ne!(stdout, serde_json::json!({"continue": true}), "{hook_type}");
        assert_ne!(stdout.get("status"), Some(&Value::String("error".into())));
        if hook_type == "PreToolUse" {
            assert!(String::from_utf8(output.stderr)?.contains("timed out"));
        } else {
            assert_stderr_empty(&output, &format!("agy {hook_type} adapter timeout"))?;
        }
        assert_eq!(
            inbox_envelopes(gobby_home.path())?.len(),
            usize::from(hook_type != "PreToolUse"),
            "{hook_type}"
        );
        let failures = read_failure_artifacts(gobby_home.path())?;
        assert_eq!(failures.len(), 1, "{hook_type}");
        assert_eq!(failures[0]["hook_type"], hook_type);
    }

    Ok(())
}

#[test]
fn codex_interrupt_retry_timeout_and_delivery_failures_emit_no_stdout() -> TestResult {
    for (body, expected_exit, expected_failures) in [
        (r#"{"status":"retry"}"#, 0, 0),
        (r#"{"status":"retry","retry_kind":"adapter_timeout"}"#, 0, 1),
        (r#"{"error":"down"}"#, 1, 1),
    ] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let (daemon_url, daemon) =
            start_daemon(http_json_status(503, "Service Unavailable", body))?;
        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some("codex"),
            Some("Interrupt"),
            &daemon_url,
            VALID_STDIN,
            &[],
        )?;
        let _request = join_daemon(daemon)?;

        assert_eq!(output.status.code(), Some(expected_exit), "{body}");
        assert!(output.stdout.is_empty(), "{body}");
        assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1, "{body}");
        let failures = read_failure_artifacts(gobby_home.path())?;
        assert_eq!(failures.len(), expected_failures, "{body}");
        if let Some(failure) = failures.first() {
            assert_eq!(failure["hook_type"], "Interrupt");
            assert_eq!(failure["source"], "codex");
        }
    }

    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("Interrupt"),
        &closed_local_url()?,
        VALID_STDIN,
        &[],
    )?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["failure_kind"], "connect");
    assert_eq!(failures[0]["hook_type"], "Interrupt");

    Ok(())
}

#[test]
fn daemon_503_without_retry_body_still_blocks_critical_hook() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let body = r#"{"error":"unavailable"}"#;
    let (daemon_url, daemon) = start_daemon(http_json_status(503, "Service Unavailable", body))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("claude"),
        Some("session-end"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("Hook error on critical hook 'session-end'"));
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);

    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["status_code"], 503);
    assert_eq!(failures[0]["response_body_preview"], body);

    Ok(())
}

#[test]
fn daemon_503_without_retry_body_keeps_noncritical_fail_open() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let body = r#"{"error":"unavailable"}"#;
    let (daemon_url, daemon) = start_daemon(http_json_status(503, "Service Unavailable", body))?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PostToolUse"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    let _request = join_daemon(daemon)?;

    assert_eq!(output.status.code(), Some(1));
    assert_json_stdout(
        &output,
        serde_json::json!({
            "status": "error",
            "message": format!("Daemon error: {body}"),
        }),
    )?;
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);

    Ok(())
}

#[test]
fn daemon_connect_failure_writes_failure_and_keeps_envelope_for_replay() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let daemon_url = closed_local_url()?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionStart"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);

    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure["failure_kind"], "connect");
    assert_eq!(failure["status_code"], Value::Null);
    assert!(
        failure["transport_error"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );

    Ok(())
}

#[cfg(unix)]
#[test]
fn readonly_inbox_is_repaired_before_failed_post_writes_artifact() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let inbox = gobby_home.path().join("hooks").join("inbox");
    let failure_dir = inbox.join("failures");
    fs::create_dir_all(&failure_dir)?;
    fs::set_permissions(&inbox, fs::Permissions::from_mode(0o555))?;
    let daemon_url = closed_local_url()?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionStart"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    assert_eq!(fs::metadata(&inbox)?.permissions().mode() & 0o7777, 0o700);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("Daemon connection failed"), "{stderr}");

    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure["failure_kind"], "connect");
    let envelope_id = failure["envelope_id"]
        .as_str()
        .ok_or("missing envelope id")?;
    let envelope: Value =
        serde_json::from_slice(&fs::read(inbox.join(format!("{envelope_id}.json")))?)?;
    assert_eq!(envelope["hook_type"], "SessionStart");

    Ok(())
}

#[test]
fn enqueue_failure_uses_enqueue_error_as_failure_action() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let hooks_dir = gobby_home.path().join("hooks");
    fs::create_dir_all(&hooks_dir)?;
    fs::write(hooks_dir.join("inbox"), b"not a directory")?;
    let daemon_url = closed_local_url()?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionStart"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("Hook failure on critical hook 'SessionStart'"));
    assert!(stderr.contains("create_dir_all"));
    assert!(
        !stderr.contains("Daemon connection failed"),
        "enqueue failures should report the enqueue error, not mask it with direct-post failure"
    );

    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure["failure_kind"], "direct_post_after_enqueue_failure");
    assert!(
        failure["error"]
            .as_str()
            .is_some_and(|s| s.contains("enqueue failed") && s.contains("direct post failed"))
    );
    assert_eq!(failure["envelope_id"], Value::Null);

    Ok(())
}

#[cfg(unix)]
#[test]
fn owner_only_inbox_permission_failure_uses_direct_post() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let hooks = gobby_home.path().join("hooks");
    let inbox = hooks.join("inbox");
    fs::create_dir(&hooks)?;
    fs::set_permissions(&hooks, fs::Permissions::from_mode(0o555))?;
    assert_eq!(
        fs::create_dir(&inbox).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let body = r#"{"continue":true}"#;
    let (daemon_url, daemon) = start_daemon(http_ok_json(body))?;
    let result = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("PreToolUse"),
        &daemon_url,
        VALID_STDIN,
        &[],
    );
    fs::set_permissions(&hooks, fs::Permissions::from_mode(0o755))?;
    let output = result?;
    let request = join_daemon(daemon)?;
    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::from_str(body)?)?;
    assert_stderr_empty(&output, "permission failure direct post")?;
    assert!(request.contains("PreToolUse"));
    assert!(request.contains("test-session"));
    assert!(!inbox.exists(), "direct POST must succeed without an inbox");
    Ok(())
}

#[test]
fn enqueue_only_session_end_returns_without_contacting_slow_daemon() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let daemon_url = format!("http://{}", listener.local_addr()?);
    let started = Instant::now();

    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionEnd"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[],
            args: &["--enqueue-only"],
            cwd: None,
        },
    )?;

    assert!(
        started.elapsed() < Duration::from_secs(3),
        "enqueue-only exceeded the Codex SessionEnd deadline"
    );
    assert!(output.status.success());
    assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
    assert_stderr_empty(&output, "enqueue-only SessionEnd")?;
    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
    assert_eq!(read_failure_artifacts(gobby_home.path())?.len(), 0);
    assert!(
        listener
            .accept()
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock),
        "enqueue-only unexpectedly contacted the daemon"
    );

    Ok(())
}

#[test]
fn enqueue_only_failure_does_not_fall_back_to_direct_post() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let hooks_dir = gobby_home.path().join("hooks");
    fs::create_dir_all(&hooks_dir)?;
    fs::write(hooks_dir.join("inbox"), b"not a directory")?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let daemon_url = format!("http://{}", listener.local_addr()?);
    let started = Instant::now();

    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("SessionEnd"),
        &daemon_url,
        VALID_STDIN,
        RunGhookExtras {
            env: &[],
            args: &["--enqueue-only"],
            cwd: None,
        },
    )?;

    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr.clone())?;
    assert!(
        stderr.contains("critical hook 'SessionEnd'"),
        "enqueue-only failure stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("enqueue"),
        "enqueue-only failure stderr:\n{stderr}"
    );
    assert_eq!(read_failure_artifacts(gobby_home.path())?.len(), 0);
    assert!(
        listener
            .accept()
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock),
        "enqueue failure unexpectedly fell back to a direct daemon POST"
    );

    Ok(())
}

#[test]
fn planned_shutdown_stop_enqueue_only_failure_writes_diagnostic() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let hooks_dir = gobby_home.path().join("hooks");
    fs::create_dir_all(&hooks_dir)?;
    fs::write(hooks_dir.join("inbox"), b"not a directory")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
    fs::write(
        gobby_home.path().join("shutdown_intent_active.json"),
        format!(r#"{{"intent":"restart","timestamp":{now}}}"#),
    )?;

    let output = run_ghook_with_dirs_and_args(
        home.path(),
        gobby_home.path(),
        Some("claude"),
        Some("Stop"),
        &closed_local_url()?,
        VALID_STDIN,
        RunGhookExtras {
            env: &[],
            args: &["--enqueue-only"],
            cwd: None,
        },
    )?;

    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["hook_type"], "Stop");
    assert_eq!(failures[0]["failure_kind"], "enqueue");
    Ok(())
}

#[test]
fn stop_connect_failure_with_shutdown_marker_retains_envelope_and_diagnostic() -> TestResult {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
    fs::write(
        gobby_home.path().join("shutdown_intent_active.json"),
        format!(r#"{{"intent":"restart","timestamp":{now}}}"#),
    )?;
    let daemon_url = closed_local_url()?;

    let output = run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some("codex"),
        Some("Stop"),
        &daemon_url,
        VALID_STDIN,
        &[],
    )?;
    assert_eq!(output.status.code(), Some(0));
    assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
    assert_stderr_empty(&output, "planned shutdown Stop")?;

    assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
    let failures = read_failure_artifacts(gobby_home.path())?;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["failure_kind"], "connect");
    assert_eq!(failures[0]["hook_type"], "Stop");

    Ok(())
}

#[test]
fn typed_503_counts_as_unreachable() -> TestResult {
    let typed =
        r#"{"status":"unavailable","backend":{"state":"starting","target":"127.0.0.1:60888"}}"#;
    let untyped = r#"{"error":"unavailable"}"#;
    for (body, failure_kind, suppressed) in [(typed, "connect", true), (untyped, "http", false)] {
        let home = tempfile::tempdir()?;
        let gobby_home = tempfile::tempdir()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        fs::write(
            gobby_home.path().join("shutdown_intent_active.json"),
            format!(r#"{{"intent":"restart","timestamp":{now}}}"#),
        )?;
        let (daemon_url, daemon) =
            start_daemon(http_json_status(503, "Service Unavailable", body))?;

        let output = run_ghook_with_dirs(
            home.path(),
            gobby_home.path(),
            Some("codex"),
            Some("Stop"),
            &daemon_url,
            VALID_STDIN,
            &[],
        )?;
        let _request = join_daemon(daemon)?;

        if suppressed {
            assert_eq!(output.status.code(), Some(0));
            assert_json_stdout(&output, serde_json::json!({"continue": true}))?;
            assert_stderr_empty(&output, "typed 503 under a shutdown marker")?;
        } else {
            // Not suppressed: the Stop failure surfaces instead of continuing.
            assert_ne!(output.status.code(), Some(0), "{output:?}");
        }
        assert_eq!(inbox_envelopes(gobby_home.path())?.len(), 1);
        let failures = read_failure_artifacts(gobby_home.path())?;
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["failure_kind"], failure_kind);
        assert_eq!(failures[0]["status_code"], 503);
    }

    Ok(())
}

fn run_with_closed_daemon(
    cli: &str,
    hook_type: &str,
) -> Result<Output, Box<dyn std::error::Error>> {
    let daemon_url = closed_local_url()?;
    run_temp_ghook(cli, hook_type, &daemon_url, VALID_STDIN, &[])
}

fn run_temp_ghook(
    cli: &str,
    hook_type: &str,
    daemon_url: &str,
    stdin: &str,
    extra_env: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    run_ghook_with_dirs(
        home.path(),
        gobby_home.path(),
        Some(cli),
        Some(hook_type),
        daemon_url,
        stdin,
        extra_env,
    )
}

fn run_diagnose_with_dirs(
    home: &Path,
    gobby_home: &Path,
    cli: &str,
    hook_type: &str,
    daemon_url: &str,
) -> Result<Output, Box<dyn std::error::Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_ghook"))
        .arg("--diagnose")
        .args(["--cli", cli, "--type", hook_type])
        .env("HOME", home)
        .env("GOBBY_HOME", gobby_home)
        .env("GOBBY_DAEMON_URL", daemon_url)
        .env_remove("GOBBY_HOOKS_DISABLED")
        .env_remove("GOBBY_IS_SPAWNED_AGENT")
        .env_remove("GOBBY_WEB_CHAT_CHILD")
        .env_remove("GOBBY_SHUTDOWN_HOOK_ALLOW_SECONDS")
        .env_remove("GOBBY_SOURCE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    Ok(output)
}

fn run_ghook_with_dirs(
    home: &Path,
    gobby_home: &Path,
    cli: Option<&str>,
    hook_type: Option<&str>,
    daemon_url: &str,
    stdin: &str,
    extra_env: &[(&str, &str)],
) -> Result<Output, Box<dyn std::error::Error>> {
    run_ghook_with_dirs_and_args(
        home,
        gobby_home,
        cli,
        hook_type,
        daemon_url,
        stdin,
        RunGhookExtras {
            env: extra_env,
            args: &[],
            cwd: None,
        },
    )
}

fn run_ghook_with_closed_stdout(
    home: &Path,
    gobby_home: &Path,
    cli: &str,
    hook_type: &str,
    daemon_url: &str,
    stdin: &str,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ghook"))
        .arg("--gobby-owned")
        .args(["--cli", cli, "--type", hook_type])
        .env("HOME", home)
        .env("GOBBY_HOME", gobby_home)
        .env("GOBBY_DAEMON_URL", daemon_url)
        .env_remove("GOBBY_PORT")
        .env_remove("GOBBY_DAEMON_PORT")
        .env_remove("GOBBY_HOOKS_DISABLED")
        .env_remove("GOBBY_IS_SPAWNED_AGENT")
        .env_remove("GOBBY_PROJECT_ID")
        .env_remove("GOBBY_SESSION_ID")
        .env_remove("GOBBY_AGENT_RUN_ID")
        .env_remove("GOBBY_STATUSLINE_DOWNSTREAM")
        .env_remove("GOBBY_SHUTDOWN_HOOK_ALLOW_SECONDS")
        .env_remove("GOBBY_SOURCE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    drop(child.stdout.take());
    if let Some(mut child_stdin) = child.stdin.take() {
        write_stdin_allow_broken_pipe(&mut child_stdin, stdin.as_bytes())?;
    }
    Ok(child.wait_with_output()?)
}

struct RunGhookExtras<'a> {
    env: &'a [(&'a str, &'a str)],
    args: &'a [&'a str],
    cwd: Option<&'a Path>,
}

fn run_ghook_with_dirs_and_args(
    home: &Path,
    gobby_home: &Path,
    cli: Option<&str>,
    hook_type: Option<&str>,
    daemon_url: &str,
    stdin: &str,
    extras: RunGhookExtras<'_>,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ghook"));
    command
        .arg("--gobby-owned")
        .env("HOME", home)
        .env("GOBBY_HOME", gobby_home)
        .env("GOBBY_DAEMON_URL", daemon_url)
        .env_remove("GOBBY_PORT")
        .env_remove("GOBBY_DAEMON_PORT")
        .env_remove("GOBBY_HOOKS_DISABLED")
        .env_remove("GOBBY_IS_SPAWNED_AGENT")
        .env_remove("GOBBY_WEB_CHAT_CHILD")
        .env_remove("GOBBY_PROJECT_ID")
        .env_remove("GOBBY_SESSION_ID")
        .env_remove("GOBBY_AGENT_RUN_ID")
        .env_remove("GOBBY_STATUSLINE_DOWNSTREAM")
        .env_remove("GOBBY_SHUTDOWN_HOOK_ALLOW_SECONDS")
        .env_remove("GOBBY_SOURCE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = extras.cwd {
        command.current_dir(cwd);
    }
    if let Some(cli) = cli {
        command.args(["--cli", cli]);
    }
    if let Some(hook_type) = hook_type {
        command.args(["--type", hook_type]);
    }
    command.args(extras.args);
    for (key, value) in extras.env {
        command.env(key, value);
    }

    let mut child = command.spawn()?;
    if let Some(mut child_stdin) = child.stdin.take() {
        write_stdin_allow_broken_pipe(&mut child_stdin, stdin.as_bytes())?;
    }
    Ok(child.wait_with_output()?)
}

fn write_stdin_allow_broken_pipe(stdin: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    // Invalid-arg paths can exit before stdin is read; CI can win that race.
    match stdin.write_all(bytes) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error),
    }
}

fn assert_json_stdout(output: &Output, expected: Value) -> TestResult {
    let actual: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(actual, expected);
    Ok(())
}

fn assert_stderr_empty(output: &Output, context: &str) -> TestResult {
    let stderr = String::from_utf8(output.stderr.clone())?;
    assert!(stderr.is_empty(), "{context} stderr:\n{stderr}");
    Ok(())
}

fn inbox_envelopes(gobby_home: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let inbox = gobby_home.join("hooks").join("inbox");
    if !inbox.exists() {
        return Ok(Vec::new());
    }

    let mut envelopes = fs::read_dir(inbox)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect::<Vec<_>>();
    envelopes.sort();
    Ok(envelopes)
}

fn read_single_inbox_envelope(gobby_home: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    let paths = inbox_envelopes(gobby_home)?;
    assert_eq!(paths.len(), 1);
    Ok(serde_json::from_slice(&fs::read(&paths[0])?)?)
}

fn read_failure_artifacts(gobby_home: &Path) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut paths = Vec::new();
    for failure_dir in [
        gobby_home.join("hooks").join("inbox").join("failures"),
        gobby_home.join("hooks").join("failures"),
    ] {
        if failure_dir.is_dir() {
            paths.extend(
                fs::read_dir(failure_dir)?
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json")),
            );
        }
    }
    paths.sort();

    paths
        .into_iter()
        .map(|path| {
            let bytes = fs::read(path)?;
            Ok(serde_json::from_slice(&bytes)?)
        })
        .collect()
}

fn start_daemon(response: String) -> io::Result<(String, JoinHandle<io::Result<String>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept()?;
        let request = read_http_request(&mut stream)?;
        stream.write_all(response.as_bytes())?;
        Ok(request)
    });
    Ok((format!("http://{addr}"), handle))
}

fn join_daemon(handle: JoinHandle<io::Result<String>>) -> io::Result<String> {
    handle
        .join()
        .map_err(|_| io::Error::other("daemon thread panicked"))?
}

fn read_http_request(stream: &mut impl Read) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut buf = [0; 512];
    let header_end = loop {
        let read = stream.read(&mut buf)?;
        if read == 0 {
            break bytes.len();
        }
        bytes.extend_from_slice(&buf[..read]);
        if let Some(header_end) = find_header_end(&bytes) {
            break header_end;
        }
    };

    let headers = String::from_utf8_lossy(&bytes[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);

    let mut body_read = bytes.len().saturating_sub(header_end);
    while body_read < content_length {
        let read = stream.read(&mut buf)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..read]);
        body_read += read;
    }

    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn http_ok_json(body: &str) -> String {
    http_json_status(200, "OK", body).replacen(
        "Content-Type:",
        "X-Gobby-Hook-Verdict: evaluated\r\nContent-Type:",
        1,
    )
}

fn http_json_status(status: u16, reason: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn closed_local_url() -> io::Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    drop(listener);
    Ok(format!("http://{addr}"))
}
