use super::*;

pub(super) const PROVIDER_TOOL_HOOKS: [(&str, &str); 5] = [
    ("claude", "pre-tool-use"),
    ("codex", "PreToolUse"),
    ("droid", "PreToolUse"),
    ("grok", "pre_tool_use"),
    ("agy", "PreToolUse"),
];
const ADAPTER_TIMEOUT: &str = r#"{"status":"retry","retry_kind":"adapter_timeout"}"#;
const PRIVATE_INPUT: &str = "synthetic-private-tool-input";

fn stalled_tool(
    cli: &str,
    hook: &str,
    reply: Option<String>,
    marker: Option<&str>,
) -> Result<Output, Box<dyn std::error::Error>> {
    let (url, server) = match reply {
        Some(reply) => {
            let (url, server) = start_daemon(reply)?;
            (url, Some(server))
        }
        None => (closed_local_url()?, None),
    };
    let markers = marker.map(|value| ("GOBBY_IS_SPAWNED_AGENT", value));
    let input = serde_json::json!({
        "session_id": "test-session",
        "tool_name": "SyntheticTool",
        "tool_input": {"value": PRIVATE_INPUT}
    });
    let output = run_temp_ghook(cli, hook, &url, &input.to_string(), markers.as_slice())?;
    if let Some(server) = server {
        join_daemon(server)?;
    }
    Ok(output)
}

pub(super) fn assert_native_denial(output: &Output, cli: &str) -> TestResult {
    assert_eq!(output.status.code(), Some(0), "{cli}");
    let body: Value = serde_json::from_slice(&output.stdout)?;
    let reason = if cli == "agy" || cli == "grok" {
        assert_eq!(body["decision"], "deny", "{cli}");
        &body["reason"]
    } else {
        assert_eq!(
            body["hookSpecificOutput"]["permissionDecision"], "deny",
            "{cli}"
        );
        &body["hookSpecificOutput"]["permissionDecisionReason"]
    };
    let reason = reason.as_str().ok_or("missing denial reason")?;
    assert!(reason.to_ascii_lowercase().contains("retry"), "{cli}");
    assert!(!body.to_string().contains(PRIVATE_INPUT), "{cli}");
    assert_stderr_empty(output, cli)
}

#[test]
fn adapter_timeout_uses_a_native_deny_or_warns_by_spawn_marker() -> TestResult {
    for (cli, hook) in PROVIDER_TOOL_HOOKS {
        for marker in [Some("1"), Some("invalid"), Some("0"), None] {
            let reply = http_json_status(503, "Service Unavailable", ADAPTER_TIMEOUT);
            let output = stalled_tool(cli, hook, Some(reply), marker)?;
            if matches!(marker, Some("1" | "invalid")) {
                assert_native_denial(&output, cli)?;
                assert!(
                    String::from_utf8_lossy(&output.stdout).contains("timed out"),
                    "{cli}"
                );
            } else {
                assert_eq!(output.status.code(), Some(0), "{cli}");
                let body: Value = serde_json::from_slice(&output.stdout)?;
                assert!(body.to_string().contains("timed out"), "{cli}");
                assert!(!body.to_string().contains("deny"), "{cli}");
            }
        }
    }
    Ok(())
}

