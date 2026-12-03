use super::{CANCEL_PATH, CancelBinding, Dialer, Headers};
use serde_json::json;
use std::fs;
use std::time::{Duration, Instant};

#[path = "../../tests/stub_daemon/mod.rs"]
mod stub_daemon;
use stub_daemon::{Response, StubDaemon};

fn with_managed_dialer(
    response: Response,
    test: impl FnOnce(&StubDaemon, &Dialer),
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("bootstrap.yaml"), "api_key: test-key\n")?;
    let server = StubDaemon::start(vec![response])?;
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
        Response::json(
            200,
            json!({"success": true, "tool_timeouts": {"configured": 1.25}}),
        ),
        |server, dialer| {
            assert_eq!(
                dialer.tool_timeout("configured", None),
                Some(Duration::from_millis(1250))
            );
            let cache_lookup_started = Instant::now();
            assert_eq!(dialer.tool_timeout("unconfigured", None), None);
            server.wait_for_requests(1);
            let requests = server.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests[0].path, "/api/mcp/bridge/tool-timeouts");
            assert!(requests[0].received_at <= cache_lookup_started);
        },
    )
}

#[test]
fn cancel_call_with_expired_managed_credential_never_rehandshakes() -> anyhow::Result<()> {
    with_managed_dialer(
        Response::json(401, json!({"error_code": "capability_expired"})),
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
