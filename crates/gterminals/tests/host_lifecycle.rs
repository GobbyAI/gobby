//! Lifecycle boundaries use real Unix control sockets and an identity-checked process.
use std::future::Future;
use std::pin::Pin;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use gobby_core::bootstrap::RouteBackend;
#[cfg(unix)]
use gobby_terminals::control::{ControlClient, PROTOCOL_VERSION};
#[cfg(unix)]
use gobby_terminals::family::{RouteLatch, SupervisorMode, TerminalFamily, WsRoutes};
#[cfg(unix)]
use gobby_terminals::frames::{
    ClientMessage, FrameError, RenderEncoding, ServerMessage, TerminalFrame, decode_frame,
    encode_frame,
};
#[cfg(unix)]
use gobby_terminals::host::PostgresEpochAuthority;
use gobby_terminals::host::READY_DEADLINE;
use gobby_terminals::host::{
    EpochAuthority, EpochBinding, HostFailure, HostOptions, HostStatus, HostSupervisor,
};
use gobby_terminals::repository::{State, Terminal};
use gobby_terminals::ws::{AttachFailure, HostAttach};
#[cfg(unix)]
use gobby_terminals::ws::{EffectUnavailable, Locator};
#[cfg(unix)]
use gobby_test_support::signed_bash::{LaunchDir, launch_dir};
#[cfg(unix)]
use serde_json::Value;
use serde_json::json;
#[cfg(unix)]
use tempfile::TempDir;
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
#[cfg(unix)]
use tokio::sync::oneshot;
#[cfg(unix)]
use tokio::task::JoinHandle;

use super::common::terminal;

#[cfg(unix)]
struct Rows(Vec<EpochBinding>);

#[cfg(unix)]
impl EpochAuthority for Rows {
    fn bindings<'a>(
        &'a self,
        epoch: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<EpochBinding>, HostFailure>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self
                .0
                .iter()
                .filter(|row| row.host_epoch == epoch)
                .cloned()
                .collect())
        })
    }
}

#[cfg(unix)]
struct HostFixture {
    dir: LaunchDir,
    process: Child,
    connections: Arc<AtomicUsize>,
    resizes: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

#[cfg(unix)]
impl HostFixture {
    async fn new(hello_error: Option<&str>, protocol: u32, bad_pid: bool) -> Self {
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
        std::fs::write(dir.path().join("gterm-control.token"), "fixture-token\n").unwrap();
        let listener = UnixListener::bind(dir.path().join("gterm-control.sock")).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let resizes = Arc::new(Mutex::new(Vec::new()));
        let resized = Arc::clone(&resizes);
        let hello_error = hello_error.map(str::to_owned);
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                let error = hello_error.clone();
                let resized = Arc::clone(&resized);
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut reader = BufReader::new(reader);
                    let mut line = String::new();
                    let mut pings = 0;
                    let mut snapshots = 0;
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).await.unwrap() == 0 {
                            return;
                        }
                        let request: Value = serde_json::from_str(&line).unwrap();
                        if error.as_deref() == Some("pre-io") {
                            return;
                        }
                        if error.as_deref() == Some("stall") {
                            std::future::pending::<()>().await;
                        }
                        if request["method"] == "ping" {
                            pings += 1;
                            if error.as_deref() == Some("post-io") && pings > 1 {
                                return;
                            }
                        }
                        let mut reply = match request["method"].as_str().unwrap() {
                            "hello" => match &error {
                                Some(error) if error != "post-io" => {
                                    json!({"ok": false, "error": error})
                                }
                                _ => {
                                    assert_eq!(request["control_token"], "fixture-token");
                                    json!({"ok": true, "protocol_version": protocol,
                                        "frame_protocol_version": 7,
                                        "host_epoch": "epoch-E", "version": "fixture",
                                        "capabilities": ["terminal_theme"]})
                                }
                            },
                            "ping" => json!({"ok": true, "host_epoch": "epoch-E", "generation": 2,
                                "version": "fixture", "host_pid": if bad_pid { pid + 1 } else { pid }}),
                            "list" => {
                                json!({"ok": true, "epoch": "epoch-E", "seq": 0, "terminals": []})
                            }
                            "snapshot" => {
                                snapshots += 1;
                                match request["host_terminal_id"].as_str().unwrap() {
                                    "gone" => json!({"ok": false, "error": "not_found"}),
                                    "busy-once" if snapshots == 1 => {
                                        json!({"ok": false, "error": "capture_busy"})
                                    }
                                    _ => json!({"ok": true, "mode": request["mode"],
                                        "text": "scrollback", "truncated": false,
                                        "dropped_bytes": 0, "total_bytes": 10}),
                                }
                            }
                            "resize" => {
                                resized.lock().unwrap().push(json!([
                                    request["host_terminal_id"],
                                    request["rows"],
                                    request["cols"]
                                ]));
                                match request["host_terminal_id"].as_str().unwrap() {
                                    "gone" => json!({"ok": false, "error": "not_found"}),
                                    _ => json!({"ok": true}),
                                }
                            }
                            method => panic!("lifecycle must not mutate host: {method}"),
                        };
                        reply["id"] = request["id"].clone();
                        let mut bytes = serde_json::to_vec(&reply).unwrap();
                        bytes.push(b'\n');
                        if writer.write_all(&bytes).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            dir,
            process,
            connections,
            resizes,
            task,
        }
    }

    fn options(&self) -> HostOptions {
        HostOptions {
            socket_dir: self.dir.path().to_owned(),
            binary_path: self.dir.path().join("gterm"),
            machine_id: "10000000-0000-4000-8000-000000000001".into(),
            health_interval: Duration::from_secs(60),
            ..HostOptions::default()
        }
    }

    fn alive(&mut self) -> bool {
        let status = self.process.try_wait().unwrap();
        if let Some(status) = status {
            eprintln!(
                "identity fixture pid={} exited: {status:?}",
                self.process.id()
            );
        }
        status.is_none()
    }
}

