//! Attach mode: the client talks to a running Codex daemon over the WebSocket that
//! `codex app-server --listen unix://PATH` serves, and spawns no child. The fake daemon
//! below accepts WebSocket clients on a unix socket and hands each one to the test,
//! which plays the daemon's side frame by frame.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::{SinkExt, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use super::*;

const WAIT: Duration = Duration::from_secs(5);
const SECRET: &str = "synthetic-attach-secret";

type Peer = WebSocketStream<UnixStream>;
/// One attach-refused setting: its field name and how a case sets it.
type Setting = (&'static str, fn(&mut CodexLaunchOptions));

/// A fake daemon listening in its own directory, which is also the client's whole
/// `PATH`: no `codex` executable can be found there, so a client that spawns instead of
/// attaching fails to start.
struct Daemon {
    dir: tempfile::TempDir,
    socket: PathBuf,
    peers: mpsc::UnboundedReceiver<Peer>,
    /// Connections accepted on the socket, WebSocket or not.
    accepted: Arc<AtomicUsize>,
}

impl Daemon {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("codex.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (sender, peers) = mpsc::unbounded_channel();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                if let Ok(peer) = tokio_tungstenite::accept_async(stream).await {
                    let _ = sender.send(peer);
                }
            }
        });
        Self {
            dir,
            socket,
            peers,
            accepted,
        }
    }

    async fn peer(&mut self) -> Peer {
        timeout(WAIT, self.peers.recv())
            .await
            .expect("no client attached to the daemon socket")
            .unwrap()
    }
}

fn attach(socket: &Path, path_dir: &Path) -> CodexLaunchOptions {
    CodexLaunchOptions {
        daemon_socket: Some(socket.to_path_buf()),
        parent_env: [
            ("PATH".into(), path_dir.as_os_str().to_owned()),
            ("GOBBY_TEST_TOKEN".into(), SECRET.into()),
        ]
        .into_iter()
        .collect(),
        ..CodexLaunchOptions::default()
    }
}

/// The next frame, which must be text holding exactly one JSON-RPC message.
async fn frame(peer: &mut Peer) -> Value {
    let message = timeout(WAIT, peer.next())
        .await
        .expect("no frame from the client")
        .expect("the client closed the connection")
        .unwrap();
    let Message::Text(text) = message else {
        panic!("expected a text frame, got {message:?}");
    };
    serde_json::from_str(&text).expect("a frame holds one JSON message")
}

async fn send(peer: &mut Peer, value: Value) {
    peer.send(Message::text(value.to_string())).await.unwrap();
}

/// Play the daemon's side of `initialize` and return the attached client.
async fn attached(daemon: &mut Daemon) -> (CodexClient, Peer) {
    let connecting = tokio::spawn(CodexClient::connect(
        attach(&daemon.socket, daemon.dir.path()),
        CodexCallbacks::default(),
    ));
    let mut peer = daemon.peer().await;
    let initialize = frame(&mut peer).await;
    assert_eq!(initialize["method"], "initialize");
    send(&mut peer, json!({"id": initialize["id"], "result": {}})).await;
    assert_eq!(frame(&mut peer).await["method"], "initialized");
    let client = timeout(WAIT, connecting).await.unwrap().unwrap().unwrap();
    (client, peer)
}

/// The message of the start failure `connect` must return: a `ClientError::Launch`.
async fn start_error(options: CodexLaunchOptions) -> String {
    let error = timeout(
        WAIT,
        CodexClient::connect(options, CodexCallbacks::default()),
    )
    .await
    .expect("connect did not finish")
    .err()
    .expect("connect succeeded");
    match error {
        ClientError::Launch(message) => message,
        other => panic!("expected a start failure, got {other:?}"),
    }
}

#[tokio::test]
async fn attach_initializes_over_a_websocket_on_the_daemon_socket() {
    let mut daemon = Daemon::start();
    let (client, _peer) = attached(&mut daemon).await;
    assert_eq!(client.state(), CodexConnectionState::Connected);
    client.stop().await.unwrap();
}

