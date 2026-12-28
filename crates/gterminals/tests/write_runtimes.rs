//! The Native write runtime over its own authenticated host connection.

#[cfg(unix)]
#[path = "write_runtimes/composer_persistence.rs"]
mod composer_persistence;

use super::common;

#[cfg(unix)]
use std::future::Future;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::pin::Pin;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use base64::{Engine as _, engine::general_purpose::STANDARD};
#[cfg(unix)]
use gobby_terminals::control::{MAX_CONTROL_LINE, PROTOCOL_VERSION};
use gobby_terminals::host::HostOptions;
#[cfg(unix)]
use gobby_terminals::host::{EpochAuthority, EpochBinding, HostFailure, HostSupervisor};
use gobby_terminals::leases::Registry;
use gobby_terminals::native_write::NativeWrite;
use gobby_terminals::repository::{State, Terminal};
use gobby_terminals::write::{
    BatchOp, BatchTarget, BoxFuture, Coordinator, Delivery, Kind, Origin, Outcome, Refusal,
    Runtime, Runtimes, Stage, Step, WriteFailure, WriteRequest,
};
#[cfg(unix)]
use gobby_terminals::write_api::MAX_PASTE_BYTES;
#[cfg(unix)]
use gobby_test_support::signed_bash::{LaunchDir, launch_dir};
#[cfg(unix)]
use serde_json::Value;
use serde_json::json;
#[cfg(unix)]
use tempfile::TempDir;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(unix)]
use tokio::sync::Notify;
#[cfg(unix)]
use tokio::task::JoinHandle;
#[cfg(unix)]
use tokio::time::Instant;
use uuid::Uuid;

const EPOCH: &str = "epoch-E";
#[cfg(unix)]
const TOKEN: &str = "fixture-token";
const MACHINE: &str = "10000000-0000-4000-8000-000000000001";

#[derive(Default)]
struct NodeWriteProbe(Mutex<Vec<(Uuid, Uuid, Step)>>);

impl Runtime for NodeWriteProbe {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            self.0.lock().expect("node writes").push((
                terminal.machine_id,
                terminal.id,
                step.clone(),
            ));
            match step.payload.as_str() {
                "offline" => Err(WriteFailure {
                    stage: Stage::None,
                    code: "node_offline".into(),
                    detail: "node offline".into(),
                }),
                "partial" => Err(WriteFailure {
                    stage: Stage::Partial,
                    code: "write_partial".into(),
                    detail: "node write partial".into(),
                }),
                "lost" => Ok(Delivery::Uncertain {
                    detail: "channel_closed".into(),
                }),
                _ => Ok(Delivery::Delivered),
            }
        })
    }
}

#[tokio::test]
async fn terminal_write_selects_remote_machine_before_local_backend() -> anyhow::Result<()> {
    let hub = common::Hub::new().await?;
    #[cfg(unix)]
    let host = FakeHost::new(|_| ok());
    #[cfg(unix)]
    let options = host.options();
    #[cfg(not(unix))]
    let options = HostOptions::default();
    let node = Arc::new(NodeWriteProbe::default());
    let (leases, _events) = Registry::new(16);
    let mut local = row(Some("local"), Some(EPOCH));
    local.machine_id = MACHINE.parse()?;
    local.state = State::Live;
    local.locator_key = Some(format!("native:{EPOCH}:local"));
    local.unresolved_writes = json!({});
    let remote = Terminal {
        state: State::Live,
        locator_key: Some(format!("native:{EPOCH}:remote")),
        unresolved_writes: json!({}),
        ..row(Some("remote"), Some(EPOCH))
    };
    hub.insert(&local).await?;
    hub.insert(&remote).await?;

    let coordinator = Coordinator::new(
        hub.coordinator_pool()?,
        Arc::new(leases),
        Runtimes {
            native: Some(Arc::new(NativeWrite::new(options))),
        },
    )
    .with_node_runtime(local.machine_id, node.clone());
    let request = |terminal_id, payload: &str| WriteRequest {
        terminal_id,
        action_key: format!("fixture:{payload}"),
        origin: Origin::Daemon,
        step: step(Kind::Text, payload, true),
        lease: None,
        idempotency_key: None,
        fence: None,
    };
    assert_eq!(
        coordinator.write(request(remote.id, "remote")).await?,
        Outcome::Delivered
    );
    #[cfg(unix)]
    assert!(
        host.logged("write").is_empty(),
        "no remote write reaches the local host"
    );
    assert!(matches!(
        coordinator.write(request(remote.id, "offline")).await,
        Err(Refusal::Write(WriteFailure { stage: Stage::None, code, .. })) if code == "node_offline"
    ));
    assert!(matches!(
        coordinator.write(request(remote.id, "partial")).await,
        Err(Refusal::Write(WriteFailure { stage: Stage::Partial, code, .. })) if code == "write_partial"
    ));
    assert_eq!(
        coordinator.write(request(remote.id, "lost")).await?,
        Outcome::Uncertain {
            detail: "channel_closed".into()
        }
    );
    assert_eq!(
        *node.0.lock().expect("node writes"),
        ["remote", "offline", "partial", "lost"].map(|payload| (
            remote.machine_id,
            remote.id,
            step(Kind::Text, payload, true)
        ))
    );
    #[cfg(unix)]
    {
        assert!(host.logged("write").is_empty());
        assert_eq!(
            coordinator.write(request(local.id, "local")).await?,
            Outcome::Delivered
        );
        let writes = host.writes_to("local");
        assert_eq!(writes.len(), 2, "local paste then Enter");
        assert_eq!(writes[0].request["kind"], "paste");
        assert_eq!(writes[1].request["kind"], "key");
        assert_eq!(node.0.lock().expect("node writes").len(), 4);
    }
    Ok(())
}

/// What the fixture host does with one request other than hello and ping.
#[cfg(unix)]
enum Answer {
    Reply(Value),
    ReplyThenClose(Value),
    ReplyAfter(Duration, Value),
    Withhold,
    Hangup,
}

#[cfg(unix)]
type Script = Arc<dyn Fn(&Value) -> Answer + Send + Sync>;

#[derive(Debug, Clone)]
#[cfg(unix)]
struct Logged {
    at: Instant,
    connection: usize,
    request: Value,
}

