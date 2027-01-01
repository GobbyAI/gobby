//! Bounded channel admission, revocation, and reconnects.
use super::{
    HubNodes,
    registry::{PersistOutcome, Registry},
};
use crate::node_commands::skills::MAX_FRAME_BYTES;
use axum::{
    body::Body,
    extract::{
        FromRequestParts,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{Request, Response, StatusCode},
    response::IntoResponse,
};
use futures_util::{Sink, SinkExt, StreamExt};
use gobby_core::postgres_pool::{Pool, TransactionError};
use std::sync::Arc;
use std::time::Duration;
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct ChannelTiming {
    pub ping_interval: Duration,
    pub backoff_start: Duration,
    pub backoff_max: Duration,
    pub attempt_timeout: Duration,
    pub hello_timeout: Duration,
    pub idle_timeout: Duration,
    pub key_recheck: Duration,
    pub recheck_deadline: Duration,
    pub heartbeat_write: Duration,
}
impl Default for ChannelTiming {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(30),
            backoff_start: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            attempt_timeout: Duration::from_secs(20),
            hello_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(90),
            key_recheck: Duration::from_secs(25),
            recheck_deadline: Duration::from_secs(4),
            heartbeat_write: Duration::from_secs(60),
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum AckOutcome {
    Live,
    Close(u16),
    Drop,
}
pub async fn send_ack<S: Sink<Message> + Unpin>(
    sink: &mut S,
    registry: &Registry,
    machine: Uuid,
    connection: Uuid,
    close: &mut oneshot::Receiver<(u16, &'static str)>,
    admission_end: Instant,
) -> AckOutcome {
    let message = Message::Text(
        serde_json::json!({
            "type": "ack", "machine_id": machine
        })
        .to_string()
        .into(),
    );
    let outcome = tokio::select! {
        biased;
        signal = close => AckOutcome::Close(signal.map_or(4409, |(code, _)| code)),
        _ = tokio::time::sleep_until(admission_end) => AckOutcome::Drop,
        result = sink.send(message) => {
            if result.is_err() { AckOutcome::Drop }
            else if registry.mark_live(machine, connection) { AckOutcome::Live }
            else { AckOutcome::Close(4409) }
        }
    };
    if outcome != AckOutcome::Live {
        registry.remove(machine, connection);
    }
    outcome
}
pub async fn key_tick<S: Sink<Message> + Unpin>(
    sink: &mut S,
    pool: &Pool,
    registry: &Registry,
    machine: Uuid,
    connection: Uuid,
    key: Uuid,
    deadline: Instant,
) -> bool {
    let started = Instant::now();
    match tokio::time::timeout_at(deadline, key_valid(pool, key)).await {
        Ok(Ok(false)) => {
            registry.remove(machine, connection);
            close_until(sink, 4401, deadline).await;
            true
        }
        Ok(Ok(true)) => false,
        Ok(Err(error)) => {
            let error_class = match error {
                KeyRecheckFailure::Pool => "pool",
                KeyRecheckFailure::Query => "query",
            };
            tracing::warn!(
                target: "gobby.nodes.channel",
                %error_class,
                "node channel key recheck unproven"
            );
            false
        }
        Err(_) => {
            tracing::warn!(
                target: "gobby.nodes.channel",
                "node channel key recheck timed out after {:?}; budget {:?}; pool {:?}",
                started.elapsed(),
                deadline.saturating_duration_since(started),
                pool.status()
            );
            false
        }
    }
}

enum KeyRecheckFailure {
    Pool,
    Query,
}

async fn key_valid(pool: &Pool, key: Uuid) -> Result<bool, KeyRecheckFailure> {
    let client = pool.get().await.map_err(|_| KeyRecheckFailure::Pool)?;
    Ok(client
        .query_opt(
            "SELECT 1 FROM api_keys WHERE id=$1::text::uuid AND revoked_at IS NULL",
            &[&key.to_string()],
        )
        .await
        .map_err(|_| KeyRecheckFailure::Query)?
        .is_some())
}

async fn close_until<S: Sink<Message> + Unpin>(sink: &mut S, code: u16, deadline: Instant) {
    let _ = tokio::time::timeout_at(
        deadline,
        sink.send(Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        }))),
    )
    .await;
}