#[tokio::test]
async fn requests_and_server_messages_travel_one_per_text_frame() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached(&mut daemon).await;
    let (notes, mut noted) = mpsc::unbounded_channel();
    let handler: CodexNotificationCallback = Arc::new(move |note: CodexNotification| {
        let _ = notes.send(note.params);
        Box::pin(async { Ok(()) })
    });
    client.add_notification_handler("note", handler);
    let approval: CodexApprovalCallback = Arc::new(|method: String, params: Value| {
        Box::pin(async move { Ok(json!({"method": method, "threadId": params["threadId"]})) })
    });
    client.register_approval_handler(approval);

    let daemon_side = async {
        let request = frame(&mut peer).await;
        assert_eq!(request["method"], "account/status");
        send(&mut peer, json!({"method": "note", "params": {"n": 1}})).await;
        let ask = json!({
            "id": 77,
            "method": "item/commandExecution/requestApproval",
            "params": {"threadId": "thread-9"},
        });
        send(&mut peer, ask).await;
        let answer = frame(&mut peer).await;
        assert_eq!(answer["id"], 77);
        assert_eq!(
            answer["result"],
            json!({"method": "item/commandExecution/requestApproval", "threadId": "thread-9"})
        );
        send(
            &mut peer,
            json!({"id": request["id"], "result": {"ok": true}}),
        )
        .await;
    };
    let (status, ()) = tokio::join!(client.account_status(), daemon_side);
    assert_eq!(status.unwrap(), json!({"ok": true}));
    let note = timeout(WAIT, noted.recv()).await.unwrap().unwrap();
    assert_eq!(note, json!({"n": 1}));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn attach_refuses_settings_that_cannot_reach_the_daemon() {
    let mut daemon = Daemon::start();
    let cases: [Setting; 6] = [
        ("command", |o| o.command = "/bin/sh".into()),
        ("global_args", |o| o.global_args = vec!["--version".into()]),
        ("config_overrides", |o| {
            o.config_overrides = vec!["model=x".into()]
        }),
        ("enabled_features", |o| {
            o.enabled_features = vec!["x".into()]
        }),
        ("disabled_features", |o| {
            o.disabled_features = vec!["x".into()]
        }),
        ("env_overrides", |o| {
            o.env_overrides = [("X".into(), "1".into())].into_iter().collect();
        }),
    ];
    for (field, set) in cases {
        let mut options = attach(&daemon.socket, daemon.dir.path());
        set(&mut options);
        let error = timeout(
            WAIT,
            CodexClient::connect(options, CodexCallbacks::default()),
        )
        .await
        .expect("connect did not finish")
        .err()
        .expect("connect succeeded");
        let ClientError::Refused(message) = &error else {
            panic!("{field}: expected a refusal, got {error}");
        };
        assert!(message.contains(field), "{field}: {message}");
    }
    // The listener accepts in arrival order, so a refused attach that had connected
    // would be counted before this one.
    let (client, _peer) = attached(&mut daemon).await;
    assert_eq!(
        daemon.accepted.load(Ordering::SeqCst),
        1,
        "a refused attach connected"
    );
    client.stop().await.unwrap();
}

#[tokio::test]
async fn stop_closes_the_connection_and_leaves_the_daemon_serving() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached(&mut daemon).await;
    // A callback that never finishes on its own. Each call owns a fresh witness and
    // hands the test a weak reference to it, so only that call keeps it alive.
    let (entered, mut entry) = mpsc::unbounded_channel();
    let handler: CodexNotificationCallback = Arc::new(move |_note: CodexNotification| {
        let witness = Arc::new(());
        let _ = entered.send(Arc::downgrade(&witness));
        Box::pin(async move {
            std::future::pending::<()>().await;
            drop(witness);
            Ok(())
        })
    });
    client.add_notification_handler("note", handler);
    send(&mut peer, json!({"method": "note", "params": {}})).await;
    let call = timeout(WAIT, entry.recv())
        .await
        .expect("the callback did not start")
        .unwrap();
    assert_eq!(call.strong_count(), 1);
    let stopping = async {
        timeout(WAIT, client.stop())
            .await
            .expect("stop did not finish")
            .unwrap();
        // Sampled the moment stop returns, before anything else can run.
        assert_eq!(
            call.strong_count(),
            0,
            "stop returned with the callback still alive"
        );
    };
    // The daemon reads the client's Close and sends its own Close back, so a client
    // that waits for the closing handshake can finish.
    let closing = async {
        let frame = timeout(WAIT, peer.next()).await.expect("no close frame");
        let _ = timeout(WAIT, peer.flush()).await;
        frame
    };
    let ((), closing) = tokio::join!(stopping, closing);
    assert!(
        matches!(closing, Some(Ok(Message::Close(_)))),
        "expected a close frame, got {closing:?}"
    );
    let (again, _peer) = attached(&mut daemon).await;
    assert_eq!(again.state(), CodexConnectionState::Connected);
    again.stop().await.unwrap();
}

