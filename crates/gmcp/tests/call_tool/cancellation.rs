use std::future::{Future, Ready, pending, poll_fn, ready};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::pin::{Pin, pin};
#[cfg(unix)]
use std::process::Command;
use std::sync::{
    Arc,
    mpsc::{self, RecvTimeoutError},
};
use std::task::Poll;
use std::thread::{self, JoinHandle};

#[cfg(unix)]
use anyhow::ensure;
use anyhow::{Context, Result};
use gobby_mcp::{call_tool, daemon::Dialer};
use serde_json::{Value, json};
use tokio::{
    runtime::{Builder, Runtime},
    sync::oneshot,
};

use super::{Client, RESPONSE_TIMEOUT, read_http};

const CALL: &str = "/api/mcp/test-server/tools/echo";
const WAIT: &str = "/api/mcp/tools/call";
const CANCEL: &str = "/api/mcp/tools/cancel";
const INVENTORY: &str = "/api/mcp/bridge/tool-timeouts";
const STOP: &str = "/fixture-stop";

struct Pending {
    path: String,
    headers: String,
    body: Value,
    stream: TcpStream,
}

impl Pending {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn answer(mut self, status: u16, body: Value) -> Result<()> {
        let body = body.to_string();
        write!(
            self.stream,
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )?;
        Ok(())
    }

    fn succeed(self) -> Result<()> {
        self.answer(200, json!({"success":true,"result":{"echo":true}}))
    }
}

struct Daemon {
    addr: SocketAddr,
    requests: mpsc::Receiver<Pending>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Daemon {
    fn start() -> Result<Self> {
        Self::start_with_inventory(false)
    }

    fn start_with_inventory(hold_inventory: bool) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let (send, requests) = mpsc::channel();
        let worker = thread::spawn(move || -> Result<()> {
            for stream in listener.incoming() {
                let mut stream = stream?;
                let (path, headers, body) = read_http(&mut stream)?;
                let pending = Pending {
                    path,
                    headers,
                    body,
                    stream,
                };
                match pending.path.as_str() {
                    STOP => return Ok(()),
                    "/api/health" => pending.answer(200, json!({"status":"healthy"}))?,
                    "/api/runtime/config" => {
                        pending.answer(200, json!({"config_revision":1,"settings":{}}))?;
                    }
                    INVENTORY if !hold_inventory => {
                        pending.answer(200, json!({"success":true,"tool_timeouts":{}}))?;
                    }
                    _ => {
                        if send.send(pending).is_err() {
                            return Ok(());
                        }
                    }
                }
            }
            Ok(())
        });
        Ok(Self {
            addr,
            requests,
            worker: Some(worker),
        })
    }

    fn recv(&self, expected: &str) -> Result<Pending> {
        self.recv_request("post ", expected)
    }

    fn recv_inventory(&self) -> Result<Pending> {
        let request = self.recv_request("get ", INVENTORY)?;
        assert_eq!(request.header("x-gobby-call-id"), None);
        Ok(request)
    }

    fn recv_request(&self, method: &str, expected: &str) -> Result<Pending> {
        let request = self
            .requests
            .recv_timeout(RESPONSE_TIMEOUT)
            .with_context(|| format!("expected daemon request {expected} did not arrive"))?;
        assert_eq!(request.path, expected);
        assert!(request.headers.starts_with(method));
        Ok(request)
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            let signal = TcpStream::connect(self.addr).and_then(|mut stream| {
                write!(stream, "GET {STOP} HTTP/1.1\r\nHost: localhost\r\n\r\n")
            });
            worker.join().expect("fixture daemon thread")?;
            signal?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.stop()?;
        if let Ok(unexpected) = self.requests.try_recv() {
            anyhow::bail!("unexpected daemon request {}", unexpected.path);
        }
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn start(daemon: &Daemon, home: &Path) -> Result<Client> {
    std::fs::create_dir(home.join(".gobby"))?;
    std::fs::write(
        home.join(".gobby/project.json"),
        r#"{"id":"caller-project"}"#,
    )?;
    initialize(Client::start(&format!("http://{}", daemon.addr), home)?)
}

fn initialize(mut client: Client) -> Result<Client> {
    client.send(json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"cancel-test","version":"0"}
        }
    }))?;
    assert_eq!(client.next()?["id"], 1);
    client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
    Ok(client)
}