/// Only the authenticated hub front door mounts this endpoint.
pub async fn handle(nodes: Arc<HubNodes>, request: Request<Body>) -> Response<Body> {
    let identity = ["x-gobby-machine-id", "x-gobby-key-id"].map(|name| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<Uuid>().ok())
    });
    let [Some(machine), Some(key)] = identity else {
        return (
            StatusCode::UNAUTHORIZED,
            [("content-type", "application/json")],
            r#"{"error":"missing_auth","message":"A machine-bound API key is required"}"#,
        )
            .into_response();
    };
    let (mut parts, _) = request.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade
            .max_message_size(MAX_FRAME_BYTES)
            .on_upgrade(move |socket| hub_channel(socket, nodes, machine, key))
            .into_response(),
        Err(rejection) => rejection.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct Hello {
    #[serde(rename = "type")]
    kind: String,
    node_version: String,
    platform: String,
    #[serde(default)]
    skills_local: bool,
}

fn parse_hello(message: Message) -> Option<Hello> {
    let Message::Text(text) = message else {
        return None;
    };
    let hello: Hello = serde_json::from_str(&text).ok()?;
    (hello.kind == "hello"
        && hello.node_version.chars().count() <= 64
        && hello.platform.chars().count() <= 64)
        .then_some(hello)
}

/// Writes one hello's or ping's heartbeat under the serve pool's binding as the frame arrived.
/// One that waits across a rebind is refused; the channel's next ping takes the new binding.
fn persist_heartbeat(
    nodes: Arc<HubNodes>,
    machine: Uuid,
    connection: Uuid,
    version: String,
) -> tokio::task::JoinHandle<PersistOutcome<anyhow::Result<()>>> {
    let fence = nodes.db.capture_fence();
    tokio::spawn(fence.scope(async move {
        nodes
            .registry
            .persist(machine, connection, async {
                nodes
                    .db
                    .transaction(None, async |txn| {
                        txn.execute(
                            "UPDATE machines SET last_heartbeat_at=now(),node_version=$2 \
                     WHERE id=$1::text::uuid",
                            &[&machine.to_string(), &version],
                        )
                        .await
                        .map(drop)
                    })
                    .await
                    .map_err(|error: TransactionError| anyhow::Error::from(error))
            })
            .await
    }))
}

async fn hub_channel(mut socket: WebSocket, nodes: Arc<HubNodes>, machine: Uuid, key: Uuid) {
    let timing = nodes.timing;
    let upgraded = Instant::now();
    let hello_deadline = upgraded + timing.hello_timeout;
    let admission_end = hello_deadline + timing.recheck_deadline;
    let mut rechecks = tokio::time::interval_at(upgraded + timing.key_recheck, timing.key_recheck);
    rechecks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let hello = match tokio::time::timeout_at(hello_deadline, socket.recv()).await {
        Ok(Some(Ok(message))) => match parse_hello(message) {
            Some(hello) => hello,
            None => {
                close_until(&mut socket, 1008, Instant::now() + timing.recheck_deadline).await;
                return;
            }
        },
        Err(_) => {
            close_until(&mut socket, 1011, Instant::now() + timing.recheck_deadline).await;
            return;
        }
        _ => return,
    };
    let (connection, mut close, mut commands) = nodes
        .registry
        .register_with_capabilities(machine, hello.skills_local);
    let version = hello.node_version;
    let mut last_write = Instant::now();
    let mut write = persist_heartbeat(nodes.clone(), machine, connection, version.clone());
    let admission = tokio::select! {
        biased;
        signal = &mut close => Err(signal.map_or(4409, |(code, _)| code)),
        _ = tokio::time::sleep_until(hello_deadline) => Err(1011),
        result = &mut write => match result {
            Ok(PersistOutcome::Written(Ok(()))) => Ok(()),
            _ => Err(1011),
        }
    };
    if let Err(code) = admission {
        nodes.registry.remove(machine, connection);
        close_until(&mut socket, code, Instant::now() + timing.recheck_deadline).await;
        return;
    }
    let proven = tokio::select! {
        biased;
        signal = &mut close => Err(signal.map_or(4409, |(code, _)| code)),
        result = tokio::time::timeout(timing.recheck_deadline, key_valid(&nodes.db, key)) =>
            match result {
                Ok(Ok(true)) => Ok(()),
                Ok(Ok(false)) => Err(4401),
                _ => Err(1011),
            },
    };
    if let Err(code) = proven {
        nodes.registry.remove(machine, connection);
        close_until(&mut socket, code, Instant::now() + timing.recheck_deadline).await;
        return;
    }
    match send_ack(
        &mut socket,
        &nodes.registry,
        machine,
        connection,
        &mut close,
        admission_end,
    )
    .await
    {
        AckOutcome::Live => {}
        AckOutcome::Close(code) => {
            close_until(&mut socket, code, Instant::now() + timing.recheck_deadline).await;
            return;
        }
        AckOutcome::Drop => return,
    }
    let mut idle = Instant::now() + timing.idle_timeout;
    loop {
        tokio::select! {
            biased;
            signal = &mut close => {
                close_until(&mut socket, signal.map_or(4409, |(code, _)| code),
                    Instant::now() + timing.recheck_deadline).await;
                break;
            },
            _ = tokio::time::sleep_until(idle) => {
                nodes.registry.remove(machine, connection);
                close_until(&mut socket, 4408, Instant::now() + timing.recheck_deadline).await;
                break;
            },
            tick = rechecks.tick() => {
                if key_tick(&mut socket, &nodes.db, &nodes.registry, machine, connection, key,
                    tick + timing.recheck_deadline).await { break; }
            },
            command = commands.recv() => {
                let Some(command) = command else { break; };
                let text = match serde_json::to_string(&command) {
                    Ok(text) => text,
                    Err(error) => {
                        tracing::warn!(
                            target: "gobby.nodes.channel",
                            "could not encode node command: {error}"
                        );
                        break;
                    }
                };
                let sent = tokio::select! {
                    biased;
                    _ = &mut close => false,
                    result = tokio::time::timeout_at(idle, socket.send(Message::Text(text.into()))) =>
                        matches!(result, Ok(Ok(()))),
                };
                if !sent { break; }
            },
            frame = socket.recv() => {
                let Some(Ok(frame)) = frame else { break; };
                idle = Instant::now() + timing.idle_timeout;
                match frame {
                    Message::Close(_) => break,
                    Message::Text(text) => match serde_json::from_str(&text) {
                        Ok(reply) => commands.resolve(reply),
                        Err(_) => tracing::warn!(
                            target: "gobby.nodes.channel",
                            "dropping malformed node reply"
                        ),
                    },
                    Message::Ping(_) if last_write.elapsed() >= timing.heartbeat_write && write.is_finished() => {
                        last_write = Instant::now();
                        write = persist_heartbeat(nodes.clone(), machine, connection, version.clone());
                    },
                    _ => {},
                }
            },
        }
    }
    nodes.registry.remove(machine, connection);
}