#[cfg(unix)]
impl Drop for HostFixture {
    fn drop(&mut self) {
        self.task.abort();
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[cfg(unix)]
fn binding(machine: &str, epoch: &str) -> EpochBinding {
    EpochBinding {
        machine_id: machine.into(),
        project_id: "project-A".into(),
        host_epoch: epoch.into(),
        state: "live".into(),
    }
}

#[tokio::test]
#[cfg(unix)]
async fn same_epoch_adopts_singleflight() {
    let mut host = HostFixture::new(None, 1, false).await;
    let token = std::fs::read(host.dir.path().join("gterm-control.token")).unwrap();
    let socket = std::fs::metadata(host.dir.path().join("gterm-control.sock")).unwrap();
    let supervisor = HostSupervisor::new(
        host.options(),
        Arc::new(Rows(vec![binding(
            "10000000-0000-4000-8000-000000000001",
            "epoch-E",
        )])),
    );
    let (first, second) = tokio::join!(supervisor.start(), supervisor.start());
    let first = first.unwrap();
    assert_eq!(second.unwrap(), first);
    assert_eq!(first.pid, host.process.id());
    assert_eq!(first.epoch, "epoch-E");
    assert!(first.adopted);
    let record = supervisor.record();
    assert_eq!(record.last.as_ref(), Some(&first));
    assert_eq!(record.frame_protocol_version, Some(7));
    assert_eq!(record.capabilities, ["terminal_theme"]);
    assert_eq!(record.spawned, 0);
    assert_eq!(record.backoff, Duration::ZERO);
    assert_eq!(host.connections.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read(host.dir.path().join("gterm-control.token")).unwrap(),
        token
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::metadata(host.dir.path().join("gterm-control.sock"))
            .unwrap()
            .ino(),
        socket.ino()
    );
    supervisor.stop().await;
    assert!(host.alive());
}

#[tokio::test]
#[cfg(unix)]
async fn reconciled_claim_inventory_authenticates_the_host_and_checks_the_database_lease()
-> anyhow::Result<()> {
    let hub = crate::common::Hub::new().await?;
    let host = HostFixture::new(None, PROTOCOL_VERSION, false).await;
    let options = host.options();
    let machine = uuid::Uuid::parse_str(&options.machine_id)?;
    let supervisor = HostSupervisor::new(options, Arc::new(hub.epoch_authority()?));
    let expected = supervisor.start().await?;
    let (pool, fence) = hub.recovery_pool(9).await?;

    let (epochs, rows) = supervisor
        .reconciled_inventory(pool, &fence, &expected)
        .await?;
    assert_eq!(epochs.machine_id, machine);
    assert_eq!(epochs.current_epoch.as_deref(), Some("epoch-E"));
    assert!(rows.is_empty());

    let mut changed = expected.clone();
    changed.epoch = "old-epoch".into();
    let error = supervisor
        .reconciled_inventory(pool, &fence, &changed)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "terminal recovery host changed before inventory"
    );

    let stale = gobby_core::write_fence::WriteFence::new(fence.token(), 8);
    pool.rebind_fence(stale.clone());
    let error = supervisor
        .reconciled_inventory(pool, &stale, &expected)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<gobby_terminals::repository::RepositoryError>(),
        Some(gobby_terminals::repository::RepositoryError::Database(
            gobby_core::postgres_pool::TransactionError::Stale(_)
        ))
    ));
    supervisor.stop().await;
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn semantic_epoch_refusal_is_non_destructive() {
    let mut host = HostFixture::new(None, 1, false).await;
    let supervisor = HostSupervisor::new(
        host.options(),
        Arc::new(Rows(vec![binding("M2", "epoch-E")])),
    );
    assert_eq!(supervisor.start().await, Err(HostFailure::EpochRefused));
    assert!(supervisor.retry_armed());
    assert_eq!(host.connections.load(Ordering::SeqCst), 1);
    supervisor.stop().await;
    assert!(host.alive());
}

