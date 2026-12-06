use crate::stub_daemon::{Response, StubDaemon, TransportFault};
use gobby_mcp::daemon::{CallDispatch, Dialer, RequestOptions};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

/// Run `test` as a managed run: these tests cover the machine-key wire contract, which
/// an unspawned client never uses. Unspawned behavior is covered in `session_binding`.
fn isolated<T>(test: impl FnOnce(&Path) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let home = tempfile::tempdir()?;
    fs::write(home.path().join("bootstrap.yaml"), "api_key: first\n")?;
    temp_env::with_vars(
        [
            ("GOBBY_HOME", home.path().to_str()),
            ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None),
            ("GOBBY_MANAGED_EXECUTION_ID", None),
            ("GOBBY_AGENT_API_TOKEN", None),
            ("GOBBY_AGENT_RUN_ID", Some("run")),
            ("GOBBY_SESSION_ID", None),
            ("GOBBY_PROJECT_ID", None),
        ],
        || test(home.path()),
    )
}

#[test]
fn request_headers_match_python_wrapper() -> anyhow::Result<()> {
    isolated(|root| {
        fs::create_dir(root.join(".gobby"))?;
        fs::write(root.join(".gobby/project.json"), r#"{"id":"caller"}"#)?;
        let server = StubDaemon::start(vec![Response::json(200, json!({"success": true}))])?;
        temp_env::with_vars(
            [
                ("GOBBY_DAEMON_URL", Some(server.url().as_str())),
                ("GOBBY_SESSION_ID", Some("seat")),
            ],
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                let result = dialer.request(
                    "POST",
                    "/test",
                    Some(&json!({"value": 1})),
                    RequestOptions {
                        project_id: Some("target"),
                        session_id: Some("body-seat"),
                        ..Default::default()
                    },
                );
                assert_eq!(result, json!({"success": true}));
                let requests = server.requests();
                assert_eq!(requests.len(), 1);
                let request = &requests[0];
                assert_eq!(request.method, "POST");
                assert_eq!(request.path, "/test");
                assert_eq!(request.body, json!({"value": 1}));
                assert_eq!(request.headers["x-gobby-mcp-wrapper-protocol-version"], "1");
                assert_eq!(request.headers["x-gobby-project-id"], "target");
                assert_eq!(request.headers["x-gobby-caller-project-id"], "caller");
                assert_eq!(request.headers["x-gobby-session-id"], "seat");
                assert_eq!(request.headers["authorization"], "Bearer first");
                assert!(!request.headers.contains_key("x-gobby-terminal-context"));
                Ok(())
            },
        )
    })
}