#[cfg(any(unix, windows))]
trait ChannelIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
#[cfg(any(unix, windows))]
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> ChannelIo for T {}

#[cfg(any(unix, windows))]
enum ConnectFailure {
    Credentials,
    Connect,
    TlsName,
    Tls,
    Protocol,
    Timeout,
}

#[cfg(any(unix, windows))]
impl ConnectFailure {
    fn from_tls(error: &std::io::Error) -> Self {
        use tokio_rustls::rustls::{CertificateError, Error};

        match error
            .get_ref()
            .and_then(|source| source.downcast_ref::<Error>())
        {
            Some(Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Self::TlsName,
            _ => Self::Tls,
        }
    }

    fn log_class(&self) -> &'static str {
        match self {
            Self::Credentials => "credentials",
            Self::Connect => "connect",
            Self::TlsName => "tls_name",
            Self::Tls => "tls",
            Self::Protocol => "protocol",
            Self::Timeout => "timeout",
        }
    }
}

#[cfg(any(unix, windows))]
async fn connect_client(
    node: &crate::state::NodeServices,
    skills_local: bool,
) -> Result<(tokio_tungstenite::WebSocketStream<Box<dyn ChannelIo>>, Uuid), ConnectFailure> {
    use tokio_tungstenite::tungstenite::{Message as PeerMessage, client::IntoClientRequest};
    let home = node
        .bootstrap_path
        .parent()
        .ok_or(ConnectFailure::Credentials)?;
    let key =
        gobby_core::local_token::read_api_key_at(home).map_err(|_| ConnectFailure::Credentials)?;
    let relay = &node.relay;
    let stream = tokio::net::TcpStream::connect(&relay.dial)
        .await
        .map_err(|_| ConnectFailure::Connect)?;
    let stream: Box<dyn ChannelIo> = if let Some(config) = &relay.tls {
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from(relay.host.clone())
            .map_err(|_| ConnectFailure::TlsName)?;
        Box::new(
            tokio_rustls::TlsConnector::from(config.clone())
                .connect(name, stream)
                .await
                .map_err(|error| ConnectFailure::from_tls(&error))?,
        )
    } else {
        Box::new(stream)
    };
    let scheme = if relay.tls.is_some() { "wss" } else { "ws" };
    let mut request = format!("{scheme}://{}/api/nodes/channel", relay.authority)
        .into_client_request()
        .map_err(|_| ConnectFailure::Protocol)?;
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {key}")
            .parse()
            .map_err(|_| ConnectFailure::Credentials)?,
    );
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_BYTES));
    let (mut socket, _) =
        tokio_tungstenite::client_async_with_config(request, stream, Some(config))
            .await
            .map_err(|_| ConnectFailure::Protocol)?;
    let mut hello = serde_json::json!({
        "type": "hello", "node_version": env!("CARGO_PKG_VERSION"),
        "platform": format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
    });
    if skills_local {
        hello["skills_local"] = true.into();
    }
    socket
        .send(PeerMessage::Text(hello.to_string().into()))
        .await
        .map_err(|_| ConnectFailure::Protocol)?;
    let message = socket
        .next()
        .await
        .ok_or(ConnectFailure::Protocol)?
        .map_err(|_| ConnectFailure::Protocol)?;
    let text = message.to_text().map_err(|_| ConnectFailure::Protocol)?;
    let ack: serde_json::Value =
        serde_json::from_str(text).map_err(|_| ConnectFailure::Protocol)?;
    if ack["type"] != "ack" {
        return Err(ConnectFailure::Protocol);
    }
    let machine = ack["machine_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or(ConnectFailure::Protocol)?;
    Ok((socket, machine))
}