fn call(client: &mut Client, id: u64, guarded: bool) -> Result<()> {
    let (server, tool, arguments) = if guarded {
        ("gobby-agents", "wait_for_output", json!({"timeout":30}))
    } else {
        ("test-server", "echo", json!({"id":id}))
    };
    send_call(
        client,
        id,
        server,
        tool,
        arguments,
        json!({"progressToken":id}),
    )
}

fn send_call(
    client: &mut Client,
    id: u64,
    server: &str,
    tool: &str,
    arguments: Value,
    meta: Value,
) -> Result<()> {
    client.send(json!({
        "jsonrpc":"2.0", "id":id, "method":"tools/call",
        "params":{"name":"call_tool","_meta":meta,"arguments":{
            "server_name":server,"tool_name":tool,"arguments":arguments,
            "session_id":"#caller","project_id":"target-project","preflight_enabled":false
        }}
    }))
}

fn cancel(client: &mut Client, id: u64) -> Result<()> {
    client.send(json!({
        "jsonrpc":"2.0", "method":"notifications/cancelled",
        "params":{"requestId":id,"reason":"client ended wait"}
    }))
}

fn response(client: &Client, id: u64) -> Result<()> {
    let reply = client.next()?;
    assert_eq!(
        reply["id"], id,
        "the next response belongs to the active request"
    );
    assert_eq!(reply["result"]["structuredContent"]["result"]["echo"], true);
    Ok(())
}

fn clean_eof(mut client: Client) -> Result<()> {
    drop(client.stdin.take());
    match client.messages.recv_timeout(RESPONSE_TIMEOUT) {
        Err(RecvTimeoutError::Disconnected) => (),
        Err(RecvTimeoutError::Timeout) => anyhow::bail!("gmcp did not close stdout"),
        Ok(reply) => anyhow::bail!("unexpected JSON-RPC output before EOF: {reply}"),
    }
    assert!(client.child.wait()?.success(), "gmcp exits cleanly");
    Ok(())
}

fn check_call_id(request: &Pending) -> &str {
    let id = request.header("x-gobby-call-id").expect("original call ID");
    let groups: Vec<_> = id.split('-').collect();
    assert_eq!(
        groups.iter().map(|group| group.len()).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12]
    );
    assert!(
        groups
            .iter()
            .all(|group| group.bytes().all(|byte| byte.is_ascii_hexdigit()))
    );
    assert!(groups[2].starts_with('4'), "version-four UUID");
    assert!(
        groups[3].starts_with(['8', '9', 'a', 'b']),
        "RFC UUID variant"
    );
    id
}

fn check_cancellation(original: &Pending, cancelled: &Pending) {
    let id = check_call_id(original);
    assert_eq!(cancelled.body, json!({"call_id":id}));
    for (name, expected) in [
        ("authorization", "bearer test"),
        ("x-gobby-caller-project-id", "caller-project"),
        ("x-gobby-project-id", "target-project"),
        ("x-gobby-session-id", "#caller"),
        ("x-gobby-agent-run-id", "run"),
    ] {
        assert_eq!(original.header(name), Some(expected), "{name} on original");
        assert_eq!(cancelled.header(name), Some(expected), "{name} on cancel");
    }
}

#[test]
fn cancelled_call_does_not_start_inventory_while_waiting_for_the_lookup_lock() -> Result<()> {
    with_inventory_control(|daemon, runtime, dialer| {
        let mut other = pin!(direct_call(Arc::clone(&dialer), 1, pending()));
        start_waiting(&runtime, other.as_mut());
        let inventory = daemon.recv_inventory()?;

        // The call polls its blocking worker first, but the other lookup holds the lock.
        let cancelled = runtime.block_on(direct_call(dialer, 2, ready(())));
        assert_eq!(cancelled, cancelled_reply());
        inventory.answer(200, json!({"success": false}))?;

        let target = daemon.recv(CALL)?;
        assert_eq!(target.body, json!({"id": 1}));
        target.succeed()?;
        assert_eq!(runtime.block_on(other)["success"], true);
        Ok(())
    })
}