#[tokio::test]
#[cfg(unix)]
async fn route_mode_has_exactly_one_supervisor() {
    let mut host = HostFixture::new(None, 1, false).await;
    for route in [RouteBackend::Proxy, RouteBackend::Compare] {
        let latch = RouteLatch::new(route, WsRoutes::Registered).unwrap();
        let family = TerminalFamily::new(&latch, host.options(), Arc::new(Rows(vec![])));
        assert_eq!(family.mode(), SupervisorMode::Observer);
        assert!(family.start().await.unwrap().is_none());
        family.stop().await;
    }
    assert_eq!(host.connections.load(Ordering::SeqCst), 0);
    let latch = RouteLatch::new(RouteBackend::Native, WsRoutes::Registered).unwrap();
    let family = TerminalFamily::new(&latch, host.options(), Arc::new(Rows(vec![])));
    assert_eq!(family.mode(), SupervisorMode::Owner);
    assert_eq!(
        family.start().await.unwrap().unwrap().pid,
        host.process.id()
    );
    family.stop().await;
    assert!(host.alive());
}

#[tokio::test]
#[cfg(unix)]
async fn adoption_result_subtypes_are_exhaustive() {
    let cases = [
        (Some("invalid_token"), 1, false, HostFailure::TokenMismatch),
        (
            Some("unauthenticated"),
            1,
            false,
            HostFailure::Authentication,
        ),
        (
            Some("unsupported_protocol"),
            1,
            false,
            HostFailure::ProtocolMismatch,
        ),
        (None, 2, false, HostFailure::ProtocolMismatch),
        (None, 1, true, HostFailure::PidMismatch),
    ];
    for (error, protocol, bad_pid, expected) in cases {
        let mut host = HostFixture::new(error, protocol, bad_pid).await;
        let token = std::fs::read(host.dir.path().join("gterm-control.token")).unwrap();
        // Foreign bindings must never reclassify failures before coherent adoption.
        let supervisor = HostSupervisor::new(
            host.options(),
            Arc::new(Rows(vec![binding("M2", "epoch-E")])),
        );
        assert_eq!(supervisor.start().await, Err(expected));
        assert!(supervisor.retry_armed());
        assert_eq!(host.connections.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(host.dir.path().join("gterm-control.token")).unwrap(),
            token
        );
        supervisor.stop().await;
        assert!(
            host.alive(),
            "fixture exited: error={error:?}, protocol={protocol}, bad_pid={bad_pid}, status={:?}",
            host.process.try_wait().unwrap()
        );
    }
    let mut host = HostFixture::new(Some("pre-io"), 1, false).await;
    let supervisor = HostSupervisor::new(host.options(), Arc::new(Rows(vec![])));
    assert!(matches!(
        supervisor.start().await,
        Err(HostFailure::PreAdoptionIo(_))
    ));
    supervisor.stop().await;
    assert!(host.alive());

    let mut host = HostFixture::new(Some("post-io"), 1, false).await;
    let mut options = host.options();
    options.health_interval = Duration::from_millis(20);
    let supervisor = HostSupervisor::new(options, Arc::new(Rows(vec![])));
    let mut status = supervisor.subscribe();
    supervisor.start().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                &*status.borrow_and_update(),
                HostStatus::Unavailable(HostFailure::PostAdoptionIo(_))
            ) {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(supervisor.retry_armed());
    supervisor.stop().await;
    assert!(host.alive());

    let absent = TempDir::new().unwrap();
    let options = HostOptions {
        socket_dir: absent.path().to_owned(),
        binary_path: absent.path().join("missing-gterm"),
        machine_id: "10000000-0000-4000-8000-000000000001".into(),
        ..HostOptions::default()
    };
    let supervisor = HostSupervisor::new(options, Arc::new(Rows(vec![])));
    assert_eq!(supervisor.start().await, Err(HostFailure::GtermMissing));
    supervisor.stop().await;
    assert!(!absent.path().join("gterm-control.token").exists());

    let mut host = HostFixture::new(Some("stall"), 1, false).await;
    let supervisor = HostSupervisor::new(host.options(), Arc::new(Rows(vec![])));
    let before = tokio::time::Instant::now();
    assert_eq!(supervisor.start().await, Err(HostFailure::HostStartTimeout));
    assert!(before.elapsed() <= Duration::from_millis(2800));
    assert!(supervisor.retry_armed());
    supervisor.stop().await;
    assert!(host.alive());
}