#[test]
fn headless_terminal_and_agent_identity_headers() -> anyhow::Result<()> {
    isolated(|root| {
        let server = StubDaemon::start((0..4).map(|_| Response::json(200, json!({}))).collect())?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(server.url()),
            || -> anyhow::Result<()> {
                let headless = Dialer::with_context(root, Default::default())?;
                headless.request(
                    "GET",
                    "/headless",
                    None,
                    RequestOptions {
                        session_id: Some("body-seat"),
                        ..Default::default()
                    },
                );
                let terminal = Dialer::with_context(
                    root,
                    json!({"gobby_terminal_id":"terminal", "unknown":1, "tty":null})
                        .as_object()
                        .unwrap()
                        .clone(),
                )?;
                terminal.request(
                    "GET",
                    "/terminal",
                    None,
                    RequestOptions {
                        session_id: Some("guess"),
                        ..Default::default()
                    },
                );
                // A proxy may precede gobby init: retry project discovery while absent.
                fs::create_dir(root.join(".gobby"))?;
                fs::write(root.join(".gobby/project.json"), r#"{"id":"initialized"}"#)?;
                headless.request("GET", "/initialized", None, Default::default());
                temp_env::with_vars(
                    [
                        ("GOBBY_AGENT_API_TOKEN", Some("agent-key")),
                        ("GOBBY_SESSION_ID", Some("  trusted-seat  ")),
                        ("GOBBY_PROJECT_ID", Some("trusted-project")),
                        ("GOBBY_AGENT_RUN_ID", Some("run")),
                        ("GOBBY_MANAGED_EXECUTION_ID", Some("execution")),
                    ],
                    || -> anyhow::Result<()> {
                        Dialer::with_context(root, Default::default())?.request(
                            "GET",
                            "/agent",
                            None,
                            RequestOptions {
                                project_id: Some("target"),
                                session_id: Some("untrusted"),
                                ..Default::default()
                            },
                        );
                        Ok(())
                    },
                )?;
                let requests = server.requests();
                assert_eq!(requests[0].headers["x-gobby-session-id"], "body-seat");
                assert!(!requests[0].headers.contains_key("x-gobby-project-id"));
                assert_eq!(requests[1].headers["x-gobby-session-id"], "guess");
                assert!(!requests[1].headers.contains_key("x-gobby-terminal-context"));
                assert_eq!(requests[2].headers["x-gobby-project-id"], "initialized");
                assert_eq!(
                    requests[2].headers["x-gobby-caller-project-id"],
                    "initialized"
                );
                assert_eq!(requests[3].headers["authorization"], "Bearer agent-key");
                assert_eq!(requests[3].headers["x-gobby-session-id"], "trusted-seat");
                assert_eq!(
                    requests[3].headers["x-gobby-caller-project-id"],
                    "trusted-project"
                );
                assert_eq!(requests[3].headers["x-gobby-project-id"], "target");
                assert_eq!(requests[3].headers["x-gobby-agent-run-id"], "run");
                assert_eq!(
                    requests[3].headers["x-gobby-managed-execution-id"],
                    "execution"
                );
                Ok(())
            },
        )
    })
}

#[test]
fn wrapper_context_matches_contract() -> anyhow::Result<()> {
    isolated(|root| {
        let server = StubDaemon::start(vec![Response::json(200, json!({"success": true}))])?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(server.url()),
            || -> anyhow::Result<()> {
                let context = json!({
                    "parent_pid": 99, "tty": "/dev/test", "term_program": "terminal",
                    "term_session_id": "native", "gobby_terminal_id": "terminal-id",
                    "gobby_pane_ref": "pane-ref"
                });
                let mut input = context.as_object().unwrap().clone();
                input.insert("unknown".into(), json!(1));
                input.insert("absent".into(), serde_json::Value::Null);
                let result = Dialer::with_context(root, input)?.request(
                    "GET",
                    "/context",
                    None,
                    Default::default(),
                );
                assert_eq!(result, json!({"success": true}));
                let requests = server.requests();
                assert_eq!(requests.len(), 1);
                assert!(!requests[0].headers.contains_key("x-gobby-session-id"));
                let sent: serde_json::Value =
                    serde_json::from_str(&requests[0].headers["x-gobby-terminal-context"])?;
                assert_eq!(sent, context);
                let contract: serde_json::Value =
                    serde_json::from_str(include_str!("../contracts/mcp_wrapper.v1.json"))?;
                let keys: std::collections::BTreeSet<_> = contract["terminal_context_keys"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|key| key.as_str().unwrap())
                    .collect();
                assert_eq!(
                    sent.as_object()
                        .unwrap()
                        .keys()
                        .map(String::as_str)
                        .collect::<std::collections::BTreeSet<_>>(),
                    keys
                );
                Ok(())
            },
        )
    })
}