/// A gterm control socket served in-process beside a live process named
/// gterm, so the opener's pid identity check passes or fails for real.
#[cfg(unix)]
struct FakeHost {
    dir: LaunchDir,
    process: Child,
    epoch: Arc<Mutex<&'static str>>,
    log: Arc<Mutex<Vec<Logged>>>,
    request_seen: Arc<Notify>,
    connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

#[cfg(unix)]
impl FakeHost {
    fn new(script: impl Fn(&Value) -> Answer + Send + Sync + 'static) -> Self {
        Self::start(Arc::new(script), false)
    }

    fn lying_about_pid(script: impl Fn(&Value) -> Answer + Send + Sync + 'static) -> Self {
        Self::start(Arc::new(script), true)
    }

    fn start(script: Script, bad_pid: bool) -> Self {
        let dir = launch_dir().unwrap();
        let binary = dir.path().join("gterm");
        // A shell builtin keeps the named host alive without multicall dispatch.
        gobby_test_support::signed_bash::link_signed_bash(&binary)
            .expect("place identity fixture executable");
        let process = Command::new(&binary)
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = process.id();
        std::fs::write(dir.path().join("gterm.pid"), pid.to_string()).unwrap();
        std::fs::write(dir.path().join("gterm-control.token"), format!("{TOKEN}\n")).unwrap();
        let listener = UnixListener::bind(dir.path().join("gterm-control.sock")).unwrap();
        let epoch = Arc::new(Mutex::new(EPOCH));
        let log = Arc::new(Mutex::new(Vec::new()));
        let request_seen = Arc::new(Notify::new());
        let connections = Arc::new(AtomicUsize::new(0));
        let ping_pid = if bad_pid { pid + 1 } else { pid };
        let task = tokio::spawn(serve(
            listener,
            ping_pid,
            epoch.clone(),
            script,
            log.clone(),
            request_seen.clone(),
            connections.clone(),
        ));
        Self {
            dir,
            process,
            epoch,
            log,
            request_seen,
            connections,
            task,
        }
    }

    /// Makes the host report `epoch` from now on, as after a restart. Held
    /// connections keep serving; only new handshakes see the new epoch.
    fn replace_epoch(&self, epoch: &'static str) {
        *self.epoch.lock().unwrap() = epoch;
    }

    fn options(&self) -> HostOptions {
        HostOptions {
            socket_dir: self.dir.path().to_owned(),
            binary_path: self.dir.path().join("gterm"),
            machine_id: MACHINE.into(),
            health_interval: Duration::from_secs(60),
            ..HostOptions::default()
        }
    }

    fn token_path(&self) -> PathBuf {
        self.dir.path().join("gterm-control.token")
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn logged(&self, method: &str) -> Vec<Logged> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.request["method"] == method)
            .cloned()
            .collect()
    }

    /// Every `write` request addressed to one host terminal, in arrival order.
    fn writes_to(&self, host_terminal_id: &str) -> Vec<Logged> {
        self.logged("write")
            .into_iter()
            .filter(|entry| entry.request["host_terminal_id"] == host_terminal_id)
            .collect()
    }

    async fn wait_for_request(&self, seen: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !seen() {
                self.request_seen.notified().await;
            }
        })
        .await
        .expect("request reached the host");
    }
}

#[cfg(unix)]
impl Drop for FakeHost {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[cfg(unix)]
async fn serve(
    listener: UnixListener,
    ping_pid: u32,
    epoch: Arc<Mutex<&'static str>>,
    script: Script,
    log: Arc<Mutex<Vec<Logged>>>,
    request_seen: Arc<Notify>,
    connections: Arc<AtomicUsize>,
) {
    while let Ok((stream, _)) = listener.accept().await {
        let connection = connections.fetch_add(1, Ordering::SeqCst) + 1;
        let (epoch, script, log) = (epoch.clone(), script.clone(), log.clone());
        let request_seen = request_seen.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                log.lock().unwrap().push(Logged {
                    at: Instant::now(),
                    connection,
                    request: request.clone(),
                });
                request_seen.notify_one();
                let current = *epoch.lock().unwrap();
                let mut close_after_reply = false;
                let mut reply = match request["method"].as_str() {
                    Some("hello") if request["control_token"] == TOKEN => json!({
                        "ok": true, "protocol_version": PROTOCOL_VERSION,
                        "host_epoch": current, "version": "fixture", "capabilities": [],
                        "connection_id": format!("fixture:{connection}"),
                    }),
                    Some("hello") => json!({"ok": false, "error": "invalid_token"}),
                    Some("ping") => json!({
                        "ok": true, "host_epoch": current, "version": "fixture", "host_pid": ping_pid,
                    }),
                    _ => match script(&request) {
                        Answer::Reply(reply) => reply,
                        Answer::ReplyThenClose(reply) => {
                            close_after_reply = true;
                            reply
                        }
                        Answer::ReplyAfter(delay, reply) => {
                            tokio::time::sleep(delay).await;
                            reply
                        }
                        Answer::Withhold => continue,
                        Answer::Hangup => return,
                    },
                };
                reply["id"] = request["id"].clone();
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                if writer.write_all(&bytes).await.is_err() || close_after_reply {
                    return;
                }
            }
        });
    }
}

#[cfg(unix)]
struct NoBindings;

