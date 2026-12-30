//! A6.5: the Discord gateway is owned by the published generation.
//!
//! The composed row drives activation, ingress, REST egress, replacement, a dropped
//! publication and `stop()` against loopback REST and gateway fakes. The admitted-write drain
//! (G2c) is its own direct-runner row over a held in-memory recorder (Amendment 9).
//! The closure rows drive the production `providers.rs` runner directly under a test-owned
//! gate, with that recorder as the bound sink's inner sink; they use no runtime abort.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use gobby_comms::adapter::{AdapterError, ChannelAdapter, OutboundMessage, SecretLookup};
use gobby_comms::model::ChannelConfig;
use gobby_comms::platform_http::MAX_RETRY_WAIT;
use gobby_comms::runtime::{ActivationError, ActiveChannels, AdapterFactory, Gate};
use gobby_daemon::comms_activation::providers::{
    DiscordLoopback, LoopbackEndpoints, ProviderAdapters,
};
use gobby_daemon::logging::{self, LogSettings};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{WebSocketStream, accept_async};

use super::fixtures::{Recorder, Rig, RigOptions, WAIT, channel};
use super::rate_limits::{assert_hold, replies};

const NAME: &str = "a6-discord";
const TOKEN_NAME: &str = "A6_DISCORD_BOT_TOKEN";
const TOKEN: &str = "a6-synthetic-discord-bot-token";
const KEY_NAME: &str = "A6_DISCORD_PUBLIC_KEY";
/// The installed application: ingress admits only an interaction that names it.
const APP_ID: &str = "a6-synthetic-application";
const TEXT: &str = "a6-synthetic-gateway-text";
const CLOSE_REASON: &str = "a6-synthetic-close-reason";
const DISCOVERY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const RESUME_URL: &str = "wss://gateway-us-east1-b.discord.gg/resume?encoding=json";
const DESTINATION: &str = "a6-discord-destination";
/// Amendment 18 H1: the fixed refusal of an empty value at each refusing site.
const EMPTY_PROVIDED: &str = "a referenced communications credential is empty";
const EMPTY_STORED: &str = "a stored communications credential is empty";

type Socket = WebSocketStream<TcpStream>;

/// The Discord REST fake: gateway discovery, which a test can hold, and message sends.
struct Rest {
    address: SocketAddr,
    state: Arc<RestState>,
    _task: Task,
}

struct RestState {
    discoveries: watch::Sender<usize>,
    open: watch::Sender<bool>,
    sends: Mutex<Vec<(Option<String>, String)>>,
}

impl Rest {
    async fn start() -> Result<Self> {
        let state = Arc::new(RestState {
            discoveries: watch::Sender::new(0),
            open: watch::Sender::new(true),
            sends: Mutex::default(),
        });
        let router = Router::new()
            .route("/api/v10/gateway/bot", get(discovery))
            .route("/api/v10/channels/{destination}/messages", post(send))
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self {
            address,
            state,
            _task: Task(task),
        })
    }

    fn discoveries(&self) -> usize {
        *self.state.discoveries.borrow()
    }

    /// Holds every later discovery response until [`Rest::release`].
    fn hold(&self) {
        self.state.open.send_replace(false);
    }

    fn release(&self) {
        self.state.open.send_replace(true);
    }

    async fn discovery_entered(&self, count: usize) -> Result<()> {
        let mut seen = self.state.discoveries.subscribe();
        timeout(WAIT, seen.wait_for(|seen| *seen >= count))
            .await
            .context("discovery GET reached the fake")??;
        Ok(())
    }

    fn sends(&self) -> Vec<(Option<String>, String)> {
        self.state.sends.lock().unwrap().clone()
    }
}

async fn discovery(State(state): State<Arc<RestState>>) -> axum::Json<Value> {
    state.discoveries.send_modify(|count| *count += 1);
    let mut open = state.open.subscribe();
    let _ = open.wait_for(|open| *open).await;
    axum::Json(json!({"url": DISCOVERY_URL}))
}

async fn send(
    State(state): State<Arc<RestState>>,
    UrlPath(destination): UrlPath<String>,
    headers: HeaderMap,
) -> axum::Json<Value> {
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    state
        .sends
        .lock()
        .unwrap()
        .push((authorization, destination));
    axum::Json(json!({"id": "a6-rest-sent", "channel_id": DESTINATION}))
}

/// The gateway fake: every client connection is handed to the test, which drives it.
struct Gateway {
    address: SocketAddr,
    accepted: mpsc::UnboundedReceiver<(TcpStream, SocketAddr)>,
    _task: Task,
}

impl Gateway {
    async fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (sender, accepted) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            while let Ok(connection) = listener.accept().await {
                if sender.send(connection).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            address,
            accepted,
            _task: Task(task),
        })
    }

    /// The next client connection, its WebSocket upgrade not yet answered.
    async fn tcp(&mut self) -> Result<TcpStream> {
        let (stream, _) = timeout(WAIT, self.accepted.recv())
            .await
            .context("gateway connection arrived")?
            .context("gateway accept loop alive")?;
        Ok(stream)
    }

    /// The next client connection with its upgrade answered.
    async fn socket(&mut self) -> Result<Socket> {
        let tcp = self.tcp().await?;
        Ok(timeout(WAIT, accept_async(tcp)).await??)
    }

    /// How many client connections arrived that the test has not taken. A probe connection
    /// from the test queues behind every earlier one, so all of them are counted.
    async fn untaken(&mut self) -> Result<usize> {
        let probe = TcpStream::connect(self.address).await?;
        let probe_address = probe.local_addr()?;
        let mut others = 0;
        loop {
            let (_, peer) = timeout(WAIT, self.accepted.recv())
                .await
                .context("probe connection arrived")?
                .context("gateway accept loop alive")?;
            if peer == probe_address {
                return Ok(others);
            }
            others += 1;
        }
    }
}