#[test]
fn unauthorized_rereads_credential_and_retries_once() -> anyhow::Result<()> {
    isolated(|root| {
        let server = StubDaemon::start(vec![
            Response::json(401, json!({})),
            Response::json(200, json!({"ok":true})),
            Response::json(401, json!({})),
            Response::json(401, json!({"denied":true})),
        ])?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(server.url()),
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                fs::write(root.join("bootstrap.yaml"), "api_key: renewed\n")?;
                assert_eq!(
                    dialer.request("GET", "/retry", None, Default::default()),
                    json!({"ok":true})
                );
                let denied = dialer.request("GET", "/deny", None, Default::default());
                assert_eq!(
                    denied,
                    json!({"success":false,"error":"HTTP 401: {\"denied\":true}"})
                );
                let requests = server.requests();
                assert_eq!(requests.len(), 4);
                assert_eq!(requests[0].headers["authorization"], "Bearer first");
                for request in &requests[1..] {
                    assert_eq!(request.headers["authorization"], "Bearer renewed");
                }
                Ok(())
            },
        )
    })
}

const HANDSHAKE_PATH: &str = "/api/runtime/handshake";

fn with_expiry_responses(
    responses: Vec<Response>,
    test: impl FnOnce(&Path, &StubDaemon, &Dialer) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    with_expiry_stub(|| StubDaemon::start(responses), test)
}

fn with_expiry_stub<T>(
    start: impl FnOnce() -> anyhow::Result<StubDaemon>,
    test: impl FnOnce(&Path, &StubDaemon, &Dialer) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    isolated(|root| {
        let server = start()?;
        temp_env::with_var("GOBBY_DAEMON_URL", Some(server.url()), || {
            let dialer = Dialer::with_context(root, Default::default())?;
            fs::write(root.join("bootstrap.yaml"), "api_key: renewed\n")?;
            test(root, &server, &dialer)
        })
    })
}

fn expired() -> Response {
    Response::json(401, json!({"error_code": "capability_expired"}))
}

fn capability_expiry_blocker(detail: &str) -> Value {
    json!({
        "success": false,
        "error_code": "capability_expired",
        "error": format!("managed capability expired; {detail}; this seat cannot refresh its Gobby access"),
    })
}

#[test]
fn managed_expiry_rehandshakes_and_resends_the_original_call() -> anyhow::Result<()> {
    with_expiry_responses(
        vec![
            Response::json(401, json!({})),
            expired(),
            Response::json(200, json!({})),
            Response::json(200, json!({"success": true, "result": "recovered"})),
        ],
        |root, server, dialer| {
            fs::write(root.join("machine_id"), "managed-machine\n")?;
            fs::create_dir(root.join(".gobby"))?;
            fs::write(
                root.join(".gobby/project.json"),
                r#"{"id":"caller-project"}"#,
            )?;
            temp_env::with_vars(
                [
                    ("GOBBY_SESSION_ID", Some("managed-session")),
                    ("GOBBY_PROJECT_ID", Some("managed-project")),
                ],
                || {
                    let dispatch = CallDispatch::new();
                    let call = json!({"arguments": {"item": 42}});
                    assert_eq!(
                        dialer.request(
                            "POST",
                            "/call",
                            Some(&call),
                            RequestOptions {
                                project_id: Some("routed-project"),
                                session_id: Some("caller-session"),
                                params: &[("trace", "on")],
                                call_id: Some(dispatch.call_id()),
                                dispatch: Some(&dispatch),
                                ..RequestOptions::default()
                            },
                        ),
                        json!({"success": true, "result": "recovered"})
                    );
                    let requests = server.requests();
                    assert_eq!(requests.len(), 4);
                    assert_eq!(requests[0].headers["authorization"], "Bearer first");
                    for request in &requests[1..] {
                        assert_eq!(request.headers["authorization"], "Bearer renewed");
                    }
                    let handshake = &requests[2];
                    assert_eq!(handshake.method, "POST");
                    assert_eq!(handshake.path, HANDSHAKE_PATH);
                    assert!(!handshake.headers.contains_key("x-gobby-call-id"));
                    assert_eq!(
                        handshake.body,
                        json!({
                            "machine_id": "managed-machine",
                            "project_id": "managed-project",
                            "session_id": "managed-session",
                        })
                    );
                    for request in [&requests[0], &requests[1], &requests[3]] {
                        assert_eq!(request.method, "POST");
                        assert_eq!(request.path, "/call?trace=on");
                        assert_eq!(request.body, call);
                        assert_eq!(request.headers["x-gobby-call-id"], dispatch.call_id());
                        assert_eq!(request.headers["x-gobby-project-id"], "routed-project");
                        assert_eq!(
                            request.headers["x-gobby-caller-project-id"],
                            "caller-project"
                        );
                        assert_eq!(request.headers["x-gobby-session-id"], "caller-session");
                        assert_eq!(request.headers["x-gobby-agent-run-id"], "run");
                    }
                    Ok(())
                },
            )
        },
    )
}