#[test]
fn empty_spawn_marker_denies_tool() -> TestResult {
    let reply = http_json_status(503, "Service Unavailable", ADAPTER_TIMEOUT);
    for (cli, hook) in PROVIDER_TOOL_HOOKS {
        let output = stalled_tool(cli, hook, Some(reply.clone()), Some(""))?;
        assert_native_denial(&output, cli)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn non_utf8_spawn_marker_denies_tool() -> TestResult {
    use std::os::unix::ffi::OsStrExt;

    let home = tempfile::tempdir()?;
    let gobby_home = tempfile::tempdir()?;
    let (url, server) = start_daemon(http_json_status(
        503,
        "Service Unavailable",
        ADAPTER_TIMEOUT,
    ))?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ghook"))
        .args(["--gobby-owned", "--cli=codex", "--type=PreToolUse"])
        .env_clear()
        .env("HOME", home.path())
        .env("GOBBY_HOME", gobby_home.path())
        .env("GOBBY_DAEMON_URL", url)
        .env(
            "GOBBY_IS_SPAWNED_AGENT",
            std::ffi::OsStr::from_bytes(b"\xff"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing hook stdin")?;
    write_stdin_allow_broken_pipe(&mut stdin, VALID_STDIN.as_bytes())?;
    drop(stdin);
    let output = child.wait_with_output()?;
    join_daemon(server)?;
    assert_native_denial(&output, "codex")
}

#[test]
fn connection_refusal_uses_a_native_deny_or_warns_by_spawn_marker() -> TestResult {
    for (cli, hook) in PROVIDER_TOOL_HOOKS {
        for marker in ["1", "invalid"] {
            assert_native_denial(&stalled_tool(cli, hook, None, Some(marker))?, cli)?;
        }
        let output = stalled_tool(cli, hook, None, None)?;
        assert_eq!(output.status.code(), Some(0), "{cli}");
        let body: Value = serde_json::from_slice(&output.stdout)?;
        assert!(
            body.to_string().to_ascii_lowercase().contains("daemon"),
            "{cli}"
        );
        assert!(!body.to_string().contains("deny"), "{cli}");
    }
    Ok(())
}

#[test]
fn spawned_tool_rejects_other_non_evaluated_replies() -> TestResult {
    for (cli, hook) in PROVIDER_TOOL_HOOKS {
        for reply in [
            http_json_status(
                503,
                "Service Unavailable",
                r#"{"detail":"HookManager not initialized"}"#,
            ),
            http_ok_json(""),
            http_ok_json("{"),
            http_json_status(200, "OK", r#"{"continue":true}"#),
        ] {
            assert_native_denial(&stalled_tool(cli, hook, Some(reply), Some("1"))?, cli)?;
        }
    }
    Ok(())
}

#[test]
fn live_ack_requires_evaluated_response_and_successful_provider_output() -> TestResult {
    for evaluated in [false, true] {
        let home = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = thread::spawn(move || -> io::Result<String> {
            let (mut stream, _) = listener.accept()?;
            let request = read_http_request(&mut stream)?;
            let id = request
                .lines()
                .find_map(|line| line.strip_prefix("X-Gobby-Live-Decision-Id: "))
                .ok_or_else(|| io::Error::other("missing live ID"))?;
            let carrier = format!("live-{id}");
            let body = serde_json::json!({"continue":true,"_gobby_delivery_receipt":{
                "receipt_id":"test-receipt", "original_envelope_id":carrier, "delivery_generation":1
            }})
            .to_string();
            let reply = if evaluated {
                http_ok_json(&body)
            } else {
                http_json_status(200, "OK", &body)
            };
            stream.write_all(reply.as_bytes())?;
            Ok(carrier)
        });
        let output = run_ghook_with_dirs(
            home.path(),
            state.path(),
            Some("codex"),
            Some("PreToolUse"),
            &url,
            VALID_STDIN,
            &[("GOBBY_IS_SPAWNED_AGENT", "1")],
        )?;
        let carrier = join_daemon(server)?;
        let body: Value = serde_json::from_slice(&output.stdout)?;
        if evaluated {
            assert_eq!(body, serde_json::json!({"continue":true}));
            let ack = read_single_inbox_envelope(state.path())?;
            assert_eq!(ack["kind"], "delivery-receipt");
            assert_eq!(ack["original_envelope_id"], carrier);
            assert!(
                state
                    .path()
                    .join("hooks/inbox")
                    .join(format!("{carrier}.json"))
                    .is_file()
            );
        } else {
            assert_eq!(body["hookSpecificOutput"]["permissionDecision"], "deny");
            assert!(inbox_envelopes(state.path())?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn grok_nested_only_deny_is_converted_to_native_refusal() -> TestResult {
    let body =
        r#"{"hookSpecificOutput":{"hookEventName":"pre_tool_use","permissionDecision":"deny"}}"#;
    let (url, daemon) = start_daemon(http_ok_json(body))?;
    let output = run_temp_ghook(
        "grok",
        "pre_tool_use",
        &url,
        VALID_STDIN,
        &[("GOBBY_IS_SPAWNED_AGENT", "1")],
    )?;
    join_daemon(daemon)?;
    let response: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(response["decision"], "deny");
    Ok(())
}

#[test]
fn codex_pre_tool_rule_denial_reaches_host_with_its_reason() -> TestResult {
    let denial = serde_json::json!({
        "decision": "block",
        "reason": "Rule requires a task before editing",
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": "Rule requires a task before editing"
        }
    });
    let (url, daemon) = start_daemon(http_ok_json(&denial.to_string()))?;
    let output = run_temp_ghook("codex", "PreToolUse", &url, VALID_STDIN, &[])?;
    join_daemon(daemon)?;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(serde_json::from_slice::<Value>(&output.stdout)?, denial);
    Ok(())
}

#[test]
fn malformed_marked_verdict_uses_a_native_denial() -> TestResult {
    for body in [
        r#"{"unknown":true}"#,
        r#"{"continue":"yes"}"#,
        r#"{"decision":"deny","reason":"not a native Codex tool decision"}"#,
        r#"{"decision":"block","reason":"missing native denial"}"#,
        r#"{"decision":"block","hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}"#,
        r#"{"continue":true,"hookSpecificOutput":{"hookEventName":"Stop","permissionDecision":"deny"}}"#,
        r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"invalid"}}"#,
    ] {
        let (url, daemon) = start_daemon(http_ok_json(body))?;
        let output = run_temp_ghook(
            "codex",
            "PreToolUse",
            &url,
            VALID_STDIN,
            &[("GOBBY_IS_SPAWNED_AGENT", "1")],
        )?;
        join_daemon(daemon)?;
        let native: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            native["hookSpecificOutput"]["permissionDecision"], "deny",
            "{body}"
        );
        assert!(
            native["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .is_some_and(|reason| reason.contains("did not run"))
        );
    }
    Ok(())
}

#[test]
fn stalled_listener_denies_spawned_tool() -> TestResult {
    let body = stalled_response(true, false)?;
    assert_eq!(body["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(
        body["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .is_some_and(|s| s.contains("did not run"))
    );
    Ok(())
}

#[test]
fn stalled_listener_warns_unspawned_tool() -> TestResult {
    let body = stalled_response(false, false)?;
    assert!(body.get("hookSpecificOutput").is_none());
    assert!(
        body["systemMessage"]
            .as_str()
            .is_some_and(|s| s.contains("timed out"))
    );
    Ok(())
}

#[test]
fn stalled_response_body_warns_unspawned_tool() -> TestResult {
    let body = stalled_response(false, true)?;
    assert!(body.get("hookSpecificOutput").is_none());
    assert!(
        body["systemMessage"]
            .as_str()
            .is_some_and(|s| s.contains("timed out"))
    );
    Ok(())
}

fn stalled_response(
    spawned: bool,
    after_headers: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = thread::spawn(move || -> io::Result<String> {
        let (mut stream, _) = listener.accept()?;
        let request = read_http_request(&mut stream)?;
        if after_headers {
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nX-Gobby-Hook-Verdict: evaluated\r\n\r\n{")?;
            stream.flush()?;
        }
        // Keep the connected socket open until ghook's real deadline closes it.
        let mut remaining = Vec::new();
        stream.read_to_end(&mut remaining)?;
        Ok(request)
    });
    let home = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let extra_env = if spawned {
        &[("GOBBY_IS_SPAWNED_AGENT", "1")][..]
    } else {
        &[]
    };
    let output = run_ghook_with_dirs(
        home.path(),
        state.path(),
        Some("codex"),
        Some("PreToolUse"),
        &url,
        VALID_STDIN,
        extra_env,
    )?;
    let request = join_daemon(server)?;
    assert!(request.contains("X-Gobby-Live-Decision-Id"));
    assert_eq!(output.status.code(), Some(0));
    assert!(inbox_envelopes(state.path())?.is_empty());
    Ok(serde_json::from_slice(&output.stdout)?)
}
