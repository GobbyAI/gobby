use super::{CANCEL_PATH, CancelBinding, Dialer, Headers};
#[cfg(unix)]
use super::{CallDispatch, RequestOptions, cancelled_call};
use serde_json::json;
use std::fs;
use std::time::{Duration, Instant};
#[cfg(unix)]
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    sync::{TryLockError, mpsc},
    thread,
};

#[path = "../../tests/stub_daemon/mod.rs"]
mod stub_daemon;
use stub_daemon::{Response, StubDaemon};

fn with_managed_dialer(
    responses: Vec<Response>,
    test: impl FnOnce(&StubDaemon, &Dialer),
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("bootstrap.yaml"), "api_key: test-key\n")?;
    let server = StubDaemon::start(responses)?;
    let url = server.url();
    temp_env::with_vars(
        [
            ("GOBBY_HOME", root.path().to_str()),
            ("GOBBY_DAEMON_URL", Some(url.as_str())),
            ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None),
            ("GOBBY_MANAGED_EXECUTION_ID", None),
            ("GOBBY_AGENT_API_TOKEN", None),
            ("GOBBY_AGENT_RUN_ID", Some("test-run")),
            ("GOBBY_SESSION_ID", None),
            ("GOBBY_PROJECT_ID", None),
        ],
        || {
            let dialer = Dialer::with_context(root.path(), Default::default())?;
            test(&server, &dialer);
            Ok(())
        },
    )
}

#[test]
fn tool_timeout_uses_the_exact_override_and_caches_the_inventory() -> anyhow::Result<()> {
    with_managed_dialer(
        vec![
            runtime_config(json!({})),
            Response::json(
                200,
                json!({"success": true, "tool_timeouts": {"configured": 1.25}}),
            ),
        ],
        |server, dialer| {
            assert_eq!(
                dialer.tool_timeout("configured", None),
                Some(Duration::from_millis(1250))
            );
            let cache_lookup_started = Instant::now();
            assert_eq!(dialer.tool_timeout("unconfigured", None), None);
            server.wait_for_requests(2);
            let requests = server.requests();
            assert_eq!(requests.len(), 2);
            // The first lookup also reads the runtime config once, while the credential is valid.
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests[0].path, RUNTIME_CONFIG_PATH);
            assert_eq!(requests[1].method, "GET");
            assert_eq!(requests[1].path, "/api/mcp/bridge/tool-timeouts");
            assert!(requests[1].received_at <= cache_lookup_started);
        },
    )
}

const RUNTIME_CONFIG_PATH: &str = "/api/runtime/config";

/// The daemon's runtime config answer carrying `settings`.
fn runtime_config(settings: serde_json::Value) -> Response {
    Response::json(200, json!({"config_revision": 1, "settings": settings}))
}

#[cfg(unix)]
#[test]
fn rehandshake_waits_only_the_configured_handshake_bound() -> anyhow::Result<()> {
    // The bound is read with the first tool lookup, while the credential still works; the
    // re-handshake after an expiry then waits that bound, not a fixed one.
    let mut slow_handshake = Response::json(200, json!({}));
    slow_handshake.delay = Duration::from_secs(2);
    with_managed_dialer(
        vec![
            runtime_config(json!({"runtime_handshake_timeout_seconds": "1"})),
            Response::json(200, json!({"success": true, "tool_timeouts": {}})),
            Response::json(401, json!({})),
            Response::json(401, json!({"error_code": "capability_expired"})),
            slow_handshake,
        ],
        |_, dialer| {
            assert_eq!(dialer.tool_timeout("any", None), None);
            let started = Instant::now();
            let answer = dialer.request("GET", "/call", None, RequestOptions::default());
            assert_eq!(
                answer,
                json!({
                    "success": false,
                    "error_code": "capability_expired",
                    "error": "managed capability expired; re-handshake failed (ReadTimeout); \
                              this seat cannot refresh its Gobby access",
                })
            );
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "the re-handshake must give up at the configured 1 s"
            );
        },
    )
}

#[test]
fn cancel_call_with_expired_managed_credential_never_rehandshakes() -> anyhow::Result<()> {
    with_managed_dialer(
        vec![Response::json(
            401,
            json!({"error_code": "capability_expired"}),
        )],
        |server, dialer| {
            dialer.cancel_call(
                "cancelled-call",
                CancelBinding {
                    base: server.url(),
                    auth: Headers::from([("Authorization".into(), "Bearer test-key".into())]),
                    headers: Headers::new(),
                    thread_binding: None,
                },
            );
            let requests = server.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[0].path, CANCEL_PATH);
            assert_eq!(requests[0].headers["authorization"], "Bearer test-key");
            assert_eq!(requests[0].body, json!({"call_id": "cancelled-call"}));
        },
    )
}

/// Replaces the credential file with a pipe. Its write end arrives once a reader is inside
/// the read, which then stays there until that end is written and closed.
#[cfg(unix)]
fn gate_credential_read(home: &Path) -> anyhow::Result<mpsc::Receiver<fs::File>> {
    let path = home.join("bootstrap.yaml");
    fs::remove_file(&path)?;
    let made = std::process::Command::new("/usr/bin/mkfifo")
        .arg(&path)
        .status()?;
    anyhow::ensure!(made.success(), "create test FIFO");
    let (send, reading) = mpsc::sync_channel(1);
    thread::spawn(move || send.send(fs::OpenOptions::new().write(true).open(path).unwrap()));
    Ok(reading)
}

