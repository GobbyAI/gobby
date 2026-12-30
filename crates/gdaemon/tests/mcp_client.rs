//! Plan 1.1: the external-MCP `Pool` against the `gdaemon-mcp-fixture` stdio server.
//!
//! Each test gives the fixture its own record directory, so launches, calls and received
//! cancels are counted per test. Timing comes from `PoolConfig`, never from a paused clock,
//! because the fixture's pipes are real I/O.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_daemon::mcp_client::{
    McpError, McpErrorCode, McpOp, McpReply, McpRequest, Pool, PoolConfig, ServerSpec, Transport,
};
use gobby_test_support::full_daemon::pid_alive;
use serde_json::{Value, json};
use tempfile::TempDir;

const FIXTURE: &str = env!("CARGO_BIN_EXE_gdaemon-mcp-fixture");
const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
/// A budget no test reaches.
const LONG_MS: u64 = 60_000;
/// The longest any awaited condition may take on a loaded host.
const SETTLE: Duration = Duration::from_secs(10);

fn record_dir() -> TempDir {
    let base = fs::canonicalize(std::env::temp_dir()).expect("resolve the system temporary root");
    tempfile::tempdir_in(base).expect("a record directory")
}

fn spec(id: &str, dir: &Path) -> ServerSpec {
    ServerSpec {
        id: id.to_owned(),
        transport: Transport::Stdio,
        command: Some(FIXTURE.to_owned()),
        args: Vec::new(),
        env: BTreeMap::from([(
            "GDAEMON_MCP_FIXTURE_DIR".to_owned(),
            dir.display().to_string(),
        )]),
        runtime_hook: None,
        runtime_launch: None,
        url: None,
        headers: BTreeMap::new(),
        connect_timeout_ms: 30_000,
    }
}

fn request(call_id: &str, op: McpOp, server: &ServerSpec, timeout_ms: u64) -> McpRequest {
    McpRequest {
        call_id: call_id.to_owned(),
        op,
        server: server.clone(),
        tool: None,
        arguments: None,
        uri: None,
        timeout_ms,
    }
}

fn call(call_id: &str, server: &ServerSpec, tool: &str, arguments: Value) -> McpRequest {
    call_within(call_id, server, tool, arguments, LONG_MS)
}

fn call_within(
    call_id: &str,
    server: &ServerSpec,
    tool: &str,
    arguments: Value,
    timeout_ms: u64,
) -> McpRequest {
    McpRequest {
        tool: Some(tool.to_owned()),
        arguments: arguments.as_object().cloned(),
        ..request(call_id, McpOp::CallTool, server, timeout_ms)
    }
}

fn echo(call_id: &str, server: &ServerSpec) -> McpRequest {
    call(call_id, server, "echo", json!({"text": call_id}))
}

/// The production policy, with the daemon binary as watchdog host (a test binary cannot host
/// it) and the server log in the test's record directory.
fn local_config(dir: &Path) -> PoolConfig {
    PoolConfig {
        watchdog_host: GDAEMON.into(),
        server_log: dir.join("mcp-servers.log"),
        ..PoolConfig::default()
    }
}

/// Connect retries short enough that a failing connect ends quickly.
fn fast_config(dir: &Path) -> PoolConfig {
    PoolConfig {
        connect_retry_delays: vec![Duration::from_millis(10); 3],
        ..local_config(dir)
    }
}