#[test]
fn cancelled_call_does_not_retry_inventory_after_unauthorized() -> Result<()> {
    assert_eq!(cancel_in_flight_inventory(false)?, cancelled_reply());
    Ok(())
}

#[test]
fn cancelled_call_does_not_renew_credentials_after_inventory_retry_expires() -> Result<()> {
    assert_eq!(cancel_in_flight_inventory(true)?, cancelled_reply());
    Ok(())
}

#[test]
fn cancelled_call_does_not_replace_cached_credential_after_inventory_unauthorized() -> Result<()> {
    with_inventory_control(|daemon, runtime, dialer| {
        let (cancel, cancelled) = oneshot::channel();
        let mut call = pin!(direct_call(Arc::clone(&dialer), 1, async {
            cancelled.await.unwrap()
        }));
        start_waiting(&runtime, call.as_mut());
        let inventory = daemon.recv_inventory()?;
        let original = inventory.header("authorization").map(str::to_owned);
        assert_eq!(original.as_deref(), Some("bearer fixture-token"));

        cancel.send(()).expect("call is waiting for inventory");
        assert_eq!(runtime.block_on(call), cancelled_reply());
        temp_env::with_var(
            "GOBBY_AGENT_API_TOKEN",
            Some("rotated-fixture-token"),
            || {
                inventory.answer(401, json!({"error": "unauthorized"}))?;
                // Keep the rotated token visible until the cancelled blocking lookup has exited.
                drop(runtime);
                Ok::<(), anyhow::Error>(())
            },
        )?;

        thread::scope(|scope| {
            let next = scope.spawn(|| dialer.request("POST", CALL, None, Default::default()));
            let target = daemon.recv(CALL)?;
            let actual = target.header("authorization").map(str::to_owned);
            target.succeed()?;
            assert_eq!(
                next.join().expect("uncancelled direct request")["success"],
                true
            );
            assert_eq!(actual, original, "cancelled lookup replaced shared auth");
            Ok(())
        })
    })
}

fn cancel_in_flight_inventory(retry_first: bool) -> Result<Value> {
    with_inventory_control(|daemon, runtime, dialer| {
        let (cancel, cancelled) = oneshot::channel();
        let mut call = pin!(direct_call(dialer, 1, async { cancelled.await.unwrap() }));
        start_waiting(&runtime, call.as_mut());
        let first = daemon.recv_inventory()?;
        let (pending, answer) = if retry_first {
            first.answer(401, json!({"error": "unauthorized"}))?;
            (
                daemon.recv_inventory()?,
                json!({"error_code": "capability_expired"}),
            )
        } else {
            (first, json!({"error": "unauthorized"}))
        };

        cancel.send(()).expect("call is waiting for inventory");
        let reply = runtime.block_on(call);
        pending.answer(401, answer)?;
        Ok(reply)
    })
}

fn with_inventory_control<T>(
    run: impl FnOnce(&Daemon, Runtime, Arc<Dialer>) -> Result<T>,
) -> Result<T> {
    let daemon = Daemon::start_with_inventory(true)?;
    let home = tempfile::tempdir()?;
    let url = format!("http://{}", daemon.addr);
    temp_env::with_vars(
        [
            ("GOBBY_DAEMON_URL", Some(url.as_str())),
            ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", None),
            ("GOBBY_MANAGED_EXECUTION_ID", Some("fixture-execution")),
            ("GOBBY_AGENT_RUN_ID", Some("fixture-run")),
            ("GOBBY_AGENT_API_TOKEN", Some("fixture-token")),
        ],
        || {
            let runtime = Builder::new_current_thread().enable_time().build()?;
            let dialer = Arc::new(Dialer::with_context(home.path(), Default::default())?);
            // Hand over the runtime so workers join before checking the remaining requests.
            let outcome = run(&daemon, runtime, dialer)?;
            daemon.finish()?;
            Ok(outcome)
        },
    )
}