#[test]
fn failed_managed_expiry_handshake_returns_the_typed_blocker() -> anyhow::Result<()> {
    for (reply, detail) in [
        (
            json!({"error_code": "handshake_denied", "code": "ignore_this"}),
            "re-handshake failed (handshake_denied)",
        ),
        (
            json!({"code": "machine_unknown"}),
            "re-handshake failed (machine_unknown)",
        ),
        (json!({}), "re-handshake failed (HTTP 403)"),
    ] {
        with_expiry_responses(
            vec![
                Response::json(401, json!({})),
                Response::json(401, json!({"code": "capability_expired"})),
                Response::json(403, reply),
            ],
            |_, server, dialer| {
                assert_eq!(
                    dialer.request("GET", "/call", None, Default::default()),
                    capability_expiry_blocker(detail)
                );
                let requests = server.requests();
                assert_eq!(requests.len(), 3);
                assert_eq!(requests[2].path, HANDSHAKE_PATH);
                Ok(())
            },
        )?;
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn managed_handshake_with_missing_envelope_returns_the_typed_blocker() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    with_expiry_responses(
        vec![
            Response::json(401, json!({})),
            expired(),
            Response {
                delay: std::time::Duration::from_millis(600),
                ..Response::json(200, json!({"success": true}))
            },
            Response::json(200, json!({"unexpected_resend": true})),
        ],
        |root, server, dialer| {
            let envelope = root.join("grant.json");
            fs::write(
                &envelope,
                serde_json::to_vec(&json!({
                    "managed_api_token": "expired",
                    "principal": {
                        "kind": "agent_run",
                        "execution_id": "run",
                        "session_id": "seat",
                        "project_id": "project",
                    },
                }))?,
            )?;
            fs::set_permissions(&envelope, fs::Permissions::from_mode(0o600))?;
            temp_env::with_var(
                "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
                envelope.to_str(),
                || {
                    let answer = std::thread::scope(|scope| -> anyhow::Result<Value> {
                        let call = scope
                            .spawn(|| dialer.request("GET", "/call", None, Default::default()));
                        server.wait_for_requests(3);
                        assert_eq!(server.requests()[2].path, HANDSHAKE_PATH);
                        fs::remove_file(&envelope)?;
                        Ok(call.join().unwrap())
                    })?;
                    assert_eq!(
                        answer,
                        capability_expiry_blocker("re-handshake failed (CredentialReloadError)")
                    );
                    let requests = server.requests();
                    assert_eq!(requests.len(), 3, "credential failure must stop the resend");
                    assert_eq!(requests[2].headers["authorization"], "Bearer expired");
                    Ok(())
                },
            )
        },
    )
}

fn expiry_transport_result(fault: TransportFault) -> anyhow::Result<(Value, Vec<String>)> {
    with_expiry_stub(
        || {
            StubDaemon::bind_with_transport_fault(
                "127.0.0.1:0".parse()?,
                vec![Response::json(401, json!({})), expired()],
                Some(fault),
            )
        },
        |_, server, dialer| {
            let answer = dialer.request("GET", "/call", None, Default::default());
            let paths = server
                .requests()
                .into_iter()
                .map(|request| request.path)
                .collect();
            Ok((answer, paths))
        },
    )
}

#[test]
fn managed_expiry_handshake_connection_refused_reports_connect_error() -> anyhow::Result<()> {
    let (answer, paths) = expiry_transport_result(TransportFault {
        refuse_connection: true,
        raw_reply: None,
    })?;
    assert_eq!(
        answer,
        capability_expiry_blocker("re-handshake failed (ConnectError)")
    );
    assert_eq!(paths, ["/call", "/call"]);
    Ok(())
}

#[test]
fn managed_expiry_handshake_without_a_reply_reports_read_timeout() -> anyhow::Result<()> {
    let (answer, paths) = expiry_transport_result(TransportFault {
        refuse_connection: false,
        raw_reply: None,
    })?;
    assert_eq!(
        answer,
        capability_expiry_blocker("re-handshake failed (ReadTimeout)")
    );
    assert_eq!(paths, ["/call", "/call", HANDSHAKE_PATH]);
    Ok(())
}

#[test]
fn managed_expiry_handshake_with_malformed_http_reports_transport_error() -> anyhow::Result<()> {
    let (answer, paths) = expiry_transport_result(TransportFault {
        refuse_connection: false,
        raw_reply: Some(b"not HTTP\r\n\r\n"),
    })?;
    assert_eq!(
        answer,
        capability_expiry_blocker("re-handshake failed (TransportError)")
    );
    assert_eq!(paths, ["/call", "/call", HANDSHAKE_PATH]);
    Ok(())
}

#[test]
fn restart_hold_never_replays_a_finished_expiry_recovery() -> anyhow::Result<()> {
    const HOLD_PATH: &str = "/api/mcp/gobby-agents/tools/send_message";
    let starting = || {
        Response::json(
            503,
            json!({"status": "unavailable", "backend": {"state": "starting"}}),
        )
    };
    with_expiry_responses(
        vec![
            Response::json(401, json!({})),
            expired(),
            Response::json(200, json!({})),
            starting(),
            // A replayed call would find a second recovery that succeeds.
            Response::json(401, json!({})),
            expired(),
            Response::json(200, json!({})),
            Response::json(200, json!({"replayed": true})),
        ],
        |root, server, dialer| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs_f64();
            fs::write(
                root.join("shutdown_intent_active.json"),
                format!(r#"{{"source":"cli_restart","intent":"restart","timestamp":{now}}}"#),
            )?;
            let answer = dialer.request("POST", HOLD_PATH, Some(&json!({})), Default::default());
            assert_eq!(answer["error_code"], "DAEMON_UNAVAILABLE", "{answer}");
            assert_eq!(
                server
                    .requests()
                    .iter()
                    .map(|request| request.path.as_str())
                    .collect::<Vec<_>>(),
                [HOLD_PATH, HOLD_PATH, HANDSHAKE_PATH, HOLD_PATH]
            );
            Ok(())
        },
    )
}

#[test]
fn persistent_managed_expiry_returns_the_typed_blocker_without_more_attempts() -> anyhow::Result<()>
{
    with_expiry_responses(
        vec![
            Response::json(401, json!({})),
            expired(),
            Response::json(200, json!({})),
            expired(),
        ],
        |root, server, dialer| {
            assert_eq!(
                dialer.request("GET", "/call", None, Default::default()),
                capability_expiry_blocker("handshake succeeded but still expired")
            );
            let requests = server.requests();
            assert_eq!(requests.len(), 4);
            assert_eq!(
                requests
                    .iter()
                    .map(|request| request.path.as_str())
                    .collect::<Vec<_>>(),
                ["/call", "/call", HANDSHAKE_PATH, "/call"]
            );
            assert_eq!(
                requests[2].body,
                json!({"machine_id": "", "project_id": "", "session_id": null})
            );
            assert!(!root.join("machine_id").exists());
            Ok(())
        },
    )
}

#[test]
fn concurrent_managed_expiries_share_the_rotated_credential() -> anyhow::Result<()> {
    use std::time::Duration;

    let first_handshake_delay = Duration::from_millis(600);
    let success = || Response::json(200, json!({"success": true}));
    with_expiry_responses(
        vec![
            Response::json(401, json!({})),
            expired(),
            Response {
                delay: first_handshake_delay,
                ..success()
            },
            Response::json(401, json!({})),
            expired(),
            success(),
            success(),
            success(),
        ],
        |root, server, dialer| {
            let (first, second) = std::thread::scope(|scope| -> anyhow::Result<_> {
                let first =
                    scope.spawn(|| dialer.request("GET", "/first", None, Default::default()));
                server.wait_for_requests(3);
                assert_eq!(server.requests()[2].path, HANDSHAKE_PATH);
                let second =
                    scope.spawn(|| dialer.request("GET", "/second", None, Default::default()));
                server.wait_for_requests(5);
                let overlap = server.requests();
                assert_eq!(overlap[4].path, "/second");
                assert_eq!(overlap[4].headers["authorization"], "Bearer renewed");
                assert!(
                    overlap[4].received_at < overlap[2].received_at + first_handshake_delay,
                    "the second expiry must precede the first handshake reply"
                );
                fs::write(root.join("bootstrap.yaml"), "api_key: rotated\n")?;
                Ok((first.join().unwrap(), second.join().unwrap()))
            })?;
            assert_eq!(first, json!({"success": true}));
            assert_eq!(second, json!({"success": true}));
            let requests = server.requests();
            let handshakes: Vec<_> = requests
                .iter()
                .filter(|request| request.path == HANDSHAKE_PATH)
                .collect();
            assert_eq!(
                handshakes.len(),
                1,
                "renewal must use the rotated credential"
            );
            assert_eq!(requests.len(), 7);
            assert_eq!(handshakes[0].headers["authorization"], "Bearer renewed");
            for path in ["/first", "/second"] {
                let attempts: Vec<_> = requests
                    .iter()
                    .filter(|request| request.path == path)
                    .collect();
                assert_eq!(attempts.len(), 3);
                assert_eq!(attempts[2].headers["authorization"], "Bearer rotated");
            }
            Ok(())
        },
    )
}

#[test]
fn conflict_and_error_statuses_match_wrapper() -> anyhow::Result<()> {
    isolated(|root| {
        let detail =
            json!({"error_code":"SESSION_REQUIRED","success":false,"message":"bind caller"});
        let server = StubDaemon::start(vec![
            Response::json(409, json!({"detail": detail})),
            Response::json(409, json!({"detail": "other"})),
            Response {
                status: 500,
                body: "plain error".into(),
                delay: Default::default(),
            },
            Response {
                status: 409,
                body: "invalid json".into(),
                delay: Default::default(),
            },
            Response::json(201, json!({"created":true})),
        ])?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(server.url()),
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                assert_eq!(
                    dialer.request("GET", "/session", None, Default::default()),
                    detail
                );
                for expected in [
                    "HTTP 409: {\"detail\":\"other\"}",
                    "HTTP 500: plain error",
                    "HTTP 409: invalid json",
                    "HTTP 201: {\"created\":true}",
                ] {
                    assert_eq!(
                        dialer.request("GET", "/error", None, Default::default()),
                        json!({"success":false,"error":expected})
                    );
                }
                Ok(())
            },
        )
    })
}