#[tokio::test]
async fn a_daemon_close_is_answered_and_releases_the_socket() {
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached(&mut daemon).await;
    // Send the daemon's Close without waiting for the reply.
    peer.send(Message::Close(None)).await.unwrap();
    let reply = timeout(WAIT, peer.next())
        .await
        .expect("the client did not answer the daemon's close");
    assert!(
        matches!(reply, Some(Ok(Message::Close(_)))),
        "expected a close frame, got {reply:?}"
    );
    // The client holds no half of the socket open: the daemon reads EOF.
    let after = timeout(WAIT, peer.next())
        .await
        .expect("the client kept the socket open");
    assert!(
        !matches!(after, Some(Ok(_))),
        "expected the stream to end, got {after:?}"
    );
    client.stop().await.unwrap();
}

#[tokio::test]
async fn a_daemon_that_stops_reading_cannot_hold_a_request_or_stop() {
    // `CodexClock::Response` and `CodexClock::ForcedClose`, as `deadlines.rs` pins them.
    const RESPONSE: Duration = Duration::from_secs(60);
    const FORCED_CLOSE: Duration = Duration::from_secs(5);
    const MARGIN: Duration = Duration::from_secs(1);
    let mut daemon = Daemon::start();
    // The daemon completes initialize, then never reads again but keeps the socket.
    let (client, _peer) = attached(&mut daemon).await;
    // From here the clock is virtual and jumps whenever every task waits, so the
    // deadlines below pass at once and a missing bound fails at its outer timeout.
    tokio::time::pause();
    // One frame far larger than the socket buffers, so the write blocks.
    let key = "k".repeat(8 << 20);
    let asked = tokio::time::Instant::now();
    let answer = timeout(RESPONSE + MARGIN, client.login_with_api_key(&key))
        .await
        .expect("a blocked write outlived the request deadline");
    assert!(answer.is_err(), "a request to a stalled daemon succeeded");
    assert!(asked.elapsed() <= RESPONSE + MARGIN);
    let stopping = tokio::time::Instant::now();
    timeout(FORCED_CLOSE + MARGIN, client.stop())
        .await
        .expect("stop outlived the forced-close bound behind a blocked write")
        .unwrap();
    assert!(stopping.elapsed() <= FORCED_CLOSE + MARGIN);
}

#[tokio::test]
async fn a_write_that_outlives_the_close_bound_still_releases_the_socket() {
    use tokio::io::AsyncReadExt;

    // `CodexClock::ForcedClose`, as `deadlines.rs` pins it; well under the 60 s
    // `CodexClock::Response` that bounds the write itself.
    const FORCED_CLOSE: Duration = Duration::from_secs(5);
    const MARGIN: Duration = Duration::from_secs(1);
    let mut daemon = Daemon::start();
    let (client, mut peer) = attached(&mut daemon).await;
    let client = Arc::new(client);
    tokio::time::pause();
    // Each frame is far larger than the socket buffers. The first write holds the
    // writer while the daemon reads nothing; the second queues behind it.
    const FRAME: usize = 8 << 20;
    let write = |client: &Arc<CodexClient>| {
        let client = client.clone();
        tokio::spawn(async move { client.login_with_api_key(&"k".repeat(FRAME)).await })
    };
    let holding = write(&client);
    tokio::task::yield_now().await;
    let queued = write(&client);
    tokio::task::yield_now().await;
    // A reserved opcode is a protocol error: the client loses the connection, and its
    // close waits for the held writer until the forced-close bound expires.
    peer.get_mut().write_all(&[0x83, 0x00]).await.unwrap();
    let losing = async {
        while client.state() == CodexConnectionState::Connected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(FORCED_CLOSE, losing)
        .await
        .expect("the client did not lose the connection");
    // The close starts as the loss is published, so its bound has expired after this.
    tokio::time::sleep(FORCED_CLOSE + MARGIN).await;
    // The drain below needs socket wakeups, which a virtual clock that jumps on idle
    // would race, so real time resumes; the request's write bound is still far off.
    tokio::time::resume();
    // Now the daemon drains the socket, so the held write completes. With no stop and
    // no drop, the client must still give up the socket: the daemon reads EOF.
    let drained = timeout(WAIT, async {
        let mut buffer = vec![0; 64 << 10];
        let mut total = 0;
        loop {
            match peer.get_mut().read(&mut buffer).await {
                Ok(0) | Err(_) => return total,
                Ok(read) => total += read,
            }
        }
    });
    let total = drained
        .await
        .expect("the write kept the socket after the connection was lost");
    assert!(
        total < 2 * FRAME,
        "the queued write reached the socket after the connection was lost ({total} bytes)"
    );
    let queued = timeout(WAIT, queued).await.expect("the queued write hung");
    assert!(
        queued.unwrap().is_err(),
        "a write queued behind the lost connection succeeded"
    );
    let _ = holding.await;
    client.stop().await.unwrap();
}

#[tokio::test]
async fn a_missing_socket_fails_to_start_naming_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("absent.sock");
    let error = start_error(attach(&socket, dir.path())).await;
    assert!(error.contains(&socket.display().to_string()), "{error}");
}