/// Aborts a fake's background task with the fake.
struct Task(JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn frame(socket: &mut Socket, value: Value) -> Result<()> {
    socket.send(Message::Text(value.to_string().into())).await?;
    Ok(())
}

/// The next JSON frame, or `None` once the client closed or dropped the connection.
async fn next_json(socket: &mut Socket) -> Result<Option<Value>> {
    loop {
        let Some(message) = timeout(WAIT, socket.next())
            .await
            .context("gateway frame or closure")?
        else {
            return Ok(None);
        };
        match message {
            Ok(Message::Text(text)) => return Ok(Some(serde_json::from_str(&text)?)),
            Ok(Message::Close(_)) | Err(_) => return Ok(None),
            Ok(_) => {}
        }
    }
}

/// The next frame that is not a heartbeat (op 1).
async fn next_op(socket: &mut Socket) -> Result<Option<Value>> {
    loop {
        match next_json(socket).await? {
            Some(value) if value["op"] == 1 => {}
            other => return Ok(other),
        }
    }
}

async fn hello(socket: &mut Socket) -> Result<()> {
    frame(
        socket,
        json!({"op": 10, "d": {"heartbeat_interval": 60_000}}),
    )
    .await
}

async fn ready(socket: &mut Socket, sequence: u64) -> Result<()> {
    frame(
        socket,
        json!({"op": 0, "t": "READY", "s": sequence, "d": {
            "session_id": "a6-session", "resume_gateway_url": RESUME_URL,
            "user": {"id": "a6-bot"}
        }}),
    )
    .await
}

fn chat(sequence: u64, id: &str) -> Value {
    json!({"op": 0, "t": "MESSAGE_CREATE", "s": sequence, "d": message(id)})
}

fn message(id: &str) -> Value {
    json!({
        "id": id, "channel_id": DESTINATION, "content": TEXT,
        "author": {"id": "a6-human", "username": "a6-human"}
    })
}

fn outbound(content: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: DESTINATION.into(),
        content: content.into(),
        content_type: "text".into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    }
}

/// Upgrade, HELLO and the client's first auth frame on a fresh connection.
async fn identified(gateway: &mut Gateway) -> Result<(Socket, Value)> {
    let mut socket = gateway.socket().await?;
    hello(&mut socket).await?;
    let auth = next_op(&mut socket)
        .await?
        .context("an auth frame after HELLO")?;
    Ok((socket, auth))
}

/// Reads `socket` until the client ends it, answering a client close with a synthetic
/// reason, then sets `closed`.
fn watch_closure(mut socket: Socket, closed: Arc<AtomicBool>) -> JoinHandle<Vec<Value>> {
    tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(Ok(message)) = socket.next().await {
            match message {
                Message::Text(text) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        frames.push(value);
                    }
                }
                Message::Close(_) => {
                    let _ = socket
                        .close(Some(CloseFrame {
                            code: CloseCode::Normal,
                            reason: CLOSE_REASON.into(),
                        }))
                        .await;
                    break;
                }
                _ => {}
            }
        }
        closed.store(true, Ordering::SeqCst);
        frames
    })
}

fn is_auth(frame: &Value) -> bool {
    frame["op"] == 2 || frame["op"] == 6
}

struct StoreSecrets(HashMap<String, String>);

impl SecretLookup for StoreSecrets {
    fn resolve(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }
}

fn discord_channel(name: &str) -> ChannelConfig {
    let mut channel = channel(
        name,
        "discord",
        json!({
            "bot_token": format!("$secret:{TOKEN_NAME}"),
            "allow_from": ["*"],
            "application_id": APP_ID,
        }),
    );
    channel.webhook_secret = Some(format!("$secret:{KEY_NAME}"));
    channel
}

fn rig(rest: &Rest, gateway: &Gateway) -> Result<Rig> {
    Rig::compose(RigOptions {
        endpoints: LoopbackEndpoints {
            discord: Some(DiscordLoopback {
                rest: rest.address,
                gateway: gateway.address,
            }),
            ..LoopbackEndpoints::default()
        },
        ..RigOptions::default()
    })
}

#[tokio::test]
async fn discord_429_reaches_only_its_channel_limiter() -> Result<()> {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peer_calls = Arc::clone(&calls);
    let rest = Rig::serve(
        Router::new()
            .route(
                "/api/v10/gateway/bot",
                get(|| async { axum::Json(json!({"url": DISCOVERY_URL})) }),
            )
            .route(
                "/api/v10/channels/{destination}/messages",
                post(move || {
                    let calls = Arc::clone(&peer_calls);
                    async move { replies(&calls, json!({"id": "fixture-send"}), false) }
                }),
            ),
    )
    .await?;
    let gateway = Gateway::start().await?;
    let rig = Rig::compose(RigOptions {
        endpoints: LoopbackEndpoints {
            discord: Some(DiscordLoopback {
                rest,
                gateway: gateway.address,
            }),
            ..LoopbackEndpoints::default()
        },
        ..RigOptions::default()
    })?;
    rig.seed_secret(TOKEN_NAME, TOKEN).await?;
    rig.seed_secret(KEY_NAME, &hex(&[0x5a; 32])).await?;
    let runtime = rig.activation.runtime();
    let limited = discord_channel("limited");
    let unaffected = discord_channel("unaffected");
    for row in [&limited, &unaffected] {
        rig.seed_channel(row).await?;
        runtime
            .activate(row)
            .await
            .expect("fixture Discord channel activates");
    }
    assert_hold(&rig, &calls, &limited.name, &unaffected.name, DESTINATION).await
}

/// The production process logger, writing under `dir`.
fn install_process_logger(dir: &Path) -> Result<()> {
    logging::install_pre_config();
    let values = json!({"logging.level": "debug", "logging.format": "text"});
    logging::activate_at(
        LogSettings::defaults(dir.to_path_buf()),
        None,
        values.as_object().context("logging values")?,
    )
}