#[test]
fn unavailable_and_timeout_results_are_typed() -> anyhow::Result<()> {
    isolated(|root| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        drop(listener);
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(format!("http://{address}")),
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                let result = dialer.request("GET", "/refused", None, Default::default());
                assert_eq!(result["error_code"], "DAEMON_UNAVAILABLE");
                assert_eq!(
                    result["error"],
                    format!(
                        "Gobby daemon HTTP control plane is unavailable at localhost:{}: connection failed. Check `gobby status` or restart with `gobby restart --verbose`.",
                        address.port()
                    )
                );
                Ok(())
            },
        )?;
        let server = StubDaemon::start(vec![
            Response::json(
                503,
                json!({"status":"unavailable", "backend":{"state":"stopped", "target":"python"}}),
            ),
            Response::json(503, json!({"ordinary":"error"})),
            Response {
                status: 200,
                body: "{}".into(),
                delay: std::time::Duration::from_millis(150),
            },
        ])?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(server.url()),
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                let unavailable = dialer.request("GET", "/unavailable", None, Default::default());
                assert_eq!(unavailable["error_code"], "DAEMON_UNAVAILABLE");
                assert!(
                    unavailable["error"]
                        .as_str()
                        .unwrap()
                        .contains("backend stopped")
                );
                assert_eq!(
                    dialer.request("GET", "/ordinary", None, Default::default()),
                    json!({"success":false,"error":"HTTP 503: {\"ordinary\":\"error\"}"})
                );
                let timeout = dialer.request(
                    "POST",
                    "/api/mcp/gobby-agents/tools/spawn_agent/",
                    Some(&json!({})),
                    RequestOptions {
                        timeout: std::time::Duration::from_millis(30),
                        ..Default::default()
                    },
                );
                assert_eq!(timeout["error_code"], "REQUEST_TIMEOUT");
                assert_eq!(
                    timeout["error"],
                    "Gobby daemon request timed out after 0.03s while calling /api/mcp/gobby-agents/tools/spawn_agent/. Retry spawn_agent with the same task_id to recover the accepted run, or call list_running_agents with that task_id."
                );
                Ok(())
            },
        )
    })
}