#[tokio::test]
async fn a_peer_that_is_not_a_websocket_fails_to_start_naming_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("plain.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let reply = b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n";
        let _ = stream.write_all(reply).await;
    });
    let error = start_error(attach(&socket, dir.path())).await;
    assert!(error.contains(&socket.display().to_string()), "{error}");
}

impl CodexClient {
    // Tests-first shape. Route through the existing attachment until the verified
    // passive mode is implemented. This is only compiled into this test module.
    async fn connect_passive(
        options: CodexLaunchOptions,
        _expected_peer_pid: u32,
    ) -> Result<Self, ClientError> {
        Self::connect(options, CodexCallbacks::default()).await
    }

    // Tests-first adapter: the existing RPC forwards a refusal as a protocol
    // error. The passive read will translate only the matching readiness error.
    async fn passive_active_turn_id(&self, thread_id: &str) -> Result<Option<String>, ClientError> {
        let response = self
            .shared
            .request(
                "thread/turns/list",
                json!({"threadId": thread_id, "limit": 1, "itemsView": "summary"}),
            )
            .await?;
        Ok(response["data"][0]["id"].as_str().map(str::to_owned))
    }
}

#[tokio::test]
async fn passive_attachment_rejects_wrong_peer_before_websocket_upgrade() {
    let mut daemon = Daemon::start();
    let wrong_pid = std::process::id() + 1;
    let attach = CodexClient::connect_passive(attach(&daemon.socket, daemon.dir.path()), wrong_pid);

    timeout(WAIT, async {
        tokio::select! {
            result = attach => assert!(result.is_err(), "wrong peer PID is refused"),
            _ = daemon.peer() => panic!("wrong peer PID reached WebSocket upgrade"),
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn passive_attachment_never_answers_provider_approval_or_input() {
    let mut daemon = Daemon::start();
    let connecting = tokio::spawn(CodexClient::connect_passive(
        attach(&daemon.socket, daemon.dir.path()),
        std::process::id(),
    ));
    let mut peer = daemon.peer().await;
    let init = frame(&mut peer).await;
    assert_eq!(init["method"], "initialize");
    send(&mut peer, json!({"id": init["id"], "result": {}})).await;
    assert_eq!(frame(&mut peer).await["method"], "initialized");
    let client = timeout(WAIT, connecting).await.unwrap().unwrap().unwrap();

    let (notes, mut received) = mpsc::unbounded_channel();
    client.add_notification_handler(
        "thread/status/changed",
        Arc::new(move |note| {
            let _ = notes.send(note.params);
            Box::pin(async { Ok(()) })
        }),
    );
    for (id, method) in [
        (91, "item/commandExecution/requestApproval"),
        (92, "item/tool/requestUserInput"),
    ] {
        send(
            &mut peer,
            json!({"id": id, "method": method, "params": {"threadId": "owned-thread"}}),
        )
        .await;
    }
    let status = json!({"threadId":"owned-thread", "status":{"type":"active", "activeFlags":["waitingOnApproval","waitingOnUserInput"]}});
    send(
        &mut peer,
        json!({"method": "thread/status/changed", "params": status}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, received.recv()).await.unwrap().unwrap(),
        status
    );

    // Dispatch is ordered with the status notification. The existing writer's
    // drain barrier completes all request responses that were scheduled before it.
    timeout(WAIT, client.flush_request_replies()).await.unwrap();
    let server = async {
        let next = frame(&mut peer).await;
        assert_eq!(
            next["method"], "account/status",
            "provider requests produced response bytes"
        );
        send(&mut peer, json!({"id": next["id"], "result": {"ok": true}})).await;
    };
    let (response, ()) = tokio::join!(client.account_status(), server);
    assert_eq!(response.unwrap(), json!({"ok": true}));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn passive_turn_read_keeps_unmaterialized_history_unknown_and_connection_open() {
    let mut daemon = Daemon::start();
    let connecting = tokio::spawn(CodexClient::connect_passive(
        attach(&daemon.socket, daemon.dir.path()),
        std::process::id(),
    ));
    let mut peer = daemon.peer().await;
    let init = frame(&mut peer).await;
    assert_eq!(init["method"], "initialize");
    send(&mut peer, json!({"id": init["id"], "result": {}})).await;
    assert_eq!(frame(&mut peer).await["method"], "initialized");
    let client = timeout(WAIT, connecting).await.unwrap().unwrap().unwrap();

    let server = async {
        let refusal = |thread: &str| {
            json!({
                "code": -32600,
                "message": format!("thread {thread} is not materialized yet; thread/turns/list is unavailable before first user message")
            })
        };
        for reply in [
            json!({"error": refusal("owned-thread")}),
            json!({"error": refusal("different-thread")}),
            json!({"result": {"data": [{"id": "active-turn", "status": "inProgress"}]}}),
        ] {
            let request = frame(&mut peer).await;
            assert_eq!(request["method"], "thread/turns/list");
            assert_eq!(
                request["params"],
                json!({"threadId": "owned-thread", "limit": 1, "itemsView": "summary"})
            );
            let mut reply = reply;
            reply["id"] = request["id"].clone();
            send(&mut peer, reply).await;
        }
    };
    let reader = async {
        let not_ready = client.passive_active_turn_id("owned-thread").await;
        let unrelated = client.passive_active_turn_id("owned-thread").await;
        let ready = client.passive_active_turn_id("owned-thread").await;
        (not_ready, unrelated, ready)
    };
    let ((not_ready, unrelated, ready), ()) = timeout(WAIT, async { tokio::join!(reader, server) })
        .await
        .unwrap();
    client.stop().await.unwrap();
    assert!(
        matches!(not_ready, Ok(None)),
        "unmaterialized history must leave the turn unknown"
    );
    assert!(
        unrelated.is_err(),
        "a different thread's refusal is an error"
    );
    assert_eq!(ready.unwrap().as_deref(), Some("active-turn"));
}

#[tokio::test]
async fn a_daemon_that_closes_before_initialize_fails_to_start_naming_the_path() {
    let mut daemon = Daemon::start();
    let options = attach(&daemon.socket, daemon.dir.path());
    let connecting = tokio::spawn(start_error(options));
    let mut peer = daemon.peer().await;
    assert_eq!(frame(&mut peer).await["method"], "initialize");
    peer.close(None).await.unwrap();
    let error = timeout(WAIT, connecting).await.unwrap().unwrap();
    assert!(
        error.contains(&daemon.socket.display().to_string()),
        "{error}"
    );
}

#[tokio::test]
async fn an_initialize_error_from_the_daemon_is_redacted() {
    let mut daemon = Daemon::start();
    let options = attach(&daemon.socket, daemon.dir.path());
    let connecting = tokio::spawn(start_error(options));
    let mut peer = daemon.peer().await;
    let initialize = frame(&mut peer).await;
    let refusal = json!({"code": -32000, "message": format!("bad token {SECRET}")});
    send(&mut peer, json!({"id": initialize["id"], "error": refusal})).await;
    let error = timeout(WAIT, connecting).await.unwrap().unwrap();
    assert!(!error.contains(SECRET), "{error}");
    assert!(
        error.contains(&daemon.socket.display().to_string()),
        "{error}"
    );
}