fn start_waiting(runtime: &Runtime, mut call: Pin<&mut impl Future>) {
    runtime.block_on(poll_fn(|cx| {
        assert!(call.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    }));
}

async fn direct_call(dialer: Arc<Dialer>, id: u64, cancelled: impl Future<Output = ()>) -> Value {
    call_tool::call(
        dialer,
        json!({"server_name": "test-server", "tool_name": "echo", "arguments": {"id": id}}),
        None::<fn(Value) -> Ready<()>>,
        None,
        cancelled,
    )
    .await
}

fn cancelled_reply() -> Value {
    json!({"success": false, "error": "the client cancelled this call"})
}

#[test]
fn client_cancel_posts_daemon_cancel() -> Result<()> {
    let daemon = Daemon::start()?;
    let home = tempfile::tempdir()?;
    let mut client = start(&daemon, home.path())?;
    call(&mut client, 2, true)?;
    let original = daemon.recv(WAIT)?;
    call(&mut client, 3, false)?;
    let overlap = daemon.recv(CALL)?;

    // The daemon keeps both calls parked until the cancellation arrives.
    assert!(matches!(
        client.messages.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    cancel(&mut client, 2)?;
    let cancelled = daemon.recv(CANCEL)?;
    check_cancellation(&original, &cancelled);
    assert_ne!(check_call_id(&original), check_call_id(&overlap));
    cancel(&mut client, 2)?;

    // Hold the cancel answer and the original answer while the other call completes.
    overlap.succeed()?;
    response(&client, 3)?;
    cancelled.answer(200, json!({"cancelled":true}))?;
    original.succeed()?;
    clean_eof(client)?;
    daemon.finish()
}

fn cancels_ordinary_call_once(status: u16) -> Result<String> {
    let daemon = Daemon::start()?;
    let home = tempfile::tempdir()?;
    let mut client = start(&daemon, home.path())?;
    call(&mut client, 2, false)?;
    let original = daemon.recv(CALL)?;
    cancel(&mut client, 2)?;
    let cancelled = daemon.recv(CANCEL)?;
    check_cancellation(&original, &cancelled);
    std::fs::write(home.path().join("bootstrap.yaml"), "api_key: changed\n")?;
    cancelled.answer(status, json!({"error":"fixture refusal"}))?;
    original.succeed()?;
    call(&mut client, 3, false)?;
    let unrelated = daemon.recv(CALL)?;
    let auth = unrelated
        .header("authorization")
        .context("unrelated call authorization")?
        .to_owned();
    unrelated.succeed()?;
    response(&client, 3)?;
    clean_eof(client)?;
    daemon.finish()?;
    Ok(auth)
}

#[test]
fn client_cancel_does_not_retry_a_missing_cancel_route() -> Result<()> {
    assert_eq!(cancels_ordinary_call_once(404)?, "bearer test");
    Ok(())
}

#[test]
fn client_cancel_does_not_refresh_a_rejected_cancel() -> Result<()> {
    assert_eq!(cancels_ordinary_call_once(401)?, "bearer test");
    Ok(())
}

#[test]
fn completed_calls_and_late_cancellation_send_no_daemon_cancel() -> Result<()> {
    let daemon = Daemon::start()?;
    let home = tempfile::tempdir()?;
    let mut client = start(&daemon, home.path())?;
    call(&mut client, 2, false)?;
    daemon.recv(CALL)?.succeed()?;
    response(&client, 2)?;
    cancel(&mut client, 2)?;
    call(&mut client, 3, false)?;
    daemon.recv(CALL)?.succeed()?;
    response(&client, 3)?;
    clean_eof(client)?;
    daemon.finish()
}

#[test]
fn a_normal_wait_guard_expiry_sends_no_daemon_cancel() -> Result<()> {
    let daemon = Daemon::start()?;
    let home = tempfile::tempdir()?;
    let mut client = start(&daemon, home.path())?;
    send_call(
        &mut client,
        2,
        "gobby-agents",
        "wait_for_output",
        json!({"timeout":1}),
        json!({"progressToken":2}),
    )?;
    let original = daemon.recv(WAIT)?;
    let guarded = client.next()?;
    assert_eq!(guarded["id"], 2);
    assert_eq!(
        guarded["result"]["structuredContent"]["background_call_continues"],
        true
    );
    original.succeed()?;
    clean_eof(client)?;
    daemon.finish()
}

/// Signal when the wrapper has opened the FIFO, then hold the read until the
/// test writes the file contents. Both fixtures use only their temporary home.
#[cfg(unix)]
fn gate_file_read(path: &Path) -> Result<mpsc::Receiver<std::io::Result<std::fs::File>>> {
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    ensure!(
        Command::new("/usr/bin/mkfifo")
            .arg(path)
            .status()?
            .success(),
        "create test FIFO"
    );
    let path = path.to_owned();
    let (send, opened) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let _ = send.send(std::fs::OpenOptions::new().write(true).open(path));
    });
    Ok(opened)
}

#[cfg(unix)]
fn release_gate(mut pipe: std::fs::File, path: &Path, contents: &str) -> Result<()> {
    std::fs::remove_file(path)?;
    std::fs::write(path, contents)?;
    pipe.write_all(contents.as_bytes())?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn client_cancel_stops_managed_resend_after_original_401() -> Result<()> {
    let daemon = Daemon::start()?;
    let home = tempfile::tempdir()?;
    let mut client = start(&daemon, home.path())?;
    call(&mut client, 2, false)?;
    let original = daemon.recv(CALL)?;
    let call_id = original.header("x-gobby-call-id").map(str::to_owned);
    let bootstrap = home.path().join("bootstrap.yaml");
    let reading = gate_file_read(&bootstrap)?;
    original.answer(401, json!({"error":"fixture credential expired"}))?;
    let pipe = reading
        .recv_timeout(RESPONSE_TIMEOUT)
        .context("managed request did not reach credential reread")??;

    cancel(&mut client, 2)?;
    let cancelled = daemon.recv(CANCEL)?;
    assert_eq!(cancelled.body["call_id"].as_str(), call_id.as_deref());
    assert_eq!(cancelled.header("authorization"), Some("bearer test"));
    cancelled.answer(200, json!({"cancelled":true}))?;
    release_gate(pipe, &bootstrap, "api_key: refreshed\n")?;
    call(&mut client, 3, false)?;
    let next = daemon.recv(CALL)?;
    assert_eq!(
        next.body,
        json!({"id":3}),
        "the original call must not resend"
    );
    next.succeed()?;
    response(&client, 3)?;
    clean_eof(client)?;
    daemon.finish()
}

#[cfg(unix)]
#[test]
fn client_cancel_stops_a_pending_restart_retry() -> Result<()> {
    const HOLD: &str = "/api/mcp/gobby-agents/tools/send_message";
    let daemon = Daemon::start()?;
    let home = tempfile::tempdir()?;
    let mut client = start(&daemon, home.path())?;
    send_call(
        &mut client,
        2,
        "gobby-agents",
        "send_message",
        json!({}),
        json!({}),
    )?;
    let original = daemon.recv(HOLD)?;
    let call_id = original.header("x-gobby-call-id").map(str::to_owned);
    let marker = home.path().join("shutdown_intent_active.json");
    let reading = gate_file_read(&marker)?;
    original.answer(
        503,
        json!({"status":"unavailable","backend":{"state":"restarting"}}),
    )?;
    let pipe = reading
        .recv_timeout(RESPONSE_TIMEOUT)
        .context("request did not reach the restart retry boundary")??;

    cancel(&mut client, 2)?;
    let cancelled = daemon.recv(CANCEL)?;
    assert_eq!(cancelled.body["call_id"].as_str(), call_id.as_deref());
    cancelled.answer(200, json!({"cancelled":true}))?;
    let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    release_gate(
        pipe,
        &marker,
        &json!({"intent":"restart","timestamp":timestamp.as_secs_f64()}).to_string(),
    )?;
    call(&mut client, 3, false)?;
    daemon.recv(CALL)?.succeed()?;
    response(&client, 3)?;
    clean_eof(client)?;
    daemon.finish()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const SHARED_HOST_FLAG: &str = "--managed-daemon";

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn start_shared(daemon: &Daemon, home: &Path) -> Result<Client> {
    std::fs::write(home.join("bootstrap.yaml"), "api_key: test\n")?;
    let host = home.join("codex");
    std::fs::copy(std::env::current_exe()?, &host)?;
    let mut command = Command::new(host);
    command
        .args([
            "--exact",
            "--quiet",
            "--",
            "call_tool::cancellation::client_cancel_with_an_evicted_shared_host_binding_sends_nothing",
            SHARED_HOST_FLAG,
        ])
        .current_dir(home)
        .env_clear()
        .env("GOBBY_HOME", home)
        .env("GOBBY_DAEMON_URL", format!("http://{}", daemon.addr));
    initialize(Client::spawn(&mut command)?)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn answer_exchange(daemon: &Daemon, thread: &str, token: &str) -> Result<()> {
    let exchange = daemon.recv("/api/hooks/codex-thread-credential")?;
    assert_eq!(exchange.body, json!({"thread_id":thread}));
    assert_eq!(exchange.header("authorization"), Some("bearer test"));
    exchange.answer(
        200,
        json!({
            "success":true, "token":token, "session_id":thread, "project_id":"fixture-project"
        }),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn thread_call(client: &mut Client, id: u64, thread: &str) -> Result<()> {
    send_call(
        client,
        id,
        "test-server",
        "echo",
        json!({"id":id}),
        json!({"threadId":thread}),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn client_cancel_with_an_evicted_shared_host_binding_sends_nothing() -> Result<()> {
    // The fixture invokes this test in a synthetic parent process. The
    // checkout gmcp inherits that process's test-client pipes.
    if std::env::args().any(|arg| arg == SHARED_HOST_FLAG) {
        let status = Command::new(env!("CARGO_BIN_EXE_gmcp")).status()?;
        ensure!(status.success(), "fixture gmcp exited with {status}");
        return Ok(());
    }
    let daemon = Daemon::start()?;
    let home = tempfile::tempdir()?;
    let mut client = start_shared(&daemon, home.path())?;
    thread_call(&mut client, 2, "fixture-thread")?;
    answer_exchange(&daemon, "fixture-thread", "fixture-binding")?;
    let original = daemon.recv(CALL)?;
    assert_eq!(
        original.header("authorization"),
        Some("bearer fixture-binding")
    );
    assert_eq!(
        original.header("x-gobby-session-id"),
        Some("fixture-thread")
    );

    // A second call presenting the same cached binding receives a 401, which
    // evicts that binding before it returns to the client.
    thread_call(&mut client, 3, "fixture-thread")?;
    let expired = daemon.recv(CALL)?;
    assert_eq!(
        expired.header("authorization"),
        original.header("authorization")
    );
    expired.answer(401, json!({"error":"fixture binding revoked"}))?;
    let refused = client.next()?;
    assert_eq!(refused["id"], 3);
    assert_eq!(refused["result"]["structuredContent"]["success"], false);

    cancel(&mut client, 2)?;
    thread_call(&mut client, 4, "other-thread")?;
    answer_exchange(&daemon, "other-thread", "other-binding")?;
    let next = daemon.recv(CALL)?;
    assert_eq!(next.header("authorization"), Some("bearer other-binding"));
    next.succeed()?;
    response(&client, 4)?;
    original.succeed()?;
    clean_eof(client)?;
    daemon.finish()
}