/// The frame a text message carries when it is a node command; `None` for any other message.
fn command_frame(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .filter(|frame| frame["type"] == "command")
}

#[cfg(any(unix, windows))]
pub async fn run_client(node: Arc<crate::state::NodeServices>, timing: ChannelTiming) {
    run_client_inner(node, timing, None, None).await;
}

/// Opt into the local Skills capability with a concrete receiver and a shutdown
/// signal owned by the caller. Await the client on shutdown so it can drain.
#[cfg(unix)]
pub async fn run_client_with_skills(
    node: Arc<crate::state::NodeServices>,
    timing: ChannelTiming,
    effect: Arc<dyn super::skills::SkillsEffect>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    run_client_inner(node, timing, Some(effect), Some(shutdown)).await;
}

#[cfg(any(unix, windows))]
async fn run_client_inner(
    node: Arc<crate::state::NodeServices>,
    timing: ChannelTiming,
    effect: Option<Arc<dyn super::skills::SkillsEffect>>,
    mut shutdown: Option<tokio::sync::watch::Receiver<bool>>,
) {
    let mut backoff = timing.backoff_start;
    let mut failure_reported = false;
    loop {
        let attempt = tokio::select! {
            biased;
            _ = client_shutdown(shutdown.as_mut()) => break,
            result = tokio::time::timeout(timing.attempt_timeout, connect_client(&node, effect.is_some())) => {
                result.unwrap_or(Err(ConnectFailure::Timeout))
            }
        };
        if let Ok((socket, machine)) = attempt {
            failure_reported = false;
            backoff = timing.backoff_start;
            let receiver = effect.clone().map(|effect| {
                super::skills::Connection::new(machine, Arc::clone(&node.agents), effect)
            });
            serve_channel_inner(
                socket,
                Arc::clone(&node.agents),
                Arc::clone(&node.launch),
                timing,
                receiver,
                shutdown.as_mut(),
            )
            .await;
        } else if let Err(error) = attempt
            && !failure_reported
        {
            tracing::warn!(
                target: "gobby.nodes.channel",
                error_class = %error.log_class(),
                "node channel connection failed; retrying with backoff"
            );
            failure_reported = true;
        }
        tokio::select! {
            biased;
            _ = client_shutdown(shutdown.as_mut()) => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = backoff.saturating_mul(2).min(timing.backoff_max);
    }
}

#[cfg(any(unix, windows))]
async fn client_shutdown(shutdown: Option<&mut tokio::sync::watch::Receiver<bool>>) {
    match shutdown {
        Some(shutdown) => {
            let _ = shutdown.wait_for(|value| *value).await;
        }
        None => std::future::pending().await,
    }
}

/// Serves one connected channel until it closes: command frames, the replies they earn, and pings.
#[cfg(unix)]
pub async fn serve_channel<S>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    agents: Arc<crate::nodes::agents::NodeAgents>,
    launch: Arc<crate::nodes::agents::launch::LaunchContext>,
    timing: ChannelTiming,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    serve_channel_inner(socket, agents, launch, timing, None, None).await;
}

/// Serve a channel whose `machine` was proven by its authenticated handshake.
#[cfg(unix)]
pub async fn serve_channel_with_skills<S>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    agents: Arc<crate::nodes::agents::NodeAgents>,
    launch: Arc<crate::nodes::agents::launch::LaunchContext>,
    timing: ChannelTiming,
    machine: Uuid,
    effect: Arc<dyn super::skills::SkillsEffect>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let receiver = super::skills::Connection::new(machine, Arc::clone(&agents), effect);
    serve_channel_inner(
        socket,
        agents,
        launch,
        timing,
        Some(receiver),
        Some(&mut shutdown),
    )
    .await;
}