#[test]
fn dialer_survives_daemon_restart() -> anyhow::Result<()> {
    isolated(|root| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        drop(listener);
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(format!("http://{address}")),
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                let options = || RequestOptions {
                    preflight: true,
                    ..Default::default()
                };
                assert_eq!(
                    dialer.request("GET", "/before", None, options())["error_code"],
                    "DAEMON_UNAVAILABLE"
                );
                {
                    let server = StubDaemon::bind(
                        address,
                        (0..3)
                            .map(|_| Response::json(200, json!({"ok":true})))
                            .collect(),
                    )?;
                    assert_eq!(
                        dialer.request("GET", "/one", None, options()),
                        json!({"ok":true})
                    );
                    assert_eq!(
                        dialer.request("GET", "/two", None, options()),
                        json!({"ok":true})
                    );
                    let requests = server.requests();
                    assert_eq!(
                        requests.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
                        ["/api/health", "/one", "/two"]
                    );
                }
                assert_eq!(
                    dialer.request("GET", "/down", None, options())["error_code"],
                    "DAEMON_UNAVAILABLE"
                );
                let server = StubDaemon::bind(
                    address,
                    (0..2)
                        .map(|_| Response::json(200, json!({"restarted":true})))
                        .collect(),
                )?;
                assert_eq!(
                    dialer.request("GET", "/after", None, options()),
                    json!({"restarted":true})
                );
                assert_eq!(server.requests()[0].path, "/api/health");
                Ok(())
            },
        )
    })
}