/// A live row on the fixture host.
fn hosted(host_terminal_id: &str) -> Terminal {
    Terminal {
        state: State::Live,
        host_epoch: Some("epoch-E".into()),
        locator: Some(json!({"host_terminal_id": host_terminal_id})),
        ..terminal()
    }
}

#[tokio::test]
#[cfg(unix)]
async fn attach_locates_a_terminal_on_the_live_host() {
    let host = HostFixture::new(None, 1, false).await;
    let attach = HostAttach::new(host.options());
    assert_eq!(
        attach.locate(&hosted("pane")).await,
        Ok(Locator {
            host_epoch: "epoch-E".into(),
            generation: Some(2),
            frame_socket: host.dir.path().join("gterm-frames.sock"),
            host_terminal_id: Some("pane".into()),
            capabilities: vec!["terminal_theme".into()],
        })
    );

    let mut stale = hosted("pane");
    stale.host_epoch = Some("epoch-D".into());
    let mut unhosted = hosted("pane");
    unhosted.host_epoch = None;
    let mut unreadable = hosted("pane");
    unreadable.locator = Some(json!({"host_terminal_id": 7}));
    for (row, failure) in [
        (stale, AttachFailure::HostEpochStale),
        (unhosted, AttachFailure::HostNotReady),
        (unreadable, AttachFailure::LocatorFailed),
    ] {
        assert_eq!(attach.locate(&row).await, Err(failure));
    }
}

/// A relay retries only a host that accepts and stays silent.
#[tokio::test]
#[cfg(unix)]
async fn attach_tells_a_silent_host_from_an_absent_one() {
    let absent = TempDir::new().unwrap();
    let options = HostOptions {
        socket_dir: absent.path().to_owned(),
        ..HostOptions::default()
    };
    let refusing = HostFixture::new(Some("unauthenticated"), 1, false).await;
    let silent = HostFixture::new(Some("stall"), 1, false).await;
    for (options, failure) in [
        (options, AttachFailure::HostUnavailable),
        (refusing.options(), AttachFailure::HostUnavailable),
        (silent.options(), AttachFailure::HostNotReady),
    ] {
        let located = HostAttach::new(options).locate(&hosted("pane")).await;
        assert_eq!(located, Err(failure));
    }
}

#[tokio::test]
#[cfg(unix)]
async fn attach_history_retries_a_busy_capture_and_is_empty_for_a_gone_terminal() {
    let host = HostFixture::new(None, 1, false).await;
    let attach = HostAttach::new(host.options());
    let busy = attach.history(&hosted("busy-once"), 500).await.unwrap();
    assert_eq!(
        (busy.mode.as_str(), busy.text.as_str()),
        ("ansi", "scrollback")
    );
    let gone = attach.history(&hosted("gone"), 500).await.unwrap();
    assert_eq!((gone.text.as_str(), gone.total_bytes), ("", Some(0)));
    let mut stale = hosted("pane");
    stale.host_epoch = Some("epoch-D".into());
    assert_eq!(attach.history(&stale, 500).await, Err(EffectUnavailable));
}

#[tokio::test]
#[cfg(unix)]
async fn a_resize_reaches_only_the_host_incarnation_the_row_names() {
    let host = HostFixture::new(None, 1, false).await;
    let attach = HostAttach::new(host.options());
    let mut stale = hosted("pane");
    stale.host_epoch = Some("epoch-D".into());
    let mut unhosted = hosted("pane");
    unhosted.locator = None;
    for row in [stale, unhosted] {
        assert_eq!(attach.resize(&row, 30, 96).await, Err(EffectUnavailable));
    }
    assert!(host.resizes.lock().unwrap().is_empty());

    assert_eq!(attach.resize(&hosted("pane"), 30, 96).await, Ok(()));
    // A resize the host refuses is no success.
    let gone = attach.resize(&hosted("gone"), 30, 96).await;
    assert_eq!(gone, Err(EffectUnavailable));
    assert_eq!(
        *host.resizes.lock().unwrap(),
        [json!(["pane", 30, 96]), json!(["gone", 30, 96])]
    );
}

#[cfg(unix)]
async fn read_client_message(stream: &mut UnixStream) -> ClientMessage {
    let mut frame = vec![0; 4];
    stream.read_exact(&mut frame).await.unwrap();
    let length = u32::from_le_bytes(frame[..4].try_into().unwrap());
    frame.resize(4 + usize::try_from(length).unwrap(), 0);
    stream.read_exact(&mut frame[4..]).await.unwrap();
    decode_frame(&frame).unwrap()
}