#[cfg(unix)]
#[test]
fn a_slow_credential_reread_never_overwrites_a_renewed_one() -> anyhow::Result<()> {
    with_managed_dialer(
        vec![
            Response::json(401, json!({"error": "unauthorized"})),
            Response::json(200, json!({"success": true})),
        ],
        |_server, dialer| {
            let renewed = Headers::from([("Authorization".into(), "Bearer renewed".into())]);
            let reading = gate_credential_read(dialer.cwd()).unwrap();
            thread::scope(|scope| {
                let call =
                    scope.spawn(|| dialer.request("POST", "/call", None, Default::default()));
                let mut pipe = reading.recv_timeout(Duration::from_secs(10)).unwrap();
                // The call is reading the old credential. A renewal that can publish now does,
                // as `rehandshake` would; otherwise it has to wait for this read to finish.
                let published = match dialer.state.try_lock() {
                    Ok(mut state) => {
                        state.auth = renewed.clone();
                        true
                    }
                    Err(TryLockError::WouldBlock) => false,
                    Err(TryLockError::Poisoned(error)) => panic!("{error}"),
                };
                pipe.write_all(b"api_key: test-key\n").unwrap();
                drop(pipe);
                assert_eq!(call.join().unwrap()["success"], true);
                if !published {
                    dialer.cached().unwrap().auth = renewed.clone();
                }
            });
            assert_eq!(
                dialer.cached().unwrap().auth,
                renewed,
                "an older reread replaced the renewed credential"
            );
        },
    )
}

#[cfg(unix)]
#[test]
fn a_call_cancelled_during_setup_does_not_publish_the_bootstrap_credential() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    let envelope = root.path().join("grant.json");
    let write = |token: &str| -> anyhow::Result<()> {
        let body = json!({"managed_api_token": token, "principal": {"execution_id": "test-run"}});
        fs::write(&envelope, body.to_string())?;
        fs::set_permissions(&envelope, fs::Permissions::from_mode(0o600))?;
        Ok(())
    };
    write("first")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    temp_env::with_vars(
        [
            ("GOBBY_HOME", root.path().to_str()),
            ("GOBBY_DAEMON_URL", Some(url.as_str())),
            ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", envelope.to_str()),
            ("GOBBY_MANAGED_EXECUTION_ID", None),
            ("GOBBY_AGENT_API_TOKEN", None),
            ("GOBBY_AGENT_RUN_ID", Some("test-run")),
            ("GOBBY_SESSION_ID", None),
            ("GOBBY_PROJECT_ID", None),
        ],
        || {
            let dialer = Dialer::with_context(root.path(), Default::default())?;
            let original = dialer.cached()?.auth.clone();
            write("rotated")?;
            let dispatch = CallDispatch::new();
            let answer = thread::scope(|scope| {
                let call = scope.spawn(|| {
                    let options = RequestOptions {
                        preflight: true,
                        dispatch: Some(&dispatch),
                        ..Default::default()
                    };
                    dialer.request("POST", "/call", None, options)
                });
                // The health check puts the call past its entry check and before its credential.
                let (send, accepted) = mpsc::sync_channel(1);
                thread::spawn(move || send.send(listener.accept()));
                let (mut health, _) = accepted.recv_timeout(Duration::from_secs(10))??;
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    health.read_exact(&mut byte)?;
                    head.push(byte[0]);
                }
                assert!(head.starts_with(b"GET /api/health "));
                assert!(dispatch.cancel().is_none(), "nothing was sent to cancel");
                health.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )?;
                anyhow::Ok(call.join().unwrap())
            })?;
            assert_eq!(answer, cancelled_call());
            assert_eq!(
                dialer.cached()?.auth,
                original,
                "a cancelled call replaced the shared credential"
            );
            Ok(())
        },
    )
}

#[cfg(unix)]
#[test]
fn a_call_cancelled_during_setup_does_not_exchange_a_thread_credential() -> anyhow::Result<()> {
    with_managed_dialer(
        vec![Response::json(
            200,
            json!({"success": true, "token": "t", "session_id": "s", "project_id": "p"}),
        )],
        |server, dialer| {
            let reading = gate_credential_read(dialer.cwd()).unwrap();
            let dispatch = CallDispatch::new();
            let binding = thread::scope(|scope| {
                let call =
                    scope.spawn(|| dialer.thread_binding(&server.url(), "thread", Some(&dispatch)));
                let mut pipe = reading.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(dispatch.cancel().is_none(), "nothing was sent to cancel");
                pipe.write_all(b"api_key: test-key\n").unwrap();
                drop(pipe);
                call.join().unwrap()
            });
            assert!(
                server.requests().is_empty(),
                "a cancelled call started a credential exchange"
            );
            assert!(binding.is_none());
            assert!(dialer.thread_credentials.lock().unwrap().is_empty());
        },
    )
}

#[test]
fn handshake_transport_failures_take_the_httpx_names() {
    use super::transport_failure;
    use ureq::ErrorKind;
    // A pending connect past its deadline is the one leg no portable loopback fixture
    // can force; the wire cases cover the rest.
    assert_eq!(
        transport_failure(ErrorKind::ConnectionFailed, true),
        "ConnectTimeout"
    );
    assert_eq!(
        transport_failure(ErrorKind::ConnectionFailed, false),
        "ConnectError"
    );
    assert_eq!(transport_failure(ErrorKind::Dns, false), "ConnectError");
    assert_eq!(transport_failure(ErrorKind::Io, true), "ReadTimeout");
    assert_eq!(
        transport_failure(ErrorKind::BadStatus, false),
        "TransportError"
    );
}
