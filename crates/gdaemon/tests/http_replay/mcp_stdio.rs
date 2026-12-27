//! Replay stdio discovery and local credential refusals through the candidate wrapper.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use gobby_core::session_credential::{SessionCredential, cli_pid_key, store};
use gobby_test_support::listeners::bind_loopback;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::common::serve_http1;

use super::corpus::{Case, Kind};
use super::differential::{Observation, RecordedTarget, spawn_listener_target};
use super::mcp_session::{
    CALL_ID, INITIALIZE_ID, call_message, initialize_message, initialized_message, replay_bearer,
    replay_key, transport, unsupported,
};
use super::normalize::Window;
use super::{DriverError, expanded, recorded_response, self_db_delta, self_side_effects, shape};

/// The wrapper's launch, exchange and exit: only a hang reaches this, however loaded the host is.
const HANG_GUARD: Duration = Duration::from_secs(60);
const LEDGER_KEY: &str = "MCP stdio gobby:list_tools";
pub(super) const BOUND_CASE: &str = "mcp_stdio_gobby_list_tools_bound";
const UNBOUND_CASE: &str = "mcp_stdio_gobby_list_tools";
const UNBOUND_MUX_CASES: &[&str] = &[
    "mux_stdio_add_mcp_server_unbound",
    "mux_stdio_remove_mcp_server_unbound",
    "mux_stdio_import_mcp_server_unbound",
];
const SESSION_ID: &str = "stdio-replay-session";
const PROJECT_ID: &str = "stdio-replay-project";
const PYTHON_UNBOUND: &str = "no session credential is bound to this CLI process; the session's SessionStart hook must run from this CLI before its MCP tools can act. A Codex TUI attached to Codex's shared app-server daemon cannot be bound to one session: relaunch it with `codex resume --no-daemon <session id>` (or `codex --no-daemon`)";
/// Python's text without its last sentence, "A Codex TUI attached to Codex's shared app-server
/// daemon cannot be bound to one session: relaunch it with ...". That is false for gmcp, which
/// binds those threads.
const RUST_UNBOUND: &str = "no session credential is bound to this CLI process; the session's SessionStart hook must run from this CLI before its MCP tools can act.";

pub(super) fn admits(case: &Case) -> bool {
    case.kind == Kind::Mcp
        && transport(case) == Some("stdio")
        && case.ledger_key.as_deref() == Some(LEDGER_KEY)
        // gmcp can resolve the parent CLI for a session binding on these platforms.
        && (case.name != BOUND_CASE || cfg!(any(target_os = "linux", target_os = "macos")))
}

/// Adapt only the approved Python refusal text to the exact native text.
/// Every other recorded field, including the JSON text block, is compared as recorded.
pub(super) fn comparison_recording(case: &Case, recording: &mut Value) {
    if !admits(case) || case.name != UNBOUND_CASE {
        return;
    }
    let python = json!({
        "success": false,
        "error_code": "session_credential_unbound",
        "error": PYTHON_UNBOUND,
    });
    if recording.pointer("/result/structuredContent") != Some(&python) {
        return;
    }
    if let Some(text) = recording.pointer_mut("/result/content/0/text")
        && text.as_str()
            == Some(
                serde_json::to_string_pretty(&python)
                    .expect("serializable error")
                    .as_str(),
            )
    {
        *text = json!(
            text.as_str()
                .expect("unbound text")
                .replace(PYTHON_UNBOUND, RUST_UNBOUND)
        );
    }
    recording["result"]["structuredContent"]["error"] = json!(RUST_UNBOUND);
}

fn candidate_binary() -> Result<PathBuf, DriverError> {
    let binary = std::env::var_os("GOBBY_TEST_GMCP_BIN").map_or_else(
        || {
            Path::new(env!("CARGO_BIN_EXE_gdaemon"))
                .with_file_name(format!("gmcp{}", std::env::consts::EXE_SUFFIX))
        },
        PathBuf::from,
    );
    if !binary.is_absolute() || !binary.is_file() {
        return Err(shape(format!(
            "candidate gmcp must be an absolute existing file: {}",
            binary.display(),
        )));
    }
    let candidate = binary.canonicalize().map_err(DriverError::Io)?;
    let installed_dir = gobby_core::gobby_home()
        .ok()
        .and_then(|home| home.join("bin").canonicalize().ok());
    if installed_dir.is_some_and(|dir| candidate.starts_with(dir)) {
        return Err(shape(
            "use a built candidate gmcp outside the installed bin directory",
        ));
    }
    Ok(candidate)
}