#[cfg(unix)]
fn frame_attach_fixture() -> (TempDir, HostAttach, Locator) {
    let home = TempDir::new().unwrap();
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        "api_key: fixture-secret\n",
    )
    .unwrap();
    let options = HostOptions {
        socket_dir: home.path().to_owned(),
        gobby_home: Some(home.path().to_owned()),
        ..HostOptions::default()
    };
    let locator = Locator {
        host_epoch: "epoch-E".into(),
        generation: Some(2),
        frame_socket: home.path().join("gterm-frames.sock"),
        host_terminal_id: Some("pane".into()),
        capabilities: Vec::new(),
    };
    (home, HostAttach::new(options), locator)
}

#[cfg(unix)]
async fn welcome_frame_peer(stream: &mut UnixStream, epoch: &str) {
    let ClientMessage::Hello {
        encoding,
        local_token,
        cols,
        rows,
        ..
    } = read_client_message(stream).await
    else {
        panic!("a frame connection starts with a hello");
    };
    assert_eq!(encoding, RenderEncoding::TerminalAnsi);
    assert_eq!(local_token, "fixture-secret");
    assert_eq!((cols, rows), (80, 24));
    let welcome = ServerMessage::Welcome {
        host_epoch: epoch.into(),
    };
    stream
        .write_all(&encode_frame(&welcome).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn attach_opens_an_authenticated_frame_stream() {
    assert_eq!(
        authenticated_frame_attach_request(Vec::new()).await,
        ClientMessage::AttachTerminal {
            host_terminal_id: "pane".into(),
            reservation_id: None,
        },
        "an older host needs the ordinary attachment command"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn attach_attributes_a_proxy_spectator_on_a_capable_host() {
    assert_eq!(
        authenticated_frame_attach_request(vec!["proxy_attachment_counts".into()]).await,
        ClientMessage::AttachProxyTerminal {
            host_terminal_id: "pane".into(),
        },
        "the relay must attribute its stream to a proxy spectator"
    );
}

#[cfg(unix)]
async fn authenticated_frame_attach_request(capabilities: Vec<String>) -> ClientMessage {
    let (_home, attach, mut locator) = frame_attach_fixture();
    locator.capabilities = capabilities;
    let absent = attach.open(&locator, RenderEncoding::TerminalAnsi).await;
    assert_eq!(absent.err(), Some(AttachFailure::HostUnavailable));

    let listener = UnixListener::bind(&locator.frame_socket).unwrap();
    let output = ServerMessage::Terminal(TerminalFrame {
        seq: 1,
        width: 80,
        height: 24,
        full: true,
        bytes: b"output".to_vec(),
    });
    let sent = encode_frame(&output).unwrap();
    let payload = sent[4..].to_vec();
    let (request_seen, request_received) = oneshot::channel();
    let (allow_ack, send_ack) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        welcome_frame_peer(&mut stream, "epoch-E").await;
        request_seen
            .send(read_client_message(&mut stream).await)
            .unwrap();
        send_ack.await.unwrap();
        let mut reply = encode_frame(&ServerMessage::Attached {
            created: false,
            host_terminal_id: "pane".into(),
            host_attachment_id: 1,
        })
        .unwrap();
        reply.extend_from_slice(&sent);
        stream.write_all(&reply).await.unwrap();
        drop(stream);

        let (mut replaced, _) = listener.accept().await.unwrap();
        welcome_frame_peer(&mut replaced, "epoch-D").await;
    });
    let opening = attach.open(&locator, RenderEncoding::TerminalAnsi);
    tokio::pin!(opening);
    let attach_request = tokio::select! {
        biased;
        _ = &mut opening => panic!("frame stream opened before the host acknowledgement"),
        seen = request_received => seen.unwrap(),
    };
    allow_ack.send(()).unwrap();
    let mut stream = opening.await.unwrap();
    let frame = stream.recv().await.unwrap();
    assert_eq!(frame.message, output);
    assert_eq!(frame.raw, payload);
    assert!(matches!(stream.recv().await, Err(FrameError::Closed)));

    let replaced = attach.open(&locator, RenderEncoding::TerminalAnsi).await;
    assert_eq!(replaced.err(), Some(AttachFailure::ProxyStartFailed));
    server.await.unwrap();
    attach_request
}

#[tokio::test]
#[cfg(unix)]
async fn attach_returns_host_capacity_refusal_and_closes_the_stream() {
    let (_home, attach, locator) = frame_attach_fixture();
    let listener = UnixListener::bind(&locator.frame_socket).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        welcome_frame_peer(&mut stream, "epoch-E").await;
        assert!(matches!(
            read_client_message(&mut stream).await,
            ClientMessage::AttachTerminal { .. }
        ));
        let reply = encode_frame(&ServerMessage::Error {
            code: "capacity".into(),
            message: None,
        })
        .unwrap();
        stream.write_all(&reply).await.unwrap();
        let mut leftover = [0_u8; 1];
        let bytes = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut leftover))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, 0, "refused frame stream must close");
    });
    let refusal = attach
        .open(&locator, RenderEncoding::TerminalAnsi)
        .await
        .err()
        .map(AttachFailure::code);
    assert_eq!(refusal, Some("capacity"));
    server.await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn explicit_drain_uses_existing_host_shutdown_wire() -> anyhow::Result<()> {
    let (client_stream, host_stream) = tokio::io::duplex(4096);
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(host_stream);
        let mut read = BufReader::new(read);
        let mut line = String::new();
        read.read_line(&mut line).await?;
        let hello: Value = serde_json::from_str(&line)?;
        assert_eq!(hello["method"], "hello");
        write
            .write_all(
                b"{\"id\":\"1\",\"ok\":true,\"protocol_version\":1,\"host_epoch\":\"epoch-E\",\"version\":\"fixture\"}\n",
            )
            .await?;
        for (id, grace_ms) in [(2, 0), (3, 1250)] {
            line.clear();
            read.read_line(&mut line).await?;
            let request: Value = serde_json::from_str(&line)?;
            assert_eq!(
                request,
                json!({"id": id.to_string(), "method": "host_shutdown",
                    "grace_ms": grace_ms, "operation_seq": id - 1})
            );
            let reply = json!({"id": id.to_string(), "ok": true, "draining": true});
            write.write_all(format!("{reply}\n").as_bytes()).await?;
        }
        anyhow::Ok(())
    });
    let mut client = ControlClient::new(client_stream);
    client.hello("fixture-token").await?;
    for grace_ms in [0, 1250] {
        let reply = tokio::time::timeout(READY_DEADLINE, client.host_shutdown(grace_ms)).await??;
        assert_eq!(reply["draining"], true);
    }
    server.await??;
    Ok(())
}