#[test]
#[cfg(unix)]
fn managed_envelope_credential_is_reread_per_request() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    isolated(|root| {
        let envelope = root.join("grant.json");
        let write = |token: &str| -> anyhow::Result<()> {
            fs::write(
                &envelope,
                serde_json::to_vec(
                    &json!({"managed_api_token":token,"principal":{"kind":"agent_run","execution_id":"run","session_id":"seat","project_id":"project"}}),
                )?,
            )?;
            fs::set_permissions(&envelope, fs::Permissions::from_mode(0o600))?;
            Ok(())
        };
        write("first")?;
        let server = StubDaemon::start((0..2).map(|_| Response::json(200, json!({}))).collect())?;
        temp_env::with_vars(
            [
                ("GOBBY_DAEMON_URL", Some(server.url().as_str())),
                ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", envelope.to_str()),
                ("GOBBY_AGENT_RUN_ID", Some("run")),
                ("GOBBY_SESSION_ID", Some("seat")),
                ("GOBBY_PROJECT_ID", Some("project")),
            ],
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                assert_eq!(
                    dialer.request("GET", "/first", None, Default::default()),
                    json!({})
                );
                write("renewed")?;
                assert_eq!(
                    dialer.request("GET", "/renewed", None, Default::default()),
                    json!({})
                );
                let requests = server.requests();
                assert_eq!(requests[0].headers["authorization"], "Bearer first");
                assert_eq!(requests[1].headers["authorization"], "Bearer renewed");
                assert_eq!(requests[1].headers["x-gobby-caller-project-id"], "project");
                fs::remove_file(&envelope)?;
                assert_eq!(
                    dialer.request("GET", "/missing", None, Default::default())["success"],
                    false
                );
                assert_eq!(
                    server.requests().len(),
                    2,
                    "must not send a cached capability after envelope removal"
                );
                Ok(())
            },
        )
    })
}

