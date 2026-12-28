//! The native WebSocket transport over a real Rust-mode worker: the worker binds it with the write
//! token gdaemon sends on the supervisor pipe, and an event the worker publishes reaches a client
//! of the public `/ws` entry.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use gobby_test_support::full_daemon::FullDaemon;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

use super::{Case, POLL, admission_state, home_of, post, start, test_hub, wait_open};

/// The bound `tests/e2e/test_native_ws_transport.py` gives a worker's bind.
const BIND_WAIT: Duration = Duration::from_secs(60);
const FRAME_WAIT: Duration = Duration::from_secs(30);
const REGISTER: &str = "/api/sessions/register";
const SESSION_EVENT: &str = "session_event";

pub(super) type Socket = WebSocketStream<TcpStream>;

/// Connects and reads the welcome. With no worker bound the public entry still answers 101 and
/// then closes 1013, so only the welcome proves the bind.
async fn connect(daemon: &FullDaemon) -> Result<Socket, String> {
    let address = daemon.front_door().replace("http://", "");
    let mut request = format!("ws://{address}/ws")
        .into_client_request()
        .map_err(|error| error.to_string())?;
    let bearer = format!("Bearer {}", daemon.operator_key());
    request.headers_mut().insert(
        "authorization",
        bearer.parse().expect("the operator key is a header value"),
    );
    let stream = TcpStream::connect(&address)
        .await
        .map_err(|error| error.to_string())?;
    let (mut socket, _) = timeout(FRAME_WAIT, tokio_tungstenite::client_async(request, stream))
        .await
        .map_err(|_| "the upgrade was not answered".to_owned())?
        .map_err(|error| error.to_string())?;
    frame(&mut socket, "connection_established", |_| true).await?;
    Ok(socket)
}

/// Connects to `/ws`, retrying while the worker's bind is in flight.
pub(super) async fn connect_once_bound(daemon: &FullDaemon) -> Result<Socket, String> {
    let deadline = Instant::now() + BIND_WAIT;
    loop {
        match connect(daemon).await {
            Ok(socket) => return Ok(socket),
            Err(refusal) if Instant::now() >= deadline => return Err(refusal),
            Err(_) => tokio::time::sleep(POLL).await,
        }
    }
}

/// Reads until a frame whose `type` is `kind` and which `matches`. The error says how the socket
/// ended, or that the frame never came.
pub(super) async fn frame(
    socket: &mut Socket,
    kind: &str,
    matches: impl Fn(&Value) -> bool,
) -> Result<Value, String> {
    let found = timeout(FRAME_WAIT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text).expect("a JSON frame");
                    if value["type"] == json!(kind) && matches(&value) {
                        return Ok(value);
                    }
                }
                Some(Ok(Message::Close(close))) => {
                    return Err(format!("closed before {kind}: {close:?}"));
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(format!("failed before {kind}: {error}")),
                None => return Err(format!("ended before {kind}")),
            }
        }
    })
    .await;
    found.unwrap_or_else(|_| Err(format!("no matching {kind} frame arrived")))
}

/// The worker's bind failures, from every log file of the home.
fn bind_failures(daemon: &FullDaemon) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home_of(daemon).join("logs")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .flat_map(|text| {
            text.lines()
                .filter(|line| line.contains("Native WS bind failed"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Once the generation is open, `/ws` welcomes a client and a session registered through the
/// worker is published to it. Closed admission refuses a client the same way as a missing bind, so
/// admission is open before the first connect and is read again at a refusal.
#[test]
fn an_open_worker_binds_the_native_ws_and_its_published_event_arrives() {
    let Some(_url) = test_hub() else { return };
    let daemon = start(Case::default());
    assert!(wait_open(&daemon), "the generation opened");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a client runtime");
    let mut socket = runtime
        .block_on(connect_once_bound(&daemon))
        .unwrap_or_else(|refusal| {
            panic!(
                "/ws refused the client ({refusal}) with admission {:?}; the worker's bind \
                 failures: {:#?}",
                admission_state(&daemon),
                bind_failures(&daemon)
            )
        });
    runtime.block_on(async {
        let subscribe = json!({"type": "subscribe", "events": [SESSION_EVENT]});
        socket
            .send(Message::Text(subscribe.to_string().into()))
            .await
            .expect("send the subscription");
        frame(&mut socket, "subscribe_success", |_| true)
            .await
            .expect("the subscription is confirmed");
    });

    let machine = std::fs::read_to_string(home_of(&daemon).join("machine_id"))
        .expect("the harness home names its machine");
    let registered = post(
        &daemon,
        REGISTER,
        &json!({
            "external_id": uuid::Uuid::new_v4().to_string(),
            "machine_id": machine.trim(),
            "source": "claude",
            "cwd": daemon.home().join("project").display().to_string(),
        }),
    );
    let Some((200, body)) = &registered else {
        panic!("the worker registers a session: {registered:?}");
    };
    let session = body["id"].clone();
    assert!(session.is_string(), "the answer names the session: {body}");
    runtime
        .block_on(frame(&mut socket, SESSION_EVENT, |event| {
            event["session_id"] == session
        }))
        .expect("the published event arrives");

    drop(socket);
    let report = daemon.teardown().expect("teardown");
    assert!(!report.processes_alive_at_drop);
}