struct OwnedHubSchema {
    admin_url: String,
    schema: String,
}

impl OwnedHubSchema {
    async fn new() -> anyhow::Result<Self> {
        let admin_url = crate::common::test_database_url()?;
        let fixture = Self {
            admin_url,
            schema: format!("gobby_terminals_{}", uuid::Uuid::new_v4().simple()),
        };
        let url = fixture.admin_url.clone();
        let schema = fixture.schema.clone();
        tokio::task::spawn_blocking(move || {
            let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
            admin.batch_execute(&format!(
                "SET statement_timeout = 5000;
                 CREATE SCHEMA {schema};
                 CREATE TABLE {schema}.terminals (
                     machine_id text NOT NULL, project_id uuid NOT NULL,
                     host_epoch text, state text NOT NULL, backend text NOT NULL);
                 CREATE TABLE {schema}.config_store (key text PRIMARY KEY, value text NOT NULL);
                 GRANT USAGE ON SCHEMA {schema} TO gobby_daemon_runtime;
                 GRANT SELECT ON {schema}.terminals TO gobby_daemon_runtime;
                 GRANT SELECT ON {schema}.config_store TO gobby_daemon_runtime;
                 INSERT INTO {schema}.terminals VALUES
                 ('10000000-0000-4000-8000-000000000001', '00000000-0000-0000-0000-000000000001', 'epoch-E', 'live', 'native'),
                 ('10000000-0000-4000-8000-000000000001', '00000000-0000-0000-0000-000000000002', 'epoch-E', 'orphaned', 'native'),
                     ('M2', '00000000-0000-0000-0000-000000000001', 'other-epoch', 'live', 'native'),
             ('M2', '00000000-0000-0000-0000-000000000001', NULL, 'live', 'unmanaged');"
            ))?;
            let epochs = include_str!("../../gcore/assets/schema/migrations/468_terminal_host_epochs.sql");
            admin.batch_execute(&epochs.replace("public.", &format!("{schema}.")))?;
            anyhow::Ok(())
        })
        .await??;
        Ok(fixture)
    }

    fn pool(&self) -> anyhow::Result<gobby_core::postgres_pool::Pool> {
        Ok(gobby_core::postgres_pool::Pool::build(
            &self.database_url(),
            gobby_core::postgres_pool::PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-terminal-lifecycle-test".into(),
                acquire_timeout: READY_DEADLINE,
            },
        )?)
    }

    fn database_url(&self) -> String {
        format!(
            "{}?options=-c%20search_path%3D{}",
            self.admin_url, self.schema
        )
    }

    #[cfg(unix)]
    async fn bind_foreign_epoch(&self) -> anyhow::Result<()> {
        let url = self.admin_url.clone();
        let schema = self.schema.clone();
        tokio::task::spawn_blocking(move || {
            let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
            admin.execute(
                &format!(
                    "INSERT INTO {schema}.terminals VALUES
                     ('M2', '00000000-0000-0000-0000-000000000001', $1, 'live', 'native')"
                ),
                &[&"epoch-E"],
            )?;
            anyhow::Ok(())
        })
        .await??;
        Ok(())
    }
}