#[cfg(any(unix, windows))]
async fn serve_channel_inner<S>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    agents: Arc<crate::nodes::agents::NodeAgents>,
    launch: Arc<crate::nodes::agents::launch::LaunchContext>,
    timing: ChannelTiming,
    mut skills: Option<super::skills::Connection>,
    mut shutdown: Option<&mut tokio::sync::watch::Receiver<bool>>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    use super::skills::{CANCEL, LOCAL};
    use tokio_tungstenite::tungstenite::Message as PeerMessage;
    let mut idle = Instant::now() + timing.idle_timeout;
    let mut pings =
        tokio::time::interval_at(Instant::now() + timing.ping_interval, timing.ping_interval);
    pings.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    use crate::nodes::agents::commands;
    // Command replies leave through this loop, the socket's only writer. A sent reply releases its
    // run's next turn and any preparation it started; an unsent one cancels a run it accepted.
    let (replies_tx, mut replies) =
        tokio::sync::mpsc::unbounded_channel::<(Option<Uuid>, commands::Dispatched)>();
    // The socket owns correlation IDs until emission. On a Skills-capable
    // socket, all UUID replies share this namespace, including legacy commands.
    let mut reserved = std::collections::HashSet::new();
    'channel: loop {
        tokio::select! {
            biased;
            _ = client_shutdown(shutdown.as_deref_mut()) => break,
            _ = tokio::time::sleep_until(idle) => break,
            completed = super::skills::next_replies(skills.as_mut()) => {
                let Some(completed) = completed else { break; };
                for (id, reply) in completed {
                    if !send_skills_reply(&mut socket, idle, &reply).await { break 'channel; }
                    reserved.remove(&id);
                }
            },
            frame = socket.next() => {
                match frame {
                    Some(Ok(PeerMessage::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(PeerMessage::Text(text))) => {
                        idle = Instant::now() + timing.idle_timeout;
                        if let Some(command) = command_frame(text.as_str()) {
                            let id = command["request_id"].as_str().and_then(|id| id.parse::<Uuid>().ok());
                            let reservation = id.filter(|_| skills.is_some());
                            if reservation.is_some_and(|id| !reserved.insert(id)) {
                                continue;
                            }
                            if let Some(kind @ (LOCAL | CANCEL)) = command["command"].as_str() {
                                let Some(id) = id else { continue; };
                                let reply = if text.len() > crate::node_commands::skills::MAX_FRAME_BYTES {
                                    Some(super::skills::oversized(id))
                                } else if let Some(receiver) = skills.as_mut() {
                                    receiver.handle(kind, text.as_str(), id)
                                } else {
                                    Some(super::skills::unavailable(id))
                                };
                                if let Some(reply) = reply {
                                    if !send_skills_reply(&mut socket, idle, &reply).await { break; }
                                    reserved.remove(&id);
                                }
                                continue;
                            }
                            // Admission commits in arrival order; the run is answered off the loop.
                            let admitted = commands::admit(&agents, &launch, command).await;
                            let reply_tx = replies_tx.clone();
                            tokio::spawn(async move {
                                let _ = reply_tx.send((reservation, admitted.run().await));
                            });
                        }
                    }
                    Some(Ok(_)) => idle = Instant::now() + timing.idle_timeout,
                }
            },
            Some((reservation, dispatched)) = replies.recv() => {
                let sent = tokio::time::timeout_at(idle,
                    socket.send(PeerMessage::Text(dispatched.reply.to_string().into()))).await;
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
                if let Some(id) = reservation {
                    reserved.remove(&id);
                }
                dispatched.delivered();
            },
            _ = pings.tick() => {
                if !matches!(tokio::time::timeout_at(idle,
                    socket.send(PeerMessage::Ping(Vec::new().into()))).await, Ok(Ok(()))) {
                    break;
                }
            },
        }
    }
    if let Some(receiver) = skills.as_mut() {
        drop(socket);
        receiver.drain().await;
    }
}

#[cfg(any(unix, windows))]
async fn send_skills_reply<S>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    idle: Instant,
    reply: &crate::node_commands::ReplyFrame,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let Ok(text) = serde_json::to_string(reply) else {
        return false;
    };
    let message = tokio_tungstenite::tungstenite::Message::Text(text.into());
    matches!(
        tokio::time::timeout_at(idle, socket.send(message)).await,
        Ok(Ok(()))
    )
}