pub(super) async fn observe(
    case: &Case,
    window: &Window,
    backend: Option<SocketAddr>,
) -> Result<Observation, DriverError> {
    if !admits(case) {
        return Err(DriverError::Differential(unsupported(case)));
    }
    observe_gmcp(case, window, backend).await
}

async fn observe_gmcp(
    case: &Case,
    window: &Window,
    backend: Option<SocketAddr>,
) -> Result<Observation, DriverError> {
    let binary = candidate_binary()?;
    let invocation = case
        .invocation
        .as_ref()
        .ok_or_else(|| shape("missing stdio invocation"))?;
    let home = tempfile::tempdir().map_err(DriverError::Io)?;
    let bound = case.name == BOUND_CASE;
    if bound {
        write_stdio_session_binding(home.path())?;
        let project = home.path().join(".gobby");
        std::fs::create_dir(&project).map_err(DriverError::Io)?;
        std::fs::write(
            project.join("project.json"),
            json!({"id": PROJECT_ID}).to_string(),
        )
        .map_err(DriverError::Io)?;
    }
    let mut stub = None;
    let target = match backend {
        Some(addr) if addr.ip().is_loopback() => addr,
        Some(_) => return Err(shape("stdio replay requires a loopback daemon")),
        None => {
            let (target, trace) = stub_target(&expanded(recorded_response(case)?, window)).await?;
            let addr = target.addr;
            stub = Some((target, trace));
            addr
        }
    };
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_DAEMON_URL", format!("http://{target}"))
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(DriverError::Io)?;
    let refusal_trace = stub
        .as_ref()
        .filter(|_| UNBOUND_MUX_CASES.contains(&case.name.as_str()))
        .map(|(_, trace)| trace.as_ref());
    let response = timeout(HANG_GUARD, exchange(&mut child, invocation, refusal_trace))
        .await
        .unwrap_or_else(|_| Err(shape("gmcp stdio exchange or shutdown timed out")));
    if response.is_err() && child.try_wait().map_err(DriverError::Io)?.is_none() {
        child.kill().await.map_err(DriverError::Io)?;
    }
    let response = response?;
    if let Some((target, trace)) = stub {
        target.stop().await.map_err(DriverError::Io)?;
        if UNBOUND_MUX_CASES.contains(&case.name.as_str())
            && trace.http_requests.load(Ordering::Relaxed) != 1
        {
            return Err(shape("gmcp sent an HTTP request after the startup probe"));
        }
        let (hits, authenticated) = trace.counts();
        let expected = usize::from(bound);
        if (hits, authenticated) != (expected, expected) {
            return Err(shape(format!(
                "expected {expected} authenticated stdio discovery requests, got {hits} requests and {authenticated} authenticated"
            )));
        }
    }
    Ok(Observation {
        response,
        db_delta: self_db_delta(case, window)?,
        side_effects: self_side_effects(case, window)?,
    })
}

fn write_stdio_session_binding(home: &Path) -> Result<(), DriverError> {
    let record = SessionCredential {
        token: replay_key(),
        session_id: SESSION_ID.into(),
        project_id: PROJECT_ID.into(),
        provider_session_id: "stdio-replay-provider".into(),
    };
    store(home, &[cli_pid_key(std::process::id())], &record)
        .map_err(|error| shape(format!("store synthetic stdio session binding: {error}")))
}