impl Drop for OwnedHubSchema {
    fn drop(&mut self) {
        let url = self.admin_url.clone();
        let schema = self.schema.clone();
        let cleanup = std::thread::spawn(move || {
            let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
            admin.batch_execute(&format!(
                "SET statement_timeout = 5000; DROP SCHEMA IF EXISTS {schema} CASCADE"
            ))?;
            anyhow::Ok(())
        })
        .join();
        if !std::thread::panicking() {
            cleanup
                .expect("isolated schema cleanup thread")
                .expect("isolated schema cleanup");
        }
    }
}

#[tokio::test]
async fn host_options_use_configured_attachment_limits() -> anyhow::Result<()> {
    let fixture = OwnedHubSchema::new().await?;
    let pool = fixture.pool()?;
    let home = tempfile::tempdir()?;
    let options = HostOptions::from_pool(&pool, home.path(), "test-node".into())
        .await?
        .expect("host enabled by default");
    assert!(options.spawn_args.is_empty());
    let url = fixture.admin_url.clone();
    let schema = fixture.schema.clone();
    tokio::task::spawn_blocking(move || {
        let mut admin = gobby_core::postgres::connect_readwrite(&url)?;
        admin.batch_execute(&format!(
            "INSERT INTO {schema}.config_store VALUES
             ('terminal_host.max_attachments_total', '12'),
             ('terminal_host.max_attachments_per_terminal', '3');"
        ))?;
        anyhow::Ok(())
    })
    .await??;
    let options = HostOptions::from_pool(&pool, home.path(), "test-node".into())
        .await?
        .expect("host enabled");
    assert_eq!(
        options.spawn_args,
        [
            "--max-attachments-total",
            "12",
            "--max-attachments-per-terminal",
            "3"
        ]
    );
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn postgres_epoch_bindings_drive_adoption_and_refusal() -> anyhow::Result<()> {
    let fixture = OwnedHubSchema::new().await?;
    let authority = Arc::new(PostgresEpochAuthority::new(fixture.pool()?));
    let bindings = authority.bindings("epoch-E").await?;
    assert_eq!(bindings.len(), 2);
    assert!(
        bindings
            .iter()
            .all(|row| row.machine_id == "10000000-0000-4000-8000-000000000001")
    );
    assert!(
        bindings
            .iter()
            .any(|row| row.state == "live"
                && row.project_id == "00000000-0000-0000-0000-000000000001")
    );
    assert!(bindings.iter().any(|row| row.state == "orphaned"));
    assert!(authority.bindings("unbound-epoch").await?.is_empty());

    let mut host = HostFixture::new(None, 1, false).await;
    let supervisor = HostSupervisor::new(host.options(), authority.clone());
    assert_eq!(supervisor.start().await?.epoch, "epoch-E");
    supervisor.stop().await;
    fixture.bind_foreign_epoch().await?;
    let supervisor = HostSupervisor::new(host.options(), authority);
    assert_eq!(supervisor.start().await, Err(HostFailure::EpochRefused));
    assert!(supervisor.retry_armed());
    supervisor.stop().await;
    assert!(host.alive());
    assert_eq!(host.connections.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn shutdown_cancels_inflight_start_callers() {
    let mut host = HostFixture::new(Some("stall"), 1, false).await;
    let supervisor = Arc::new(HostSupervisor::new(host.options(), Arc::new(Rows(vec![]))));
    let first = {
        let owner = supervisor.clone();
        tokio::spawn(async move { owner.start().await })
    };
    let second = {
        let owner = supervisor.clone();
        tokio::spawn(async move { owner.start().await })
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while host.connections.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("start reached handshake");
    supervisor.stop().await;
    assert_eq!(first.await.unwrap(), Err(HostFailure::Stopped));
    assert_eq!(second.await.unwrap(), Err(HostFailure::Stopped));
    assert!(!supervisor.retry_armed());
    assert_eq!(*supervisor.subscribe().borrow(), HostStatus::Stopped);
    assert_eq!(host.connections.load(Ordering::SeqCst), 1);
    assert!(host.alive());
}

#[tokio::test]
#[cfg(unix)]
async fn health_pidfile_io_keeps_post_adoption_type() {
    let mut host = HostFixture::new(None, 1, false).await;
    let mut options = host.options();
    options.health_interval = Duration::from_millis(50);
    let supervisor = HostSupervisor::new(options, Arc::new(Rows(vec![])));
    let mut status = supervisor.subscribe();
    supervisor.start().await.unwrap();
    tokio::fs::remove_file(host.dir.path().join("gterm.pid"))
        .await
        .unwrap();
    let failure = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let HostStatus::Unavailable(failure) = status.borrow_and_update().clone() {
                return failure;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(failure, HostFailure::PostAdoptionIo(_)),
        "health pidfile I/O follows coherent adoption: {failure:?}"
    );
    supervisor.stop().await;
    assert!(host.alive(), "health identity loss must preserve the host");
}
#[tokio::test]
#[cfg(unix)]
async fn socket_path_preflight_checks_byte_limit_before_starting() {
    let limit = if cfg!(any(target_os = "linux", target_os = "android")) {
        107
    } else {
        103
    };
    let filename = "gterm-control.sock";
    let directory_len = limit - filename.len() - 1;
    let options = HostOptions {
        socket_dir: std::path::PathBuf::from("x".repeat(directory_len)),
        binary_path: std::path::PathBuf::from("/missing-gterm-for-socket-path-test"),
        ..HostOptions::default()
    };
    let at_limit = HostSupervisor::new(options.clone(), Arc::new(Rows(Vec::new())));
    assert!(matches!(
        at_limit.start().await,
        Err(HostFailure::GtermMissing)
    ));
    at_limit.stop().await;

    let options = HostOptions {
        socket_dir: std::path::PathBuf::from(format!("{}é", "x".repeat(directory_len - 1))),
        ..options
    };
    let path = options.socket_dir.join(filename);
    let over_limit = HostSupervisor::new(options, Arc::new(Rows(Vec::new())));
    let message = over_limit
        .start()
        .await
        .expect_err("invalid socket path")
        .to_string();
    assert!(
        !over_limit.retry_armed(),
        "invalid configuration must not start a supervisor"
    );
    assert!(matches!(
        &*over_limit.subscribe().borrow(),
        gobby_terminals::host::HostStatus::Unavailable(HostFailure::PreAdoptionIo(_))
    ));
    assert!(message.contains(&path.display().to_string()), "{message}");
    assert!(
        message.contains(&format!("{} bytes", limit + 1)),
        "{message}"
    );
    assert!(
        message.contains(&format!("limit {limit} bytes")),
        "{message}"
    );
    assert!(message.contains("terminal_host.socket_dir"), "{message}");
}

#[cfg(windows)]
#[tokio::test]
async fn unsupported_host_refuses_before_epoch_authority() -> anyhow::Result<()> {
    use gobby_terminals::host::EpochSnapshot;
    use uuid::Uuid;

    struct UnusedAuthority;

    impl EpochAuthority for UnusedAuthority {
        fn bindings<'a>(
            &'a self,
            _epoch: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<EpochBinding>, HostFailure>> + Send + 'a>>
        {
            panic!("unsupported host read epoch bindings");
        }

        fn observe_epoch<'a>(
            &'a self,
            _machine: Uuid,
            _epoch: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), HostFailure>> + Send + 'a>> {
            panic!("unsupported host observed an epoch");
        }

        fn observe_exit<'a>(
            &'a self,
            _machine: Uuid,
            _epoch: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), HostFailure>> + Send + 'a>> {
            panic!("unsupported host recorded an epoch exit");
        }

        fn epoch_snapshot(
            &self,
            _machine: Uuid,
        ) -> Pin<Box<dyn Future<Output = Result<EpochSnapshot, HostFailure>> + Send + '_>> {
            panic!("unsupported host read an epoch snapshot");
        }
    }

    let temp = tempfile::tempdir()?;
    let options = HostOptions {
        socket_dir: temp.path().join("host"),
        binary_path: temp.path().join("gterm.exe"),
        machine_id: Uuid::new_v4().to_string(),
        ..HostOptions::default()
    };
    let supervisor = HostSupervisor::new(options.clone(), Arc::new(UnusedAuthority));
    let status = supervisor.subscribe();
    let start_error = supervisor
        .start()
        .await
        .expect_err("unsupported host start");
    assert_eq!(start_error, HostFailure::UnsupportedPlatform);
    assert_eq!(start_error.to_string(), "unsupported_platform");
    let unavailable = HostStatus::Unavailable(HostFailure::UnsupportedPlatform);
    assert_eq!(*status.borrow(), unavailable);
    assert!(!supervisor.retry_armed());

    let drain = HostSupervisor::new(options, Arc::new(UnusedAuthority));
    let status = drain.subscribe();
    assert_eq!(drain.drain().await, Err(HostFailure::UnsupportedPlatform));
    assert_eq!(*status.borrow(), unavailable);
    assert!(!drain.retry_armed());
    assert!(!temp.path().join("host").try_exists()?);
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn unsupported_host_attach_has_no_locator() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let attach = HostAttach::new(HostOptions {
        socket_dir: temp.path().join("host"),
        ..HostOptions::default()
    });
    assert!(matches!(
        attach.locate(&hosted("ht-1")).await,
        Err(AttachFailure::HostUnavailable)
    ));
    assert!(matches!(
        attach.locate(&terminal()).await,
        Err(AttachFailure::HostUnavailable)
    ));
    Ok(())
}