/// Every log file under `dir` is free of each synthetic value.
fn assert_logs_exclude(dir: &Path, values: &[&str]) -> Result<()> {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
            continue;
        }
        let text = String::from_utf8_lossy(&std::fs::read(&path)?).into_owned();
        for value in values {
            ensure!(
                !text.contains(value),
                "a process log file carries a synthetic value"
            );
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A signed Discord webhook POST to the composed router.
async fn post_signed(
    client: &reqwest::Client,
    router: SocketAddr,
    key: &Ed25519KeyPair,
    body: &Value,
) -> Result<(u16, Value)> {
    let mut body = body.clone();
    body["application_id"] = json!(APP_ID);
    let body = body.to_string();
    let timestamp = "1700000000";
    let signature = key.sign(format!("{timestamp}{body}").as_bytes());
    let response = client
        .post(format!("http://{router}/api/comms/webhooks/{NAME}"))
        .header("content-type", "application/json")
        .header("x-signature-timestamp", timestamp)
        .header("x-signature-ed25519", hex(signature.as_ref()))
        .body(body)
        .send()
        .await?;
    let status = response.status().as_u16();
    let text = response.text().await?;
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

/// Waits until a backend of this database waits for a lock behind `holder`, and fails if
/// `attempt` finishes first. `pg_blocking_pids` is visible to the pool's runtime role, unlike
/// another backend's `query` or `wait_event_type` in `pg_stat_activity`.
async fn blocked_on<T>(rig: &Rig, holder: i32, attempt: &JoinHandle<T>) -> Result<()> {
    timeout(WAIT, async {
        loop {
            ensure!(
                !attempt.is_finished(),
                "the activation finished before it blocked on the held table lock"
            );
            let connection = rig.pool.get().await?;
            let blocked: bool = connection
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                     WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&holder],
                )
                .await?
                .get(0);
            drop(connection);
            if blocked {
                return anyhow::Ok(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("a statement blocked on the held table lock")?
}

async fn stored_ids(rig: &Rig, channel: &ChannelConfig) -> Result<Vec<String>> {
    Ok(rig
        .stored(channel.id)
        .await?
        .iter()
        .filter_map(|row| row["platform_message_id"].as_str().map(str::to_owned))
        .collect())
}

async fn eventually_stored(rig: &Rig, channel: &ChannelConfig, id: &str) -> Result<()> {
    timeout(WAIT, async {
        loop {
            if stored_ids(rig, channel)
                .await?
                .iter()
                .any(|stored| stored == id)
            {
                return anyhow::Ok(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("the gateway message was stored")?
}

/// A table lock held in an open transaction on its own connection until released.
struct HeldLock {
    /// The holder connection's backend PID.
    pid: i32,
    task: JoinHandle<Result<()>>,
    release: Option<oneshot::Sender<()>>,
}

impl HeldLock {
    async fn take(rig: &Rig, lock: &'static str) -> Result<Self> {
        let pool = Arc::clone(&rig.pool);
        let (locked_tx, locked_rx) = oneshot::channel::<i32>();
        let (release, released) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let connection = pool.get().await?;
            let pid = connection
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .get(0);
            connection.batch_execute("BEGIN").await?;
            connection.batch_execute(lock).await?;
            let _ = locked_tx.send(pid);
            let _ = released.await;
            connection.batch_execute("COMMIT").await?;
            anyhow::Ok(())
        });
        let pid = timeout(WAIT, locked_rx)
            .await
            .context("table lock taken")??;
        Ok(Self {
            pid,
            task,
            release: Some(release),
        })
    }

    async fn release(mut self) -> Result<()> {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        timeout(WAIT, self.task).await???;
        Ok(())
    }
}

#[tokio::test]
async fn discord_gateway_stores_inbound_after_a_sustained_outage() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let rig = rig(&rest, &gateway)?;
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("synthetic key"))?;
    let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow::anyhow!("synthetic key pair"))?;
    rig.seed_secret(TOKEN_NAME, TOKEN).await?;
    rig.seed_secret(KEY_NAME, &hex(key.public_key().as_ref()))
        .await?;
    let fixture = discord_channel(NAME);
    rig.seed_channel(&fixture).await?;
    let channel = gobby_comms::store::channel_by_name(&rig.pool, NAME)
        .await?
        .context("seeded Discord channel is readable by the product")?;
    assert_eq!(channel.id, fixture.id);
    assert_eq!(channel.channel_type, fixture.channel_type);
    assert_eq!(channel.enabled, fixture.enabled);
    assert_eq!(channel.config_json, fixture.config_json);
    assert_eq!(channel.webhook_secret, fixture.webhook_secret);

    let runtime = rig.activation.runtime();
    runtime.activate(&channel).await?;
    for attempt in 1..=9 {
        let (mut socket, auth) = identified(&mut gateway).await.with_context(|| {
            format!("published Discord gateway must retry on attempt {attempt}")
        })?;
        assert_eq!(auth["op"], 2);
        // The provider cannot establish the session yet. It never sends READY during the outage.
        frame(&mut socket, json!({"op": 9, "d": false})).await?;
        assert!(next_op(&mut socket).await?.is_none());
        tokio::time::pause();
        tokio::time::advance(MAX_RETRY_WAIT + Duration::from_secs(1)).await;
        tokio::time::resume();
    }

    let (mut recovered, auth) = identified(&mut gateway)
        .await
        .context("published Discord gateway must recover without reactivation")?;
    assert_eq!(auth["op"], 2);
    ready(&mut recovered, 1).await?;
    frame(&mut recovered, chat(2, "a6-outage-recovered")).await?;
    eventually_stored(&rig, &channel, "a6-outage-recovered").await?;
    runtime.stop().await;
    assert_eq!(stored_ids(&rig, &channel).await?, ["a6-outage-recovered"]);
    assert_eq!(
        rest.discoveries(),
        1,
        "the published gateway retains its endpoint"
    );
    assert_eq!(gateway.untaken().await?, 0, "no overlapping dial");
    Ok(())
}

#[tokio::test]
async fn discord_gateway_is_owned_by_the_published_generation() -> Result<()> {
    let logs = tempfile::tempdir()?;
    install_process_logger(logs.path())?;
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let rig = rig(&rest, &gateway)?;
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("synthetic key"))?;
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow::anyhow!("synthetic key pair"))?;
    rig.seed_secret(TOKEN_NAME, TOKEN).await?;
    rig.seed_secret(KEY_NAME, &hex(key_pair.public_key().as_ref()))
        .await?;
    let channel = discord_channel(NAME);
    rig.seed_channel(&channel).await?;
    let runtime = rig.activation.runtime();

    runtime
        .activate(&channel)
        .await
        .expect("A6.5: Discord activates through ProviderAdapters");

    // Exactly one IDENTIFY, with the store token, on exactly one connection.
    let (mut first, auth) = identified(&mut gateway).await?;
    assert_eq!(auth["op"], 2, "the first gateway auth is IDENTIFY");
    assert_eq!(
        auth["d"]["token"], TOKEN,
        "IDENTIFY carries the store token"
    );
    assert_eq!(gateway.untaken().await?, 0, "one gateway connection");
    ready(&mut first, 1).await?;

    // A MESSAGE_CREATE is stored once under the verified channel ID (bound sink).
    frame(&mut first, chat(2, "a6-m1")).await?;
    eventually_stored(&rig, &channel, "a6-m1").await?;

    // Ingress and REST reach the published adapter; the dispatch is not duplicated.
    let router = Rig::serve(rig.router()).await?;
    let client = reqwest::Client::new();
    let (status, answer) = post_signed(&client, router, &key_pair, &json!({"type": 1})).await?;
    assert_eq!(
        (status, answer),
        (200, json!({"type": 1})),
        "a signed interaction ping is answered"
    );
    let (status, _) = post_signed(&client, router, &key_pair, &message("a6-m1")).await?;
    assert_eq!(status, 200, "the interaction verifies with the store key");
    assert_eq!(
        stored_ids(&rig, &channel).await?,
        vec!["a6-m1".to_owned()],
        "the gateway dispatch and the interaction store one row"
    );
    let published = runtime.active_channel(NAME).context("published channel")?;
    published
        .adapter
        .outbound(&outbound("a6 outbound"))
        .await
        .expect("REST send through the published adapter");
    assert_eq!(
        rest.sends(),
        vec![(Some(format!("Bot {TOKEN}")), DESTINATION.to_owned())],
        "the REST send uses the store token"
    );

    // A same-ID replacement with an identical config closes the first connection before the
    // second IDENTIFY.
    let first_closed = Arc::new(AtomicBool::new(false));
    let first_frames = watch_closure(first, Arc::clone(&first_closed));
    runtime
        .activate(&channel)
        .await
        .expect("same-ID replacement activates");
    let (mut second, auth) = identified(&mut gateway).await?;
    assert_eq!(auth["op"], 2, "the replacement identifies");
    assert!(
        first_closed.load(Ordering::SeqCst),
        "the first connection closed before the second IDENTIFY"
    );
    let first_frames = timeout(WAIT, first_frames).await??;
    assert!(
        !first_frames.iter().any(is_auth),
        "the retired connection sent no further auth"
    );
    assert_eq!(gateway.untaken().await?, 0, "no third connection");
    ready(&mut second, 1).await?;

    // A dropped publication (superseded before insertion) opens no gateway connection. The
    // held store read keeps its connect in flight while a deactivation supersedes it.
    let dropped = discord_channel("a6-discord-dropped");
    rig.seed_channel(&dropped).await?;
    let discoveries = rest.discoveries();
    let lock = HeldLock::take(&rig, "LOCK TABLE secrets IN ACCESS EXCLUSIVE MODE").await?;
    let attempt = {
        let runtime = runtime.clone();
        let dropped = dropped.clone();
        tokio::spawn(async move { runtime.activate(&dropped).await })
    };
    blocked_on(&rig, lock.pid, &attempt).await?;
    runtime.deactivate(&dropped.name, Some(&dropped)).await;
    lock.release().await?;
    let outcome = timeout(WAIT, attempt).await??;
    assert!(
        outcome.is_err(),
        "the superseded activation is not published"
    );
    assert!(!runtime.is_active(&dropped.name));
    assert_eq!(gateway.untaken().await?, 0, "no gateway connection");
    assert_eq!(rest.discoveries(), discoveries, "no discovery GET");

    // `stop()` leaves no gateway connection open, and the stopped adapter is disconnected.
    // The G2c in-flight ordering is proven by the direct-runner row below (Amendment 9); this
    // composed form claims only one stored row and one disconnect once retirement returns.
    let retired_adapter = Arc::clone(
        &runtime
            .active_channel(NAME)
            .context("published replacement")?
            .adapter,
    );
    let second_closed = Arc::new(AtomicBool::new(false));
    let second_frames = watch_closure(second, Arc::clone(&second_closed));
    runtime.stop().await;
    let second_frames = timeout(WAIT, second_frames).await??;
    assert!(
        second_closed.load(Ordering::SeqCst),
        "stop closed the connection"
    );
    assert!(!second_frames.iter().any(is_auth));
    assert_eq!(gateway.untaken().await?, 0, "stop left no connection");
    let sends = rest.sends().len();
    assert!(
        retired_adapter
            .outbound(&outbound("after stop"))
            .await
            .is_err(),
        "the stopped adapter is disconnected"
    );
    assert_eq!(
        rest.sends().len(),
        sends,
        "a disconnected adapter sends nothing"
    );
    assert_eq!(
        stored_ids(&rig, &channel).await?,
        vec!["a6-m1".to_owned()],
        "exactly one stored row once retirement returns"
    );

    // The process logger captures no synthetic token or text.
    assert_logs_exclude(logs.path(), &[TOKEN, TEXT])?;
    Ok(())
}

/// A Discord `Instance` connected through a loopback `ProviderAdapters` bound to an
/// in-memory recorder, with the production runner spawned under a test-owned gate (lead
/// condition 2): the test owns the job's handle.
struct Direct {
    recorder: Arc<Recorder>,
    channel: ChannelConfig,
    gate: Arc<Gate>,
    job: Option<JoinHandle<()>>,
}

/// A loopback `ProviderAdapters` over the Discord fakes, with no sink bound.
fn loopback_providers(rest: &Rest, gateway: &Gateway) -> Result<ProviderAdapters> {
    ProviderAdapters::for_loopback(LoopbackEndpoints {
        discord: Some(DiscordLoopback {
            rest: rest.address,
            gateway: gateway.address,
        }),
        ..LoopbackEndpoints::default()
    })
    .map_err(|error| anyhow::anyhow!("loopback providers: {error}"))
}

async fn direct(rest: &Rest, gateway: &Gateway, close_first: bool) -> Result<Direct> {
    let providers = loopback_providers(rest, gateway)?;
    let recorder = Arc::new(Recorder::default());
    providers
        .bind_sink(recorder.clone())
        .map_err(|error| anyhow::anyhow!("bind the recorder: {error}"))?;
    spawn_runner(&providers, recorder, close_first).await
}

/// Connects a Discord `Instance` from `providers` and spawns its production runner.
/// `recorder` is the sink the test observes; it is bound only if the caller bound it.
async fn spawn_runner(
    providers: &ProviderAdapters,
    recorder: Arc<Recorder>,
    close_first: bool,
) -> Result<Direct> {
    let channel = discord_channel(NAME);
    let adapter: Arc<dyn ChannelAdapter> = providers
        .adapter("discord")
        .expect("A6.5: ProviderAdapters builds a Discord Instance");
    let lookup = StoreSecrets(HashMap::from([
        (TOKEN_NAME.to_owned(), TOKEN.to_owned()),
        (KEY_NAME.to_owned(), hex(&[0x5a; 32])),
    ]));
    AdapterFactory::connect(providers, &*adapter, &channel, &lookup)
        .await
        .map_err(|error| anyhow::anyhow!("connect the Discord Instance: {error}"))?;
    let gate = Gate::new();
    if close_first {
        gate.close();
    }
    let runner = providers
        .runner(&adapter, &channel, &gate)
        .context("the production Discord runner")?;
    let job = tokio::spawn(runner);
    Ok(Direct {
        recorder,
        channel,
        gate,
        job: Some(job),
    })
}

impl Direct {
    async fn ended(&mut self) -> Result<()> {
        let job = self.job.take().context("job not yet joined")?;
        timeout(WAIT, job)
            .await
            .context("the runner ended")?
            .context("the runner's job completed")?;
        Ok(())
    }
}

/// (a) Closure before the first poll: no discovery and no connection.
#[tokio::test]
async fn discord_runner_closed_before_its_first_poll_never_discovers() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, true).await?;
    run.ended().await?;
    assert_eq!(rest.discoveries(), 0, "zero discovery GETs");
    assert_eq!(gateway.untaken().await?, 0, "zero gateway connections");
    Ok(())
}

/// (b) Refusal, then backoff, then no redial.
#[tokio::test]
async fn discord_runner_refused_dispatch_backs_off_without_redialing() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, false).await?;
    let (mut socket, auth) = identified(&mut gateway).await?;
    assert_eq!(auth["op"], 2, "one IDENTIFY");
    ready(&mut socket, 1).await?;

    run.gate.close();
    frame(&mut socket, chat(2, "a6-refused")).await?;
    // Sync point 1: the client drops the transport after the refused dispatch.
    let mut later = Vec::new();
    while let Some(frame) = next_json(&mut socket).await? {
        later.push(frame);
    }
    assert!(!later.iter().any(is_auth), "no auth after the refusal");
    assert!(run.recorder.ids().is_empty(), "nothing was recorded");

    tokio::time::pause();
    tokio::time::advance(MAX_RETRY_WAIT + Duration::from_secs(1)).await;
    // Sync point 2: check 2 ended `run`.
    run.ended().await?;
    tokio::time::resume();
    assert_eq!(gateway.untaken().await?, 0, "one connection in total");
    Ok(())
}