#[test]
fn managed_credential_is_cached_until_unauthorized() -> anyhow::Result<()> {
    isolated(|root| {
        let server = StubDaemon::start((0..2).map(|_| Response::json(200, json!({}))).collect())?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(server.url()),
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                fs::write(root.join("bootstrap.yaml"), "api_key: changed\n")?;
                dialer.request("GET", "/first", None, Default::default());
                dialer.request("GET", "/second", None, Default::default());
                assert!(
                    server
                        .requests()
                        .iter()
                        .all(|request| request.headers["authorization"] == "Bearer first")
                );
                assert_eq!(server.requests().len(), 2);
                Ok(())
            },
        )
    })
}

#[test]
fn requests_do_not_hold_a_global_io_lock() -> anyhow::Result<()> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    isolated(|root| {
        let server = StubDaemon::start(vec![
            Response {
                status: 200,
                body: "{\"slow\":true}".into(),
                delay: Duration::from_millis(600),
            },
            Response::json(200, json!({"fast":true})),
        ])?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(server.url()),
            || -> anyhow::Result<()> {
                let dialer = Arc::new(Dialer::with_context(root, Default::default())?);
                let slow = dialer.clone();
                let worker = std::thread::spawn(move || {
                    slow.request("GET", "/slow", None, Default::default())
                });
                server.wait_for_requests(1);
                let started = Instant::now();
                assert_eq!(
                    dialer.request("GET", "/fast", None, Default::default()),
                    json!({"fast":true})
                );
                assert!(
                    started.elapsed() < Duration::from_millis(400),
                    "fast request waited for slow I/O"
                );
                assert_eq!(worker.join().unwrap(), json!({"slow":true}));
                Ok(())
            },
        )
    })
}

#[test]
fn endpoint_changes_and_query_parameters_are_followed() -> anyhow::Result<()> {
    isolated(|root| {
        let first = StubDaemon::start(vec![Response::json(200, json!({"first":true}))])?;
        let second = StubDaemon::start(vec![Response::json(200, json!({"second":true}))])?;
        temp_env::with_var(
            "GOBBY_DAEMON_URL",
            Some(first.url()),
            || -> anyhow::Result<()> {
                let dialer = Dialer::with_context(root, Default::default())?;
                assert_eq!(
                    dialer.request("GET", "/first", None, Default::default()),
                    json!({"first":true})
                );
                temp_env::with_var("GOBBY_DAEMON_URL", Some(second.url()), || {
                    assert_eq!(
                        dialer.request(
                            "GET",
                            "/second",
                            None,
                            RequestOptions {
                                params: &[("intent", "a b&c")],
                                ..Default::default()
                            }
                        ),
                        json!({"second":true})
                    );
                });
                assert_eq!(first.requests().len(), 1);
                assert_eq!(second.requests()[0].path, "/second?intent=a+b%26c");
                Ok(())
            },
        )
    })
}