fn lines(dir: &Path, name: &str) -> Vec<String> {
    fs::read_to_string(dir.join(name))
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn count(dir: &Path, name: &str, line: &str) -> usize {
    lines(dir, name)
        .iter()
        .filter(|entry| *entry == line)
        .count()
}

fn ok(reply: McpReply) -> Value {
    match reply {
        McpReply::Ok { result, .. } => result,
        McpReply::Err(error) => panic!("expected a result, got {error:?}"),
    }
}

fn err(reply: McpReply) -> McpError {
    match reply {
        McpReply::Err(error) => error,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content in {result}"))
}

/// The fixture process serving `server`, by its own report.
async fn whoami(pool: &Pool, call_id: &str, server: &ServerSpec) -> u32 {
    let result = ok(pool
        .request(call(call_id, server, "whoami", json!({})))
        .await);
    let identity: Value = serde_json::from_str(text(&result)).expect("whoami JSON");
    let pid = identity["pid"].as_u64().expect("a pid");
    u32::try_from(pid).expect("a 32-bit pid")
}

async fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
    let started = Instant::now();
    while !holds() {
        assert!(started.elapsed() < SETTLE, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn kill(pid: u32) {
    let status = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill runs");
    assert!(status.success(), "kill -9 {pid} failed");
}

fn connected(pool: &Pool, server_id: &str) -> bool {
    pool.status()
        .iter()
        .any(|entry| entry.server_id == server_id && entry.connected)
}

// 1.1.1
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stdio_round_trip_and_concurrent_calls() {
    let dir = record_dir();
    let server = spec("round-trip", dir.path());
    let pool = Arc::new(Pool::new(fast_config(dir.path())));

    let listed = ok(pool
        .request(request("list", McpOp::ListTools, &server, LONG_MS))
        .await);
    let names: Vec<&str> = listed["tools"]
        .as_array()
        .expect("a tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(
        ["echo", "whoami", "getenv", "sleep", "invisible_error"]
            .iter()
            .all(|name| names.contains(name)),
        "listed {names:?}"
    );

    match pool.request(echo("echo-1", &server)).await {
        McpReply::Ok { result, connected } => {
            assert_eq!(text(&result), "echo-1");
            assert!(connected, "the connection stays live after a call");
        }
        McpReply::Err(error) => panic!("echo failed: {error:?}"),
    }

    let read = ok(pool
        .request(McpRequest {
            uri: Some("fixture://hello".to_owned()),
            ..request("read", McpOp::ReadResource, &server, LONG_MS)
        })
        .await);
    assert_eq!(read["contents"][0]["text"], "hello");

    // Six 1,500 ms sleeps take 9 s in series; on one connection they overlap.
    let started = Instant::now();
    let sleeps: Vec<_> = (0..6)
        .map(|index| {
            let pool = Arc::clone(&pool);
            let sleep = call(
                &format!("sleep-{index}"),
                &server,
                "sleep",
                json!({"ms": 1_500}),
            );
            tokio::spawn(async move { pool.request(sleep).await })
        })
        .collect();
    for handle in sleeps {
        assert_eq!(
            text(&ok(handle.await.expect("the call task joins"))),
            "slept"
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "concurrent calls ran in series: {:?}",
        started.elapsed()
    );
    assert_eq!(
        lines(dir.path(), "launches").len(),
        1,
        "one connection served every call"
    );

    let failure = err(pool
        .request(call("invisible", &server, "invisible_error", json!({})))
        .await);
    assert_eq!(failure.code, McpErrorCode::ServerError);
    assert_eq!(failure.rpc_code, Some(-32010));
    assert_eq!(failure.message, "bad\u{200b}thing\u{2060}");
    assert_eq!(
        failure.data,
        Some(json!({"detail\u{200b}": "x\u{feff}y", "plain": 1}))
    );

    let unspent = record_dir();
    let zero = spec("zero-budget", unspent.path());
    let spent = err(pool
        .request(call_within("zero", &zero, "echo", json!({"text": "x"}), 0))
        .await);
    assert_eq!(spent.code, McpErrorCode::Timeout);
    assert!(
        lines(unspent.path(), "launches").is_empty(),
        "a spent budget launches nothing"
    );

    pool.shutdown().await;
}

// 1.1.2
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fingerprint_change_and_idle_close_replace_connection() {
    let dir = record_dir();
    let mut server = spec("fingerprint", dir.path());
    let pool = Pool::new(fast_config(dir.path()));

    let first = whoami(&pool, "fp-1", &server).await;
    assert_eq!(
        whoami(&pool, "fp-2", &server).await,
        first,
        "an unchanged spec reuses its connection"
    );
    server.env.insert("FIXTURE_EDIT".to_owned(), "1".to_owned());
    let replaced = whoami(&pool, "fp-3", &server).await;
    assert_ne!(
        replaced, first,
        "a changed fingerprint replaces the connection"
    );
    eventually("the replaced server exits", || !pid_alive(first)).await;
    assert_eq!(lines(dir.path(), "launches").len(), 2);
    pool.shutdown().await;

    let idle_dir = record_dir();
    let idle = spec("idle", idle_dir.path());
    let idle_pool = Pool::new(PoolConfig {
        idle_timeout: Duration::from_secs(1),
        ..fast_config(idle_dir.path())
    });
    let pid = whoami(&idle_pool, "idle-1", &idle).await;
    let status = idle_pool.status();
    let entry = status
        .iter()
        .find(|entry| entry.server_id == "idle")
        .expect("status lists the connection");
    assert_eq!(entry.transport, Transport::Stdio);
    assert!(entry.connected);
    assert_eq!(entry.in_flight, 0);
    eventually("the idle connection closes", || {
        !pid_alive(pid) && !connected(&idle_pool, "idle")
    })
    .await;
    let reopened = whoami(&idle_pool, "idle-2", &idle).await;
    assert_ne!(
        reopened, pid,
        "a request after idle close opens a new connection"
    );
    idle_pool.shutdown().await;
}

// 1.1.3
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn circuit_opens_after_three_failed_connects() {
    let dir = record_dir();
    fs::write(dir.path().join("fail_launches"), "1000").expect("fail every launch");
    let server = spec("circuit", dir.path());
    let window = Duration::from_millis(1_500);
    let pool = Pool::new(PoolConfig {
        circuit_window: window,
        ..fast_config(dir.path())
    });
    let launches = || lines(dir.path(), "launches").len();

    // Python's policy: one connect and three retries, each failure counted.
    let first = err(pool.request(echo("c-1", &server)).await);
    assert_eq!(first.code, McpErrorCode::ConnectFailed);
    assert_eq!(launches(), 4, "one connect and three retries");

    let open = err(pool.request(echo("c-2", &server)).await);
    assert_eq!(open.code, McpErrorCode::CircuitOpen);
    let recovery = open
        .recovery_in_ms
        .expect("circuit_open carries recovery_in_ms");
    assert!(
        recovery > 0 && recovery <= 1_500,
        "recovery_in_ms {recovery}"
    );
    assert_eq!(launches(), 4, "an open circuit launches nothing");

    tokio::time::sleep(Duration::from_millis(recovery + 100)).await;
    let probe = err(pool.request(echo("c-3", &server)).await);
    assert_eq!(probe.code, McpErrorCode::ConnectFailed);
    assert_eq!(launches(), 5, "the half-open probe is one attempt");
    let reopened = err(pool.request(echo("c-4", &server)).await);
    assert_eq!(
        reopened.code,
        McpErrorCode::CircuitOpen,
        "a failed probe reopens the circuit"
    );
    assert_eq!(launches(), 5);

    fs::write(dir.path().join("fail_launches"), "0").expect("heal the fixture");
    tokio::time::sleep(window + Duration::from_millis(100)).await;
    assert_eq!(text(&ok(pool.request(echo("c-5", &server)).await)), "c-5");
    assert_eq!(text(&ok(pool.request(echo("c-6", &server)).await)), "c-6");
    assert_eq!(
        launches(),
        6,
        "a passing probe closes the circuit and keeps its connection"
    );
    pool.shutdown().await;
}

// 1.1.4
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deadline_and_cancel_notify_upstream() {
    let dir = record_dir();
    let server = spec("deadline", dir.path());
    let pool = Arc::new(Pool::new(fast_config(dir.path())));
    // Connect first, so the deadline below spends its budget on the call alone.
    ok(pool.request(echo("warm", &server)).await);

    let started = Instant::now();
    let late = err(pool
        .request(call_within(
            "deadline",
            &server,
            "sleep",
            json!({"ms": 30_000}),
            1_000,
        ))
        .await);
    assert_eq!(late.code, McpErrorCode::Timeout);
    assert!(started.elapsed() < SETTLE, "the deadline answered late");
    eventually("the fixture receives the deadline's cancel", || {
        lines(dir.path(), "cancelled").len() == 1
    })
    .await;

    let pending = {
        let pool = Arc::clone(&pool);
        let sleep = call("cancel-me", &server, "sleep", json!({"ms": 30_000}));
        tokio::spawn(async move { pool.request(sleep).await })
    };
    eventually("the fixture receives the second sleep", || {
        count(dir.path(), "calls", "sleep") == 2
    })
    .await;
    assert!(
        pool.cancel("cancel-me"),
        "the cancel reaches the registered call"
    );
    let cancelled = err(pending.await.expect("the call task joins"));
    assert_eq!(cancelled.code, McpErrorCode::Cancelled);
    eventually("the fixture receives the second cancel", || {
        lines(dir.path(), "cancelled").len() == 2
    })
    .await;
    assert_eq!(lines(dir.path(), "launches").len(), 1);
    pool.shutdown().await;
}

// 1.1.5
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_replay_after_send() {
    let dir = record_dir();
    let server = spec("no-replay", dir.path());
    let pool = Arc::new(Pool::new(fast_config(dir.path())));

    let first = whoami(&pool, "r-1", &server).await;
    kill(first);
    eventually("the killed server is gone", || !pid_alive(first)).await;
    let second = whoami(&pool, "r-2", &server).await;
    assert_ne!(second, first, "a connection found closed reconnects");
    assert_eq!(lines(dir.path(), "launches").len(), 2);

    let pending = {
        let pool = Arc::clone(&pool);
        let sleep = call("r-3", &server, "sleep", json!({"ms": 30_000}));
        tokio::spawn(async move { pool.request(sleep).await })
    };
    eventually("the fixture receives the sleep", || {
        count(dir.path(), "calls", "sleep") == 1
    })
    .await;
    kill(second);
    let failure = err(pending.await.expect("the call task joins"));
    assert_eq!(failure.code, McpErrorCode::TransportClosed);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        count(dir.path(), "calls", "sleep"),
        1,
        "a written call is never replayed"
    );
    assert_eq!(
        lines(dir.path(), "launches").len(),
        2,
        "no reconnect follows a failed write"
    );
    pool.shutdown().await;
}

// 1.1.6
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_reaps_every_server() {
    let first_dir = record_dir();
    let second_dir = record_dir();
    let first_server = spec("reap-a", first_dir.path());
    let second_server = spec("reap-b", second_dir.path());
    let pool = Pool::new(fast_config(first_dir.path()));

    let first = whoami(&pool, "reap-1", &first_server).await;
    let second = whoami(&pool, "reap-2", &second_server).await;
    assert!(
        pid_alive(first) && pid_alive(second),
        "both servers run before shutdown"
    );

    pool.shutdown().await;
    eventually("every server exits", || {
        !pid_alive(first) && !pid_alive(second)
    })
    .await;
    assert!(
        !connected(&pool, "reap-a") && !connected(&pool, "reap-b"),
        "shutdown leaves no live connection"
    );
}

// 1.1.8
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_orderings_never_reach_upstream() {
    let ttl = Duration::from_secs(2);
    let dir = record_dir();
    let pool = Arc::new(Pool::new(PoolConfig {
        connect_retry_delays: vec![Duration::from_secs(20); 3],
        tombstone_ttl: ttl,
        tombstone_cap: 2,
        ..local_config(dir.path())
    }));

    // A cancel that arrives first leaves a tombstone, and its request never connects.
    let server = spec("orderings", dir.path());
    assert!(
        !pool.cancel("early"),
        "an unknown call id leaves a tombstone"
    );
    assert_eq!(
        err(pool.request(echo("early", &server)).await).code,
        McpErrorCode::Cancelled
    );
    assert!(
        lines(dir.path(), "launches").is_empty(),
        "a tombstoned call never connects"
    );
    assert_eq!(
        text(&ok(pool.request(echo("reached", &server)).await)),
        "reached"
    );
    assert_eq!(
        count(dir.path(), "calls", "echo"),
        1,
        "only the live call reaches upstream"
    );

    // A cancel during connect backoff ends the wait; no second launch and no call follow.
    let backoff_dir = record_dir();
    fs::write(backoff_dir.path().join("fail_launches"), "1").expect("fail the first launch");
    let backoff = spec("backoff", backoff_dir.path());
    let pending = {
        let pool = Arc::clone(&pool);
        let request = echo("in-backoff", &backoff);
        tokio::spawn(async move { pool.request(request).await })
    };
    // The pool counts the failed connect before it waits 20 s, so this barrier opens inside
    // the backoff, never during the first connect.
    eventually("the pool records the failed connect", || {
        pool.status()
            .iter()
            .any(|entry| entry.server_id == "backoff" && entry.failed_connects == 1)
    })
    .await;
    assert_eq!(lines(backoff_dir.path(), "launches").len(), 1);
    let started = Instant::now();
    assert!(
        pool.cancel("in-backoff"),
        "a call is registered before it connects"
    );
    let cancelled = err(pending.await.expect("the call task joins"));
    assert_eq!(cancelled.code, McpErrorCode::Cancelled);
    assert!(
        started.elapsed() < SETTLE,
        "the cancel waited out the 20 s backoff"
    );
    assert_eq!(lines(backoff_dir.path(), "launches").len(), 1);
    assert!(lines(backoff_dir.path(), "calls").is_empty());

    // A cancel after completion, and a duplicate cancel, change nothing.
    assert_eq!(text(&ok(pool.request(echo("done", &server)).await)), "done");
    assert!(!pool.cancel("done"), "a late cancel finds no call");
    assert!(
        !pool.cancel("done"),
        "a duplicate late cancel finds no call"
    );
    let in_flight = {
        let pool = Arc::clone(&pool);
        let sleep = call("twice", &server, "sleep", json!({"ms": 30_000}));
        tokio::spawn(async move { pool.request(sleep).await })
    };
    eventually("the fixture receives the sleep", || {
        count(dir.path(), "calls", "sleep") == 1
    })
    .await;
    assert!(pool.cancel("twice"));
    assert!(!pool.cancel("twice"), "a duplicate cancel is a no-op");
    let twice = err(in_flight.await.expect("the call task joins"));
    assert_eq!(twice.code, McpErrorCode::Cancelled);
    assert_eq!(
        text(&ok(pool.request(echo("after", &server)).await)),
        "after"
    );
    assert_eq!(
        count(dir.path(), "calls", "echo"),
        3,
        "reached, done and after"
    );

    // Tombstones stay within their bound, oldest evicted first.
    for call_id in ["bound-a", "bound-b", "bound-c"] {
        assert!(!pool.cancel(call_id));
    }
    assert_eq!(
        text(&ok(pool.request(echo("bound-a", &server)).await)),
        "bound-a"
    );
    assert_eq!(
        err(pool.request(echo("bound-c", &server)).await).code,
        McpErrorCode::Cancelled
    );
    assert_eq!(
        count(dir.path(), "calls", "echo"),
        4,
        "only the evicted id reaches upstream"
    );

    // Tombstones expire.
    assert!(!pool.cancel("expired"));
    tokio::time::sleep(ttl + Duration::from_millis(500)).await;
    assert_eq!(
        text(&ok(pool.request(echo("expired", &server)).await)),
        "expired"
    );
    assert_eq!(count(dir.path(), "calls", "echo"), 5);
    pool.shutdown().await;
}

/// 1.1.7: the contract names the pool's public surface and every wire error code.
#[test]
fn contract_documents_pool_api_and_error_codes() {
    let contract =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/contracts/mcp-multiplexer.md");
    let text = fs::read_to_string(&contract).expect("the multiplexer contract exists");
    for item in [
        "Pool::new",
        "Pool::request",
        "Pool::cancel",
        "Pool::disconnect",
        "Pool::status",
        "Pool::shutdown",
        "PoolConfig",
        "ServerSpec",
        "McpRequest",
        "McpReply",
        "McpError",
    ] {
        assert!(text.contains(item), "the contract names {item}");
    }
    for code in [
        McpErrorCode::InvalidRequest,
        McpErrorCode::ConnectFailed,
        McpErrorCode::CircuitOpen,
        McpErrorCode::Unauthorized,
        McpErrorCode::Timeout,
        McpErrorCode::Cancelled,
        McpErrorCode::TransportClosed,
        McpErrorCode::ServerError,
        McpErrorCode::ResultTooLarge,
    ] {
        let Value::String(wire) = serde_json::to_value(code).expect("a code serializes") else {
            panic!("an error code serializes as a string");
        };
        assert!(
            text.contains(&format!("`{wire}`")),
            "the contract documents `{wire}`"
        );
    }
}