/// (c) Closure during an in-flight HELLO: no auth frame and no further connection.
#[tokio::test]
async fn discord_runner_closed_before_hello_sends_no_auth() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, false).await?;
    let mut socket = gateway.socket().await?;
    run.gate.close();
    hello(&mut socket).await?;
    run.ended().await?;
    while let Some(frame) = next_json(&mut socket).await? {
        assert!(!is_auth(&frame), "no IDENTIFY or RESUME after the closure");
    }
    assert_eq!(gateway.untaken().await?, 0, "no further connection");
    Ok(())
}

/// (d) Closure during an admitted in-flight dial: the dial finishes, its auth never starts.
#[tokio::test]
async fn discord_runner_admitted_dial_finishes_and_its_auth_is_refused() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, false).await?;
    let tcp = gateway.tcp().await?;
    run.gate.close();
    assert!(run.gate.draining(), "the dial's admission is still held");
    let mut socket = timeout(WAIT, accept_async(tcp)).await??;
    hello(&mut socket).await?;
    run.ended().await?;
    assert!(!run.gate.draining(), "the dial's admission dropped");
    while let Some(frame) = next_json(&mut socket).await? {
        assert!(!is_auth(&frame), "check 3 refused the auth");
    }
    assert_eq!(gateway.untaken().await?, 0, "no further connection");
    Ok(())
}