#[cfg(unix)]
impl EpochAuthority for NoBindings {
    fn bindings<'a>(
        &'a self,
        _epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<EpochBinding>, HostFailure>> + Send + 'a>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[cfg(unix)]
fn ok() -> Answer {
    Answer::Reply(json!({"ok": true, "written": true}))
}

#[cfg(unix)]
fn refuse(code: &str) -> Answer {
    Answer::Reply(
        json!({"ok": false, "written": false, "error": code, "code": code, "stage": "none"}),
    )
}

/// A Native row on `host_terminal_id` recorded under `epoch`.
fn row(host_terminal_id: Option<&str>, epoch: Option<&str>) -> Terminal {
    let mut terminal = common::terminal();
    terminal.locator = host_terminal_id.map(|id| json!({"host_terminal_id": id}));
    terminal.host_epoch = epoch.map(str::to_owned);
    terminal
}

fn step(kind: Kind, payload: &str, submit: bool) -> Step {
    Step {
        kind,
        payload: payload.into(),
        submit,
    }
}

/// A request's verb fields, without the per-connection id and sequence.
#[cfg(unix)]
fn body(entry: &Logged) -> Value {
    let mut request = entry.request.clone();
    let object = request.as_object_mut().unwrap();
    object.remove("id");
    object.remove("operation_seq");
    request
}

fn refusal(outcome: Result<Delivery, WriteFailure>) -> (Stage, String) {
    match outcome {
        Err(failure) => (failure.stage, failure.code),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The host refuses or drops each write by the host terminal it names.
#[cfg(unix)]
fn by_terminal(request: &Value) -> Answer {
    let enter = request["kind"] == "key";
    match request["host_terminal_id"].as_str() {
        Some("busy") => refuse("pty_busy"),
        Some("enter-gone") if enter => refuse("terminal_gone"),
        Some("text-lost") if !enter => Answer::Hangup,
        Some("enter-lost") if enter => Answer::Hangup,
        _ => ok(),
    }
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_matches_python_stage_semantics() {
    let host = FakeHost::new(by_terminal);
    let runtime = NativeWrite::new(host.options());

    // Text with submit is one paste, the Enter delay, then Enter.
    let outcome = runtime
        .write(
            &row(Some("ht-1"), Some(EPOCH)),
            &step(Kind::Text, "x", true),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    let writes = host.writes_to("ht-1");
    assert_eq!(writes.len(), 2, "paste then Enter: {writes:?}");
    assert_eq!(
        body(&writes[0]),
        json!({"method": "write", "host_terminal_id": "ht-1", "kind": "paste",
            "encoding": "utf8-b64", "data": "eA=="})
    );
    assert_eq!(
        body(&writes[1]),
        json!({"method": "write", "host_terminal_id": "ht-1", "kind": "key",
            "encoding": "utf8-b64", "data": "ZW50ZXI="})
    );
    assert!(
        writes[1].at - writes[0].at >= Duration::from_secs(1),
        "Enter must wait the Enter delay"
    );

    // One step of every other shape is one write; text goes out as a paste.
    for (kind, name, sent, payload, data) in [
        (Kind::Text, "text", "paste", "x", "eA=="),
        (Kind::Key, "key", "key", "ctrl_c", "Aw=="),
        (Kind::Paste, "paste", "paste", "x", "eA=="),
        (Kind::Input, "input", "input", "x", "eA=="),
    ] {
        let terminal = format!("single-{name}");
        let outcome = runtime
            .write(
                &row(Some(&terminal), Some(EPOCH)),
                &step(kind, payload, false),
            )
            .await;
        assert_eq!(outcome, Ok(Delivery::Delivered), "{name}");
        let writes = host.writes_to(&terminal);
        assert_eq!(writes.len(), 1, "{name}: {writes:?}");
        let expected = json!({"method": "write", "host_terminal_id": terminal,
            "kind": sent, "encoding": "utf8-b64", "data": data});
        assert_eq!(body(&writes[0]), expected, "{name}");
    }

    // A first-write host error refuses with stage none and sends no Enter;
    // a single-step host error is the same typed refusal.
    let outcome = runtime
        .write(
            &row(Some("busy"), Some(EPOCH)),
            &step(Kind::Text, "x", true),
        )
        .await;
    assert_eq!(refusal(outcome), (Stage::None, "pty_busy".into()));
    let outcome = runtime
        .write(
            &row(Some("busy"), Some(EPOCH)),
            &step(Kind::Paste, "x", false),
        )
        .await;
    assert_eq!(refusal(outcome), (Stage::None, "pty_busy".into()));
    assert_eq!(
        host.writes_to("busy").len(),
        2,
        "no Enter follows a refused text"
    );

    // An Enter-step host error refuses with stage partial.
    let outcome = runtime
        .write(
            &row(Some("enter-gone"), Some(EPOCH)),
            &step(Kind::Text, "x", true),
        )
        .await;
    assert_eq!(refusal(outcome), (Stage::Partial, "terminal_gone".into()));

    // A connection lost after either send is uncertain, and the next write
    // reopens an authenticated connection.
    let before = host.connections();
    let outcome = runtime
        .write(
            &row(Some("text-lost"), Some(EPOCH)),
            &step(Kind::Text, "x", true),
        )
        .await;
    assert!(
        matches!(outcome, Ok(Delivery::Uncertain { .. })),
        "{outcome:?}"
    );
    assert_eq!(
        host.writes_to("text-lost").len(),
        1,
        "no Enter after a lost text"
    );
    let outcome = runtime
        .write(
            &row(Some("enter-lost"), Some(EPOCH)),
            &step(Kind::Text, "x", true),
        )
        .await;
    assert!(
        matches!(outcome, Ok(Delivery::Uncertain { .. })),
        "{outcome:?}"
    );
    assert_eq!(host.writes_to("enter-lost").len(), 2);
    let outcome = runtime
        .write(
            &row(Some("after-loss"), Some(EPOCH)),
            &step(Kind::Key, "enter", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_eq!(
        host.connections(),
        before + 2,
        "each loss reopens one connection"
    );

    // A row from another epoch, a row without one, and a row without a host
    // terminal id refuse with stage none before any byte.
    for (terminal, epoch, code) in [
        ("stale", Some("epoch-OLD"), "host_epoch_changed"),
        ("unrecorded", None, "host_epoch_changed"),
    ] {
        let outcome = runtime
            .write(&row(Some(terminal), epoch), &step(Kind::Text, "x", true))
            .await;
        assert_eq!(refusal(outcome), (Stage::None, code.into()), "{terminal}");
        assert!(host.writes_to(terminal).is_empty(), "{terminal} sent bytes");
    }
    let writes = host.logged("write").len();
    let outcome = runtime
        .write(&row(None, Some(EPOCH)), &step(Kind::Text, "x", false))
        .await;
    assert_eq!(
        refusal(outcome),
        (Stage::None, "host_terminal_id_missing".into())
    );
    assert_eq!(host.logged("write").len(), writes);

    // An unavailable host refuses with stage none.
    let empty = TempDir::new().unwrap();
    let absent = NativeWrite::new(HostOptions {
        socket_dir: empty.path().to_owned(),
        machine_id: MACHINE.into(),
        ..HostOptions::default()
    });
    let outcome = absent
        .write(
            &row(Some("ht-1"), Some(EPOCH)),
            &step(Kind::Text, "x", true),
        )
        .await;
    assert_eq!(refusal(outcome).0, Stage::None);
}

#[cfg(unix)]
fn fixture(name: &str) -> Value {
    let path = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../gterminal/tests/fixtures/wire_golden"
    ))
    .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn target(result_id: &str, terminal: Terminal, operations: &[(Kind, &str, u64)]) -> BatchTarget {
    BatchTarget {
        result_id: result_id.into(),
        terminal,
        operations: operations
            .iter()
            .map(|(kind, payload, delay_ms)| BatchOp {
                kind: *kind,
                payload: (*payload).into(),
                delay_ms: *delay_ms,
            })
            .collect(),
    }
}

/// Each result's id and outcome, in the order returned.
#[cfg(unix)]
fn outcomes(results: Vec<gobby_terminals::write::BatchResult>) -> Vec<(String, Value)> {
    results
        .into_iter()
        .map(|result| {
            let outcome = match result.outcome {
                Ok(Delivery::Delivered) => json!("delivered"),
                Ok(Delivery::Uncertain { .. }) => json!("uncertain"),
                Err(failure) => json!([format!("{:?}", failure.stage), failure.code]),
            };
            (result.result_id, outcome)
        })
        .collect()
}

/// The host answers a batch by the first target's host terminal.
#[cfg(unix)]
fn by_first_target(request: &Value) -> Answer {
    match request["targets"][0]["host_terminal_id"].as_str() {
        Some("ht-1") => Answer::Reply(json!({"ok": true, "results": [
            {"recipient_id": "r1", "host_terminal_id": "ht-1", "ok": true, "written": true},
            {"recipient_id": "r2", "host_terminal_id": "ht-2", "ok": false, "written": false,
                "error": "write_queue_unavailable", "stage": "partial"},
            {"recipient_id": "r3", "host_terminal_id": "ht-3", "ok": false,
                "error": "not_found", "stage": "none"},
        ]})),
        Some("upgrading") => Answer::Reply(json!({"ok": false, "error": "host_upgrading"})),
        Some("short") => Answer::Reply(json!({"ok": true, "results": []})),
        _ => Answer::Hangup,
    }
}

#[tokio::test]
#[cfg(unix)]
async fn native_batch_matches_gterm_write_batch_fixture() {
    let host = FakeHost::new(by_first_target);
    let runtime = NativeWrite::new(host.options());
    let batch = runtime
        .batch()
        .expect("the Native runtime has an atomic batch");
    let live = |id: &str| row(Some(id), Some(EPOCH));

    // The request is the gterm fixture, and each target keeps its result.
    let results = batch
        .write_batch(vec![
            target("r1", live("ht-1"), &[(Kind::Text, "x", 0)]),
            target("r2", live("ht-2"), &[(Kind::Key, "enter", 15)]),
            target("r3", live("ht-3"), &[(Kind::Text, "y", 0)]),
        ])
        .await
        .expect("a delivered batch has a result per target");
    assert_eq!(
        outcomes(results),
        vec![
            ("r1".into(), json!("delivered")),
            ("r2".into(), json!(["Partial", "write_queue_unavailable"])),
            ("r3".into(), json!(["None", "not_found"])),
        ]
    );
    let sent = host.logged("write_batch");
    assert_eq!(sent.len(), 1, "one host request per batch");
    let mut expected = fixture("control_write_batch.json");
    expected["id"] = sent[0].request["id"].clone();
    expected["operation_seq"] = sent[0].request["operation_seq"].clone();
    assert_eq!(sent[0].request, expected);

    // A connection lost after send leaves only the sent target uncertain;
    // targets refused before dispatch keep their stage-none refusal.
    let results = batch
        .write_batch(vec![
            target("unlocated", row(None, Some(EPOCH)), &[(Kind::Text, "x", 0)]),
            target(
                "stale",
                row(Some("stale"), Some("epoch-OLD")),
                &[(Kind::Text, "x", 0)],
            ),
            target("lost", live("lost"), &[(Kind::Text, "x", 0)]),
        ])
        .await
        .expect("a lost batch still reports each target");
    assert_eq!(
        outcomes(results),
        vec![
            (
                "unlocated".into(),
                json!(["None", "host_terminal_id_missing"])
            ),
            ("stale".into(), json!(["None", "host_epoch_changed"])),
            ("lost".into(), json!("uncertain")),
        ]
    );
    let sent = host.logged("write_batch");
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[1].request["targets"],
        json!([{"recipient_id": "lost", "host_terminal_id": "lost", "operations": [
            {"kind": "text", "encoding": "utf8-b64", "data": "eA==", "delay_ms": 0}]}]),
        "refused targets are never sent"
    );

    // A whole-request host refusal refuses every sent target with stage none,
    // and a reply without per-target results leaves them uncertain.
    let results = batch
        .write_batch(vec![
            target("a", live("upgrading"), &[(Kind::Text, "x", 0)]),
            target("b", live("upgrading-2"), &[(Kind::Text, "x", 0)]),
        ])
        .await
        .expect("a refused batch reports each target");
    assert_eq!(
        outcomes(results),
        vec![
            ("a".into(), json!(["None", "host_upgrading"])),
            ("b".into(), json!(["None", "host_upgrading"])),
        ]
    );
    let results = batch
        .write_batch(vec![target("c", live("short"), &[(Kind::Text, "x", 0)])])
        .await
        .expect("an undecodable reply reports each target");
    assert_eq!(outcomes(results), vec![("c".into(), json!("uncertain"))]);
}

#[tokio::test]
#[cfg(unix)]
async fn open_control_authenticates_an_independent_connection() {
    let host = FakeHost::new(|_| ok());
    let token = std::fs::read(host.token_path()).unwrap();
    let modified = std::fs::metadata(host.token_path())
        .unwrap()
        .modified()
        .unwrap();
    let supervisor = HostSupervisor::new(host.options(), Arc::new(NoBindings));
    supervisor
        .start()
        .await
        .expect("the supervisor adopts the fixture host");

    let runtime = NativeWrite::new(host.options());
    let outcome = runtime
        .write(
            &row(Some("ht-1"), Some(EPOCH)),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_eq!(
        host.connections(),
        2,
        "the runtime opens its own connection"
    );
    let hellos = host.logged("hello");
    assert_eq!(hellos.len(), 2, "{hellos:?}");
    for hello in &hellos {
        assert_eq!(hello.request["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(hello.request["control_token"], TOKEN);
    }
    let pinged: Vec<usize> = host
        .logged("ping")
        .iter()
        .map(|entry| entry.connection)
        .collect();
    assert!(
        pinged.contains(&hellos[1].connection),
        "the opener verifies the host pid"
    );
    let writes = host.writes_to("ht-1");
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].connection, hellos[1].connection,
        "the write rides its own connection"
    );
    assert_ne!(hellos[0].connection, hellos[1].connection);
    assert_eq!(
        std::fs::read(host.token_path()).unwrap(),
        token,
        "the token is never rotated"
    );
    assert_eq!(
        std::fs::metadata(host.token_path())
            .unwrap()
            .modified()
            .unwrap(),
        modified
    );
    supervisor.stop().await;

    // A missing token refuses before any write and is never created.
    let tokenless = FakeHost::new(|_| ok());
    std::fs::remove_file(tokenless.token_path()).unwrap();
    let outcome = NativeWrite::new(tokenless.options())
        .write(
            &row(Some("ht-1"), Some(EPOCH)),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert_eq!(refusal(outcome).0, Stage::None);
    assert!(
        !tokenless.token_path().exists(),
        "the opener never creates the token"
    );
    assert!(tokenless.logged("write").is_empty());

    // A host whose ping names another pid is refused before any write.
    let impostor = FakeHost::lying_about_pid(|_| ok());
    let outcome = NativeWrite::new(impostor.options())
        .write(
            &row(Some("ht-1"), Some(EPOCH)),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert_eq!(refusal(outcome).0, Stage::None);
    assert!(impostor.logged("write").is_empty());
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_reopens_once_after_host_epoch_changes() {
    let host = FakeHost::new(|_| ok());
    let runtime = NativeWrite::new(host.options());
    let outcome = runtime
        .write(
            &row(Some("before"), Some(EPOCH)),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_eq!(host.connections(), 1);

    // The host restarts under a new epoch. The held connection still answers
    // but was authenticated under the old one, so the row must reopen once.
    host.replace_epoch("epoch-E2");
    let outcome = runtime
        .write(
            &row(Some("after"), Some("epoch-E2")),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_eq!(host.writes_to("after").len(), 1);
    assert_eq!(host.connections(), 2, "exactly one reopen");
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_retries_unwritten_request_after_same_epoch_connection_closes() {
    let host = FakeHost::new(|request| {
        if request["host_terminal_id"] == "before" {
            Answer::ReplyThenClose(json!({"ok": true, "written": true}))
        } else {
            ok()
        }
    });
    let runtime = NativeWrite::new(host.options());
    let before = runtime
        .write(
            &row(Some("before"), Some(EPOCH)),
            &step(Kind::Input, "before", false),
        )
        .await;
    assert_eq!(before, Ok(Delivery::Delivered));
    assert_eq!(host.connections(), 1);

    let after = runtime
        .write(
            &row(Some("after"), Some(EPOCH)),
            &step(Kind::Input, "after", false),
        )
        .await;
    assert_eq!(after, Ok(Delivery::Delivered));
    assert_eq!(host.writes_to("before").len(), 1);
    let writes = host.writes_to("after");
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].connection, 2);
    assert_eq!(host.connections(), 2, "exactly one reopen");
}

/// The host delivers every target of a batch in order.
#[cfg(unix)]
fn batch_ok(request: &Value) -> Answer {
    let results: Vec<Value> = request["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| {
            json!({
                "recipient_id": target["recipient_id"],
                "host_terminal_id": target["host_terminal_id"],
                "ok": true,
                "written": true,
            })
        })
        .collect();
    Answer::Reply(json!({"ok": true, "results": results}))
}

#[cfg(unix)]
async fn stalled_write_kinds(kind: Kind, submit: bool, stalled_kind: &'static str) -> Vec<String> {
    let host = FakeHost::new(move |request| {
        if request["host_terminal_id"] == "stalled" && request["kind"] == stalled_kind {
            Answer::ReplyAfter(Duration::from_secs(7), json!({"ok": true, "written": true}))
        } else if request["host_terminal_id"] == "next" {
            // The old reply is attempted before this new connection's reply.
            Answer::ReplyAfter(
                Duration::from_millis(1_250),
                json!({"ok": true, "written": true}),
            )
        } else {
            ok()
        }
    });
    let runtime = NativeWrite::new(host.options());
    let outcome = tokio::time::timeout(
        Duration::from_secs(9),
        runtime.write(
            &row(Some("stalled"), Some(EPOCH)),
            &step(kind, "fixture", submit),
        ),
    )
    .await;
    assert!(matches!(outcome, Ok(Ok(Delivery::Uncertain { .. }))));

    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        runtime.write(
            &row(Some("next"), Some(EPOCH)),
            &step(Kind::Input, "fixture", false),
        ),
    )
    .await
    .expect("an unrelated terminal is no longer blocked");
    assert_eq!(outcome, Ok(Delivery::Delivered));
    let stalled = host.writes_to("stalled");
    let next = host.writes_to("next");
    assert_eq!(next.len(), 1);
    assert!(
        stalled
            .iter()
            .all(|call| call.connection != next[0].connection)
    );
    assert_eq!(next[0].request["operation_seq"], 1);
    stalled
        .iter()
        .map(|call| call.request["kind"].as_str().unwrap().into())
        .collect()
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_deadline_on_submit_text_avoids_enter_and_recovers() {
    assert_eq!(
        stalled_write_kinds(Kind::Text, true, "paste").await,
        ["paste"]
    );
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_deadline_on_enter_does_not_repeat_text_or_enter() {
    assert_eq!(
        stalled_write_kinds(Kind::Text, true, "key").await,
        ["paste", "key"]
    );
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_deadline_on_single_input_recovers() {
    assert_eq!(
        stalled_write_kinds(Kind::Input, false, "input").await,
        ["input"]
    );
}

#[tokio::test]
#[cfg(unix)]
async fn native_batch_deadline_retires_connection_and_is_uncertain_for_every_target() {
    let host = FakeHost::new(|request| match request["method"].as_str() {
        Some("write_batch") => Answer::Withhold,
        _ => ok(),
    });
    let runtime = NativeWrite::new(host.options());
    let batch = runtime.batch().unwrap();
    let results = tokio::time::timeout(
        Duration::from_secs(8),
        batch.write_batch(vec![
            target("r1", row(Some("a"), Some(EPOCH)), &[(Kind::Text, "a", 0)]),
            target("r2", row(Some("b"), Some(EPOCH)), &[(Kind::Text, "b", 0)]),
        ]),
    )
    .await
    .expect("missing reply is bounded")
    .expect("each target has a result");
    assert_eq!(
        outcomes(results),
        vec![
            ("r1".into(), json!("uncertain")),
            ("r2".into(), json!("uncertain"))
        ]
    );
    let outcome = runtime
        .write(
            &row(Some("next"), Some(EPOCH)),
            &step(Kind::Input, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    let batches = host.logged("write_batch");
    assert_eq!(batches.len(), 1);
    assert_ne!(batches[0].connection, host.writes_to("next")[0].connection);
}

#[tokio::test]
#[cfg(unix)]
async fn native_batch_scheduled_delay_extends_ack_budget() {
    let host = FakeHost::new(|request| {
        let Answer::Reply(reply) = batch_ok(request) else {
            unreachable!();
        };
        Answer::ReplyAfter(Duration::from_millis(6_300), reply)
    });
    let runtime = NativeWrite::new(host.options());
    let batch = runtime.batch().unwrap();
    let results = tokio::time::timeout(
        Duration::from_secs(8),
        batch.write_batch(vec![target(
            "scheduled",
            row(Some("scheduled"), Some(EPOCH)),
            &[(Kind::Text, "fixture", 750)],
        )]),
    )
    .await
    .expect("scheduled batch settled")
    .expect("scheduled batch result");
    assert_eq!(
        outcomes(results),
        vec![("scheduled".into(), json!("delivered"))]
    );
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_queue_wait_does_not_spend_its_ack_budget() {
    let host = FakeHost::new(|request| match request["method"].as_str() {
        Some("write_batch") => {
            let Answer::Reply(reply) = batch_ok(request) else {
                unreachable!();
            };
            Answer::ReplyAfter(Duration::from_millis(3_500), reply)
        }
        _ => Answer::ReplyAfter(
            Duration::from_millis(3_500),
            json!({"ok": true, "written": true}),
        ),
    });
    let runtime = NativeWrite::new(host.options());
    let batch = runtime.batch().unwrap();
    let holding = batch.write_batch(vec![target(
        "scheduled",
        row(Some("scheduled"), Some(EPOCH)),
        &[(Kind::Text, "fixture", 0)],
    )]);
    let queued = async {
        host.wait_for_request(|| !host.logged("write_batch").is_empty())
            .await;
        runtime
            .write(
                &row(Some("queued"), Some(EPOCH)),
                &step(Kind::Input, "x", false),
            )
            .await
    };
    let (batch, queued) = tokio::time::timeout(Duration::from_secs(9), async {
        tokio::join!(holding, queued)
    })
    .await
    .expect("both exchanges settle");
    assert_eq!(
        outcomes(batch.unwrap()),
        vec![("scheduled".into(), json!("delivered"))]
    );
    assert_eq!(queued, Ok(Delivery::Delivered));
    assert_eq!(host.connections(), 1);
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_admission_expiry_never_sends_and_keeps_the_active_batch() {
    let host = FakeHost::new(|request| match request["method"].as_str() {
        Some("write_batch") => {
            let Answer::Reply(reply) = batch_ok(request) else {
                unreachable!();
            };
            Answer::ReplyAfter(Duration::from_millis(700), reply)
        }
        _ => ok(),
    });
    let runtime = NativeWrite::new(HostOptions {
        write_ack_timeout: Duration::from_millis(350),
        ..host.options()
    });
    let batch = runtime.batch().unwrap();
    let holding = batch.write_batch(vec![target(
        "scheduled",
        row(Some("scheduled"), Some(EPOCH)),
        &[(Kind::Text, "fixture", 700)],
    )]);
    let queued = async {
        host.wait_for_request(|| !host.logged("write_batch").is_empty())
            .await;
        runtime
            .write(
                &row(Some("queued"), Some(EPOCH)),
                &step(Kind::Input, "x", false),
            )
            .await
    };
    let (batch, queued) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(holding, queued)
    })
    .await
    .expect("both requests settle");
    assert_eq!(
        refusal(queued),
        (Stage::None, "host_write_admission_timeout".into())
    );
    assert!(host.writes_to("queued").is_empty());
    assert_eq!(
        outcomes(batch.unwrap()),
        vec![("scheduled".into(), json!("delivered"))]
    );
    assert_eq!(host.connections(), 1);
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_is_independent_of_a_stalled_kill() {
    let host = FakeHost::new(|request| {
        if request["method"] == "kill" {
            Answer::Withhold
        } else {
            ok()
        }
    });
    let options = host.options();
    let (mut control, _) = gobby_terminals::host::open_control(&options).await.unwrap();
    let runtime = NativeWrite::new(options);
    let mut kill = Box::pin(control.kill("held", 0));
    tokio::select! {
        result = &mut kill => panic!("host withheld the kill reply: {result:?}"),
        () = host.wait_for_request(|| !host.logged("kill").is_empty()) => {},
    }
    let written = tokio::time::timeout(
        Duration::from_secs(2),
        runtime.write(
            &row(Some("next"), Some(EPOCH)),
            &step(Kind::Input, "x", false),
        ),
    )
    .await
    .expect("kill cannot hold the writer's lock");
    assert_eq!(written, Ok(Delivery::Delivered));
    assert_ne!(
        host.logged("kill")[0].connection,
        host.writes_to("next")[0].connection
    );
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_cancellation_after_dispatch_retires_connection() {
    let host = FakeHost::new(|request| {
        if request["host_terminal_id"] == "cancelled" {
            Answer::Withhold
        } else {
            ok()
        }
    });
    let runtime = NativeWrite::new(host.options());
    let row_cancelled = row(Some("cancelled"), Some(EPOCH));
    let payload = step(Kind::Text, "fixture", true);
    let mut write = runtime.write(&row_cancelled, &payload);
    tokio::select! {
        result = &mut write => panic!("host withheld the reply: {result:?}"),
        () = host.wait_for_request(|| !host.writes_to("cancelled").is_empty()) => {},
    }
    drop(write);
    let outcome = runtime
        .write(
            &row(Some("next"), Some(EPOCH)),
            &step(Kind::Input, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    let cancelled = host.writes_to("cancelled");
    let next = host.writes_to("next");
    assert_eq!(cancelled.len(), 1);
    assert_ne!(cancelled[0].connection, next[0].connection);
    assert_eq!(next[0].request["operation_seq"], 1);
}

#[cfg(unix)]
async fn assert_control_send_failure(batch: bool, accepts_bytes: bool) -> anyhow::Result<()> {
    use gobby_terminals::control::{
        ControlClient, ControlError, WriteBatchOp, WriteBatchTarget, WriteKind,
        WriteRequest as HostWriteRequest,
    };
    use tokio::io::{AsyncReadExt, duplex};

    let (client, peer) = duplex(512);
    let (hello_sent, ready) = tokio::sync::oneshot::channel();
    let serve = async move {
        let mut stream = BufReader::new(peer);
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        let hello: Value = serde_json::from_str(&line)?;
        let reply = json!({"id":hello["id"],"ok":true,"protocol_version":1,
            "host_epoch":EPOCH,"version":"fixture"});
        stream
            .get_mut()
            .write_all(format!("{reply}\n").as_bytes())
            .await?;
        if accepts_bytes {
            let _ = hello_sent.send(());
            // The pipe is smaller than the request, so the peer closes mid-frame.
            assert_eq!(stream.read_u8().await?, b'{');
        } else {
            drop(stream);
            let _ = hello_sent.send(());
        }
        Ok::<_, anyhow::Error>(())
    };
    let send = async move {
        let mut client = ControlClient::new(client);
        client.hello("fixture").await?;
        ready.await?;
        let data = vec![b'x'; 4096];
        let error = if batch {
            client
                .write_batch(&[WriteBatchTarget {
                    recipient_id: "one".into(),
                    host_terminal_id: "slot".into(),
                    operations: vec![WriteBatchOp {
                        kind: WriteKind::Text,
                        data,
                        delay_ms: 0,
                    }],
                }])
                .await
        } else {
            client
                .write(&HostWriteRequest {
                    host_terminal_id: "slot".into(),
                    kind: WriteKind::Text,
                    data,
                    submit: Some(false),
                })
                .await
        }
        .expect_err("the incomplete exchange fails");
        if accepts_bytes {
            assert!(matches!(error, ControlError::Io(_)));
        } else {
            assert!(matches!(error, ControlError::NotSent(_)));
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(serve, send)?;
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn control_writes_distinguish_pre_dispatch_from_partial_frame_loss() -> anyhow::Result<()> {
    for batch in [false, true] {
        for accepts_bytes in [false, true] {
            assert_control_send_failure(batch, accepts_bytes).await?;
        }
    }
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn native_batch_reopens_once_after_host_epoch_changes() {
    let host = FakeHost::new(batch_ok);
    let runtime = NativeWrite::new(host.options());
    let batch = runtime
        .batch()
        .expect("the Native runtime has an atomic batch");
    let results = batch
        .write_batch(vec![target(
            "r1",
            row(Some("before"), Some(EPOCH)),
            &[(Kind::Text, "x", 0)],
        )])
        .await
        .expect("a delivered batch has a result per target");
    assert_eq!(outcomes(results), vec![("r1".into(), json!("delivered"))]);

    host.replace_epoch("epoch-E2");
    let results = batch
        .write_batch(vec![target(
            "r2",
            row(Some("after"), Some("epoch-E2")),
            &[(Kind::Text, "x", 0)],
        )])
        .await
        .expect("a delivered batch has a result per target");
    assert_eq!(outcomes(results), vec![("r2".into(), json!("delivered"))]);
    assert_eq!(host.connections(), 2, "exactly one reopen");
}

/// Named keys reach the PTY as the bytes `encode_named_key` produces, not as
/// their names. `ctrl_c` is `\x03`, `up` is `ESC [ A` and `insert` is `ESC [ 2 ~`.
#[tokio::test]
#[cfg(unix)]
async fn native_write_encodes_named_keys_as_terminal_bytes() {
    let host = FakeHost::new(|_| ok());
    let runtime = NativeWrite::new(host.options());
    for (name, terminal) in [("ctrl_c", "ht-1"), ("up", "ht-2"), ("insert", "ht-3")] {
        let outcome = runtime
            .write(
                &row(Some(terminal), Some(EPOCH)),
                &step(Kind::Key, name, false),
            )
            .await;
        assert_eq!(outcome, Ok(Delivery::Delivered), "{name}");
    }
    assert_eq!(host.writes_to("ht-1")[0].request["data"], "Aw==");
    assert_eq!(host.writes_to("ht-2")[0].request["data"], "G1tB");
    assert_eq!(host.writes_to("ht-3")[0].request["data"], "G1syfg==");
}

/// A reply longer than the control line ceiling is read after the write may
/// have landed, so it is uncertain and drops the connection; the next write
/// reopens and is delivered.
#[tokio::test]
#[cfg(unix)]
async fn native_write_oversized_reply_is_uncertain_and_reopens() {
    let calls = AtomicUsize::new(0);
    let host = FakeHost::new(move |_| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Answer::Reply(json!({
                "ok": true,
                "written": true,
                "pad": "x".repeat(MAX_CONTROL_LINE),
            }))
        } else {
            ok()
        }
    });
    let runtime = NativeWrite::new(host.options());
    let outcome = runtime
        .write(
            &row(Some("ht-1"), Some(EPOCH)),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert!(
        matches!(outcome, Ok(Delivery::Uncertain { .. })),
        "{outcome:?}"
    );
    let outcome = runtime
        .write(
            &row(Some("ht-2"), Some(EPOCH)),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_eq!(host.connections(), 2, "the uncertain connection is dropped");
}

/// `write_text` in `src/gobby/terminals/native_runtime.py` counts UTF-8 bytes.
#[tokio::test]
#[cfg(unix)]
async fn native_single_text_is_limited_to_one_mebibyte_of_utf8() {
    let host = FakeHost::new(|_| ok());
    let runtime = NativeWrite::new(host.options());
    for text in [
        "x".repeat(MAX_PASTE_BYTES + 1),
        "é".repeat(MAX_PASTE_BYTES / 2 + 1),
    ] {
        let outcome = runtime
            .write(
                &row(Some("over"), Some(EPOCH)),
                &step(Kind::Text, &text, true),
            )
            .await;
        assert_eq!(refusal(outcome), (Stage::None, "request_too_large".into()));
    }
    assert!(host.logged("write").is_empty(), "no write reaches the host");

    let text = "é".repeat(MAX_PASTE_BYTES / 2);
    let outcome = runtime
        .write(
            &row(Some("limit"), Some(EPOCH)),
            &step(Kind::Text, &text, false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    let writes = host.writes_to("limit");
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].request["kind"], "paste");
    assert!(writes[0].request["data"] == STANDARD.encode(&text));
}

/// `_host_text_operations` in `src/gobby/terminals/native_runtime.py`: text over
/// 2000 characters is one paste, and one trailing Return follows as its own key.
#[tokio::test]
#[cfg(unix)]
async fn native_batch_sends_long_text_as_one_paste() {
    let host = FakeHost::new(batch_ok);
    let runtime = NativeWrite::new(host.options());
    let batch = runtime.batch().expect("the Native runtime has a batch");
    let limit = "é".repeat(2_000);
    let long = "é".repeat(2_001);
    let op = |kind: &str, text: &str, delay_ms: u64| {
        json!({"kind": kind, "encoding": "utf8-b64",
            "data": STANDARD.encode(text), "delay_ms": delay_ms})
    };
    let cases = [
        (limit.clone(), vec![op("text", &limit, 7)]),
        (
            format!("{limit}\r"),
            vec![op("text", &format!("{limit}\r"), 7)],
        ),
        (long.clone(), vec![op("paste", &long, 7)]),
        (
            format!("{long}\r"),
            vec![op("paste", &long, 7), op("key", "\r", 15)],
        ),
        (
            format!("{long}\r\r"),
            vec![op("paste", &format!("{long}\r"), 7), op("key", "\r", 15)],
        ),
    ];
    for (index, (text, expected)) in cases.into_iter().enumerate() {
        let results = batch
            .write_batch(vec![target(
                "long",
                row(Some("long"), Some(EPOCH)),
                &[(Kind::Text, &text, 7)],
            )])
            .await
            .expect("a delivered batch has a result");
        assert_eq!(outcomes(results), [("long".into(), json!("delivered"))]);
        assert_eq!(
            host.logged("write_batch")[index].request["targets"][0]["operations"],
            json!(expected),
            "case {index}"
        );
    }
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_without_delivery_confirmation_withholds_enter() {
    let host = FakeHost::new(|request| {
        if request["host_terminal_id"] == "unconfirmed" {
            Answer::Reply(json!({"ok": true}))
        } else {
            ok()
        }
    });
    let runtime = NativeWrite::new(host.options());
    let outcome = runtime
        .write(
            &row(Some("unconfirmed"), Some(EPOCH)),
            &step(Kind::Text, "x", true),
        )
        .await;
    assert!(matches!(outcome, Ok(Delivery::Uncertain { .. })));
    let unconfirmed = host.writes_to("unconfirmed");
    assert_eq!(unconfirmed.len(), 1);
    assert_eq!(unconfirmed[0].request["kind"], "paste");
    let outcome = runtime
        .write(
            &row(Some("next"), Some(EPOCH)),
            &step(Kind::Input, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_ne!(
        unconfirmed[0].connection,
        host.writes_to("next")[0].connection
    );
}

#[tokio::test]
#[cfg(unix)]
async fn native_write_refuses_oversized_request_before_any_byte() {
    let host = FakeHost::new(|_| ok());
    let runtime = NativeWrite::new(host.options());
    let outcome = runtime
        .write(
            &row(Some("ht-1"), Some(EPOCH)),
            &step(Kind::Text, &"x".repeat(MAX_CONTROL_LINE), false),
        )
        .await;
    assert_eq!(refusal(outcome), (Stage::None, "request_too_large".into()));
    assert!(host.logged("write").is_empty(), "no write reaches the host");
    let outcome = runtime
        .write(
            &row(Some("ht-2"), Some(EPOCH)),
            &step(Kind::Text, "x", false),
        )
        .await;
    assert_eq!(outcome, Ok(Delivery::Delivered));
    assert_eq!(host.logged("write").len(), 1);
    assert_eq!(
        host.connections(),
        1,
        "a refused request keeps the connection"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_host_writer_is_unavailable() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let runtime = NativeWrite::new(HostOptions {
        socket_dir: temp.path().join("host"),
        ..HostOptions::default()
    });
    let missing_locator = row(None, Some(EPOCH));
    let with_locator = row(Some("ht-1"), Some(EPOCH));
    let text = step(Kind::Text, "hello", true);
    for terminal in [&with_locator, &missing_locator] {
        assert_eq!(
            refusal(runtime.write(terminal, &text).await),
            (Stage::None, "host_unavailable".into())
        );
    }

    let batch = runtime.batch().expect("native batch runtime");
    let results = batch
        .write_batch(vec![
            target("with-locator", with_locator, &[(Kind::Text, "hello", 0)]),
            target(
                "without-locator",
                missing_locator,
                &[(Kind::Text, "hello", 0)],
            ),
        ])
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(results.len(), 2);
    for (result, expected_id) in results.into_iter().zip(["with-locator", "without-locator"]) {
        assert_eq!(result.result_id, expected_id);
        assert_eq!(
            refusal(result.outcome),
            (Stage::None, "host_unavailable".into())
        );
    }
    assert!(!temp.path().join("host").try_exists()?);
    Ok(())
}