async fn exchange(
    child: &mut Child,
    invocation: &Value,
    refusal_trace: Option<&DiscoveryTrace>,
) -> Result<Value, DriverError> {
    let mut stdin = child.stdin.take().ok_or_else(|| shape("gmcp stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| shape("gmcp stdout"))?;
    let mut lines = BufReader::new(stdout).lines();
    for (message, id) in [
        (initialize_message(), Some(INITIALIZE_ID)),
        (initialized_message(), None),
        (call_message(invocation), Some(CALL_ID)),
    ] {
        if id == Some(CALL_ID)
            && let Some(trace) = refusal_trace
        {
            trace.health_seen.notified().await;
            if trace.http_requests.load(Ordering::Relaxed) != 1 {
                return Err(shape(
                    "expected exactly one HTTP startup probe before tools/call",
                ));
            }
        }
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .map_err(DriverError::Io)?;
        if let Some(id) = id {
            let reply = loop {
                let line = lines
                    .next_line()
                    .await
                    .map_err(DriverError::Io)?
                    .ok_or_else(|| {
                        shape(format!("gmcp closed stdout before JSON-RPC reply {id}"))
                    })?;
                let value: Value = serde_json::from_str(&line)
                    .map_err(|error| shape(format!("gmcp JSON-RPC reply: {error}")))?;
                if value["id"] == id {
                    break value;
                }
                if value.get("id").is_some() {
                    return Err(shape(format!(
                        "unexpected gmcp JSON-RPC response id for {id}"
                    )));
                }
            };
            if id == CALL_ID {
                drop(stdin);
                let status = child.wait().await.map_err(DriverError::Io)?;
                return if status.success() {
                    Ok(reply)
                } else {
                    Err(shape(format!("gmcp exited with {status}")))
                };
            }
            if !reply["result"].is_object() {
                return Err(shape("gmcp did not initialize"));
            }
        }
    }
    Err(shape("no gmcp call reply"))
}

#[derive(Default)]
pub(super) struct DiscoveryTrace {
    requests: AtomicUsize,
    authenticated: AtomicUsize,
    http_requests: AtomicUsize,
    health_seen: Notify,
}

impl DiscoveryTrace {
    pub(super) fn counts(&self) -> (usize, usize) {
        (
            self.requests.load(Ordering::Relaxed),
            self.authenticated.load(Ordering::Relaxed),
        )
    }
}

pub(super) async fn stub_target(
    recording: &Value,
) -> Result<(RecordedTarget, Arc<DiscoveryTrace>), DriverError> {
    let result = recording
        .pointer("/result/structuredContent")
        .filter(|result| result.is_object())
        .ok_or_else(|| shape("missing recorded stdio discovery content"))?;
    let body = Bytes::from(result.to_string());
    let trace = Arc::new(DiscoveryTrace::default());
    let target_trace = Arc::clone(&trace);
    let bearer = replay_bearer();
    let listener = bind_loopback(0).await.map_err(DriverError::Io)?;
    let target = spawn_listener_target(listener, move |stream| {
        let body = body.clone();
        let trace = Arc::clone(&target_trace);
        let bearer = bearer.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            trace.http_requests.fetch_add(1, Ordering::Relaxed);
            let (parts, incoming) = request.into_parts();
            let header = |name| {
                parts
                    .headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
            };
            let (status, body) = match (parts.method.as_str(), parts.uri.path()) {
                ("GET", "/api/mcp/gobby-tasks/tools") => {
                    trace.requests.fetch_add(1, Ordering::Relaxed);
                    if header("authorization") == Some(bearer.as_str())
                        && header("x-gobby-session-id") == Some(SESSION_ID)
                        && header("x-gobby-project-id") == Some(PROJECT_ID)
                    {
                        trace.authenticated.fetch_add(1, Ordering::Relaxed);
                        (200, body.clone())
                    } else {
                        (401, Bytes::from_static(b"{}"))
                    }
                }
                ("GET", "/api/health") => {
                    trace.health_seen.notify_one();
                    (200, Bytes::from_static(b"{}"))
                }
                ("GET", "/api/mcp/bridge/tool-timeouts") | ("POST", "/api/mcp/bridge/ready") => {
                    (200, Bytes::from_static(b"{}"))
                }
                _ => (404, Bytes::from_static(b"{}")),
            };
            async move {
                let _ = incoming.collect().await;
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Full::new(body))
                        .expect("stdio replay stub response"),
                )
            }
        });
        serve_http1(stream, service)
    });
    Ok((target, trace))
}

#[tokio::test]
async fn mux_stdio_unbound_mutations_refuse_locally() {
    let window = super::open_window();
    let structured = json!({
        "success": false,
        "error_code": "session_credential_unbound",
        "error": RUST_UNBOUND,
    });
    let expected = json!({
        "jsonrpc": "2.0",
        "id": CALL_ID,
        "result": {
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&structured).expect("encode refusal"),
            }],
            "isError": false,
            "structuredContent": structured,
        },
    });
    for name in UNBOUND_MUX_CASES {
        let (_, case) = super::v3_case(&format!("{name}.json"));
        let observation = observe_gmcp(&case, &window, None)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(
            observation.response == expected,
            "wrong local refusal for {name}"
        );
    }
}