/// (e) One auth admitted before the close, then terminal exit, then no further dial or auth.
#[tokio::test]
async fn discord_runner_closed_after_an_admitted_auth_exits_without_redialing() -> Result<()> {
    let logs = tempfile::tempdir()?;
    install_process_logger(logs.path())?;
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, false).await?;
    // Sync on receipt of the pre-close admitted auth.
    let (mut socket, auth) = identified(&mut gateway).await?;
    assert_eq!(auth["op"], 2, "one IDENTIFY admitted before the close");
    run.gate.close();
    socket
        .close(Some(CloseFrame {
            code: CloseCode::from(4000),
            reason: CLOSE_REASON.into(),
        }))
        .await?;
    while let Some(frame) = next_json(&mut socket).await? {
        assert!(!is_auth(&frame), "no second auth frame");
    }

    tokio::time::pause();
    tokio::time::advance(MAX_RETRY_WAIT + Duration::from_secs(1)).await;
    // Terminal exit first, then no further dial.
    run.ended().await?;
    tokio::time::resume();
    assert_eq!(
        gateway.untaken().await?,
        0,
        "one connection and one auth frame in total"
    );
    // The process logger captures no synthetic token or close reason.
    assert_logs_exclude(logs.path(), &[TOKEN, CLOSE_REASON])?;
    Ok(())
}

/// (f) Closure while discovery is in flight: zero gateway connections and no auth frame.
#[tokio::test]
async fn discord_runner_closed_during_discovery_never_dials() -> Result<()> {
    let rest = Rest::start().await?;
    rest.hold();
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, false).await?;
    rest.discovery_entered(1).await?;
    run.gate.close();
    assert!(run.gate.draining(), "the discovery admission is still held");
    rest.release();
    run.ended().await?;
    assert!(!run.gate.draining(), "the discovery admission dropped");
    assert_eq!(rest.discoveries(), 1, "one discovery GET");
    assert_eq!(
        gateway.untaken().await?,
        0,
        "zero gateway connections and no auth"
    );
    Ok(())
}

/// G2c drain, direct-runner form (Amendment 9, substitute b). The bound sink wraps a held
/// in-memory recorder: the admitted write is in flight when the gate closes, and the runner
/// proceeds only after it records.
#[tokio::test]
async fn discord_runner_drains_an_admitted_gateway_write() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, false).await?;
    let (mut socket, auth) = identified(&mut gateway).await?;
    assert_eq!(auth["op"], 2, "one IDENTIFY");
    ready(&mut socket, 1).await?;

    // MESSAGE_CREATE is admitted and the recorder holds its write.
    run.recorder.held.store(true, Ordering::SeqCst);
    frame(&mut socket, chat(2, "a6-drained")).await?;
    timeout(WAIT, run.recorder.entered.notified())
        .await
        .context("the admitted write reached the recorder")?;
    run.gate.close();
    assert!(run.gate.draining(), "the admitted write holds the gate");
    assert!(
        run.recorder.ids().is_empty(),
        "the held write has not recorded"
    );

    // Released: the write records, then its admission drops.
    run.recorder.release.notify_one();
    timeout(WAIT, async {
        while run.gate.draining() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("the admission dropped after the write")?;

    // The runner proceeds: a later dispatch is refused, the transport drops, and backoff
    // ends at the closed gate with no redial.
    frame(&mut socket, chat(3, "a6-after-close")).await?;
    while let Some(frame) = next_json(&mut socket).await? {
        assert!(!is_auth(&frame), "no auth after the closure");
    }
    tokio::time::pause();
    tokio::time::advance(MAX_RETRY_WAIT + Duration::from_secs(1)).await;
    run.ended().await?;
    tokio::time::resume();
    let writes = run.recorder.writes.lock().expect("recorder writes").clone();
    assert_eq!(
        writes,
        vec![(
            NAME.to_owned(),
            run.channel.id,
            Some("a6-drained".to_owned())
        )],
        "only the admitted write was recorded, verified under the channel ID"
    );
    assert!(
        !run.recorder.unverified.load(Ordering::SeqCst),
        "the bound sink never takes the unverified path"
    );
    assert_eq!(gateway.untaken().await?, 0, "no redial");
    Ok(())
}

/// Amendment 10: the runner's sink binds once, and an unbound factory's runner refuses each
/// dispatch with no write, never panics and keeps running.
#[tokio::test]
async fn bind_sink_is_set_once_and_unbound_refuses() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;

    // Bound: the first sink stays bound, and a second bind is refused.
    let providers = loopback_providers(&rest, &gateway)?;
    let intruder = Arc::new(Recorder::default());
    let bound = Arc::new(Recorder::default());
    providers
        .bind_sink(bound.clone())
        .map_err(|error| anyhow::anyhow!("the first bind: {error}"))?;
    assert!(
        providers.bind_sink(intruder.clone()).is_err(),
        "A6 amendment 10: a second bind is refused"
    );
    let mut run = spawn_runner(&providers, bound, false).await?;
    let (mut socket, _) = identified(&mut gateway).await?;
    ready(&mut socket, 1).await?;
    frame(&mut socket, chat(2, "a6-bound")).await?;
    timeout(WAIT, async {
        while run.recorder.ids().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("the admitted write reached the first sink")?;
    assert_eq!(run.recorder.ids(), vec![Some("a6-bound".to_owned())]);
    assert!(
        intruder.ids().is_empty(),
        "the refused bind never receives a write"
    );
    run.job.take().context("bound runner")?.abort();
    drop(socket);

    // Unbound: the dispatch is refused with no write, as a refused admission is: the
    // transport drops, backoff runs, and the runner dials again.
    let unbound = loopback_providers(&rest, &gateway)?;
    let observer = Arc::new(Recorder::default());
    let mut idle = spawn_runner(&unbound, observer.clone(), false).await?;
    let (mut socket, _) = identified(&mut gateway).await?;
    ready(&mut socket, 1).await?;
    frame(&mut socket, chat(2, "a6-unbound")).await?;
    while next_json(&mut socket).await?.is_some() {}
    tokio::time::pause();
    tokio::time::advance(MAX_RETRY_WAIT + Duration::from_secs(1)).await;
    tokio::time::resume();
    let (_redialed, auth) = identified(&mut gateway).await?;
    assert!(
        is_auth(&auth),
        "the unbound runner kept running and dialed again"
    );
    let job = idle.job.take().context("unbound runner")?;
    assert!(
        !job.is_finished(),
        "the unbound runner never ended or panicked"
    );
    job.abort();
    assert!(
        observer.ids().is_empty(),
        "an unbound factory writes nothing"
    );
    assert_eq!(
        run.recorder.ids(),
        vec![Some("a6-bound".to_owned())],
        "the unbound dispatch reached no other sink"
    );
    Ok(())
}

/// The gateway's dispatch wait (`discord_gateway.rs:40`, `WRITE_BUDGET`, private there).
const GATEWAY_WRITE_BUDGET: Duration = Duration::from_secs(5);
/// How long a connection is watched for any frame or drop before it counts as quiet.
const QUIET_WINDOW: Duration = Duration::from_millis(200);

/// One accepted gateway connection whose every client frame is kept by a reader task, so a
/// bounded wait never cancels a partly read frame. `None` marks the client's close or drop;
/// a text frame that is not JSON is kept as an error, which fails the row.
struct Conn {
    send: futures_util::stream::SplitSink<Socket, Message>,
    frames: mpsc::UnboundedReceiver<Option<Result<Value, String>>>,
    _reader: Task,
}

impl Conn {
    fn new(socket: Socket) -> Self {
        let (send, mut read) = socket.split();
        let (tx, frames) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Some(message) = read.next().await {
                match message {
                    Ok(Message::Text(text)) => {
                        let parsed = serde_json::from_str(&text)
                            .map_err(|_| "a malformed gateway text frame".to_owned());
                        let _ = tx.send(Some(parsed));
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = tx.send(None);
        });
        Self {
            send,
            frames,
            _reader: Task(reader),
        }
    }

    async fn frame(&mut self, value: Value) -> Result<()> {
        self.send
            .send(Message::Text(value.to_string().into()))
            .await?;
        Ok(())
    }

    /// The next kept client frame (`None` once the client closed), within `WAIT`. A
    /// malformed frame is an error.
    async fn next(&mut self) -> Result<Option<Value>> {
        let kept = timeout(WAIT, self.frames.recv())
            .await
            .context("a gateway frame or closure")?
            .context("the connection reader is alive")?;
        kept.map(|frame| frame.map_err(anyhow::Error::msg))
            .transpose()
    }

    /// Reads until the client closes the connection, asserting it sent no auth frame.
    async fn closed(&mut self) -> Result<()> {
        while let Some(frame) = self.next().await? {
            ensure!(!is_auth(&frame), "no auth frame before the drop");
        }
        Ok(())
    }

    /// Requests a heartbeat and polls for the client's op-1 reply: the client has handled
    /// every earlier frame, and its next beat is at least one 60 s interval away.
    async fn heartbeat_synced(&mut self) -> Result<()> {
        self.frame(json!({"op": 1, "d": null})).await?;
        loop {
            let frame = self
                .next()
                .await?
                .context("open until the heartbeat reply")?;
            if frame["op"] == 1 {
                return Ok(());
            }
            ensure!(!is_auth(&frame), "no auth frame before the heartbeat reply");
        }
    }
}

/// The next redial: HELLO at 60 s, a RESUME whose sequence is still READY's (no timed-out or
/// refused write advanced the cursor), RESUMED, then a polled heartbeat reply.
async fn resumed(gateway: &mut Gateway) -> Result<Conn> {
    let mut socket = gateway.socket().await?;
    hello(&mut socket).await?;
    let auth = next_op(&mut socket)
        .await?
        .context("an auth frame on the redial")?;
    assert_eq!(auth["op"], 6, "the redial resumes its session");
    assert_eq!(auth["d"]["seq"], 1, "RESUME carries READY's sequence");
    let mut conn = Conn::new(socket);
    conn.frame(json!({"op": 0, "t": "RESUMED", "s": 1, "d": {}}))
        .await?;
    conn.heartbeat_synced().await?;
    Ok(conn)
}

/// Amendments 16-17 (RED-b 5477-b): an admitted gateway write outlives the gateway's
/// dispatch deadline. The write and its single permit belong to the spawned write, so a
/// later dispatch waits on that capacity unadmitted, and retirement still drains write 1.
#[tokio::test]
async fn discord_runner_admitted_write_outlives_the_gateway_deadline() -> Result<()> {
    let rest = Rest::start().await?;
    let mut gateway = Gateway::start().await?;
    let mut run = direct(&rest, &gateway, false).await?;
    let (mut socket, auth) = identified(&mut gateway).await?;
    assert_eq!(auth["op"], 2, "one IDENTIFY");
    ready(&mut socket, 1).await?;
    let mut first = Conn::new(socket);

    // Write 1 is admitted and held inside the recorder.
    run.recorder.held.store(true, Ordering::SeqCst);
    first.frame(chat(2, "a6-held")).await?;
    timeout(WAIT, run.recorder.entered.notified())
        .await
        .context("write 1 reached the recorder")?;

    // Deadline 1, paused segment: one jump past min(next heartbeat, WRITE_BUDGET). Nothing
    // in the test waits while paused, and time resumes before any connection read.
    tokio::time::pause();
    tokio::time::advance(GATEWAY_WRITE_BUDGET + Duration::from_millis(100)).await;
    tokio::time::resume();
    // Witness: the first transport drop, while write 1 is still outstanding.
    first.closed().await?;
    assert!(run.recorder.ids().is_empty(), "write 1 is still held");
    assert_eq!(
        run.recorder.calls.load(Ordering::SeqCst),
        1,
        "one write started"
    );

    // Phase two, gate open: the runner redials and MESSAGE_CREATE 2 arrives while write 1
    // owns the single permit. Witness, in real time: the transport drops no sooner than the
    // dispatch's own WRITE_BUDGET after the send (a refusal would drop it at once), with no
    // second recorder call. Dispatch 2 was blocked in the bound sink on capacity.
    let mut second = resumed(&mut gateway).await?;
    let sent = tokio::time::Instant::now();
    second.frame(chat(3, "a6-timed-out")).await?;
    second.closed().await?;
    assert!(
        sent.elapsed() >= GATEWAY_WRITE_BUDGET - Duration::from_millis(100),
        "dispatch 2 waited out its deadline"
    );
    assert_eq!(
        run.recorder.calls.load(Ordering::SeqCst),
        1,
        "dispatch 2 waited on capacity: no second write started"
    );
    assert!(run.recorder.ids().is_empty(), "write 1 is still held");

    // Phase three: MESSAGE_CREATE 3 and a heartbeat request, then a quiet window with no
    // frame and no drop. This proves only that the connection is still up before the close.
    let mut third = resumed(&mut gateway).await?;
    let sent = tokio::time::Instant::now();
    third.frame(chat(4, "a6-refused")).await?;
    third.frame(json!({"op": 1, "d": null})).await?;
    assert!(
        timeout(QUIET_WINDOW, third.frames.recv()).await.is_err(),
        "no frame and no drop within the quiet window"
    );
    assert_eq!(
        run.recorder.calls.load(Ordering::SeqCst),
        1,
        "still one write"
    );

    // Close. Write 1's admission holds the gate; nothing is recorded and the runner is
    // still running (a negative check only).
    run.gate.close();
    assert!(
        run.gate.draining(),
        "write 1 holds the gate past its deadline"
    );
    assert!(
        run.recorder.ids().is_empty(),
        "nothing recorded before the release"
    );
    assert!(
        !run.job.as_ref().context("the runner's job")?.is_finished(),
        "the runner is still running"
    );

    // Release write 1 (unheld, so a wrongly admitted write would record and show).
    run.recorder.held.store(false, Ordering::SeqCst);
    run.recorder.release.notify_one();
    timeout(WAIT, async {
        while run.gate.draining() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("the admission dropped after write 1 completed")?;

    // After the release, dispatch 3 is refused at the closed gate: its transport drops
    // promptly, before its own deadline, with the heartbeat request never answered, and no
    // second write is recorded (asserted below).
    let dropped = third.next().await?;
    assert!(
        dropped.is_none(),
        "the closed gate refused dispatch 3 and the transport dropped"
    );
    assert!(
        sent.elapsed() < GATEWAY_WRITE_BUDGET,
        "a refusal, not a timeout"
    );

    // Backoff ends at the closed gate with no redial.
    tokio::time::pause();
    tokio::time::advance(MAX_RETRY_WAIT + Duration::from_secs(1)).await;
    run.ended().await?;
    tokio::time::resume();
    let writes = run.recorder.writes.lock().expect("recorder writes").clone();
    assert_eq!(
        writes,
        vec![(NAME.to_owned(), run.channel.id, Some("a6-held".to_owned()))],
        "exactly one write in total: write 1, verified under the channel ID"
    );
    assert_eq!(
        run.recorder.calls.load(Ordering::SeqCst),
        1,
        "exactly one recorder call"
    );
    assert!(
        !run.recorder.unverified.load(Ordering::SeqCst),
        "the bound sink never takes the unverified path"
    );
    assert_eq!(gateway.untaken().await?, 0, "no redial after the closure");
    Ok(())
}

/// Amendment 18 H1, provider site: `ProviderAdapters::connect` refuses a present reference
/// that resolves to an empty value with one fixed `Config` text, before any Discord call,
/// for the credential and for `webhook_secret` alike.
#[tokio::test]
async fn provider_connect_refuses_an_empty_resolved_credential() -> Result<()> {
    let rest = Rest::start().await?;
    let gateway = Gateway::start().await?;
    let providers = loopback_providers(&rest, &gateway)?;
    let channel = discord_channel(NAME);
    let key = hex(&[0x5a; 32]);
    for (empty, token, public_key) in [
        ("bot_token", "", key.as_str()),
        ("webhook_secret", TOKEN, ""),
    ] {
        let refused = match providers.adapter("discord") {
            Some(adapter) => {
                let lookup = StoreSecrets(HashMap::from([
                    (TOKEN_NAME.to_owned(), token.to_owned()),
                    (KEY_NAME.to_owned(), public_key.to_owned()),
                ]));
                AdapterFactory::connect(&providers, &*adapter, &channel, &lookup)
                    .await
                    .err()
            }
            None => None,
        };
        assert!(
            matches!(&refused, Some(AdapterError::Config(text)) if text == EMPTY_PROVIDED),
            "A6 amendment 18 H1: an empty {empty} is refused at ProviderAdapters::connect: \
             {refused:?}"
        );
    }
    assert_eq!(
        (rest.discoveries(), rest.sends().len()),
        (0, 0),
        "no Discord call before either refusal"
    );
    Ok(())
}

/// Amendment 18 H1, store site: the composed store factory refuses a present `$secret:`
/// reference whose stored value is empty, with one fixed `Config` text, before any Discord
/// call and with nothing published, for the credential and for `webhook_secret` alike.
#[tokio::test]
async fn store_factory_refuses_an_empty_stored_credential() -> Result<()> {
    let rest = Rest::start().await?;
    let gateway = Gateway::start().await?;
    let rig = rig(&rest, &gateway)?;
    let channel = discord_channel(NAME);
    rig.seed_channel(&channel).await?;
    let runtime = rig.activation.runtime();
    let key = hex(&[0x5a; 32]);
    for (empty, token, public_key) in [
        ("bot_token", "", key.as_str()),
        ("webhook_secret", TOKEN, ""),
    ] {
        rig.seed_secret(TOKEN_NAME, token).await?;
        rig.seed_secret(KEY_NAME, public_key).await?;
        let refused = runtime.activate(&channel).await.err();
        assert!(
            matches!(
                &refused,
                Some(ActivationError::Adapter(AdapterError::Config(text))) if text == EMPTY_STORED
            ),
            "A6 amendment 18 H1: an empty stored {empty} is refused by the store factory: \
             {refused:?}"
        );
        assert!(
            !runtime.is_active(NAME),
            "an empty stored {empty} publishes nothing"
        );
    }
    assert_eq!(
        (rest.discoveries(), rest.sends().len()),
        (0, 0),
        "no Discord call before either refusal"
    );
    Ok(())
}
