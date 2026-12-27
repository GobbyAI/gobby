//! Discord Gateway transport and resumable session. Activation owns the task lifecycle.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, Url};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_with_config, connect_async_with_config,
};

use crate::adapter::{AdapterError, InboundMessage, RateLimitReporter};
use crate::discord::{parse_reaction, parse_text};
use crate::platform_http::{MAX_RETRY_WAIT, PlatformHttp};
use crate::polling::InboundSink;
use crate::runtime::{Admission, Gate};

tokio::task_local! {
    /// The gate of the generation that owns this gateway run, if any.
    static GATEWAY_CLOSURE: Arc<Gate>;
}

/// Runs `run` with its gateway steps admitted through `gate` (`runtime::gateway_scope`).
pub(crate) fn closure_scope<F: Future>(gate: Arc<Gate>, run: F) -> impl Future<Output = F::Output> {
    GATEWAY_CLOSURE.scope(gate, run)
}

/// One outbound step's admission: `Ok(None)` outside any scope, `Err` once the gate is closed.
fn admit_step() -> Result<Option<Admission>, ()> {
    GATEWAY_CLOSURE
        .try_with(|gate| gate.admit().map(Some).ok_or(()))
        .unwrap_or(Ok(None))
}

const DEFAULT_ENDPOINT: &str = "wss://gateway.discord.gg/";
const UPGRADE_BUDGET: Duration = Duration::from_secs(10);
const HELLO_BUDGET: Duration = Duration::from_secs(10);
const WRITE_BUDGET: Duration = Duration::from_secs(5);
const AUTH_BUDGET: Duration = Duration::from_secs(30);
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_WRITE_BYTES: usize = 1024 * 1024;
const FAILURE_BUDGET: u32 = 8;
const IDENTIFY_INTENTS: u32 = (1 << 9) | (1 << 10) | (1 << 12) | (1 << 13) | (1 << 15);

type GatewaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Endpoint(Url);

impl Endpoint {
    fn admit(value: &str) -> Option<Self> {
        let authority = value
            .strip_prefix("wss://")?
            .split(['/', '?', '#'])
            .next()?;
        if authority.contains('@') || value.contains('\\') || value.chars().any(char::is_whitespace)
        {
            return None;
        }
        let mut url = Url::parse(value).ok()?;
        if url.scheme() != "wss"
            || url.port_or_known_default() != Some(443)
            || url.fragment().is_some()
        {
            return None;
        }
        let host = url.domain()?;
        let admitted = host == "gateway.discord.gg"
            || host
                .strip_suffix(".discord.gg")
                .and_then(|label| label.strip_prefix("gateway-"))
                .is_some_and(|region| {
                    !region.is_empty()
                        && !region.ends_with('-')
                        && region.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                });
        if !admitted {
            return None;
        }
        if url.path().is_empty() {
            url.set_path("/");
        }
        url.set_query(Some("v=10&encoding=json"));
        Some(Self(url))
    }

    async fn dial(&self, loopback: Option<SocketAddr>) -> Option<GatewaySocket> {
        let mut config = WebSocketConfig::default();
        config.max_frame_size = Some(MAX_FRAME_BYTES);
        config.max_message_size = Some(MAX_FRAME_BYTES);
        config.max_write_buffer_size = MAX_WRITE_BYTES;
        timeout(UPGRADE_BUDGET, async {
            if let Some(address) = loopback {
                // The test constructor admits only a literal loopback socket.
                // The logical WSS Host and path still go through the handshake.
                let stream = TcpStream::connect(address).await.ok()?;
                client_async_with_config(
                    self.0.as_str(),
                    MaybeTlsStream::Plain(stream),
                    Some(config),
                )
                .await
                .ok()
                .map(|(socket, _)| socket)
            } else {
                connect_async_with_config(self.0.as_str(), Some(config), true)
                    .await
                    .ok()
                    .map(|(socket, _)| socket)
            }
        })
        .await
        .ok()
        .flatten()
    }
}

async fn discover(
    http: &PlatformHttp,
    rate_limit: &RateLimitReporter,
) -> Result<Endpoint, AdapterError> {
    let reply = http
        .send(
            Method::GET,
            "gateway/bot",
            &|wait| rate_limit.report(wait),
            |request| request,
        )
        .await;
    let endpoint_error =
        || AdapterError::Platform("invalid Discord gateway discovery response".into());
    let reply = match reply.map_err(AdapterError::from) {
        Ok(reply) => reply,
        Err(AdapterError::Transient(_)) => {
            return Endpoint::admit(DEFAULT_ENDPOINT).ok_or_else(endpoint_error);
        }
        Err(_) => {
            return Err(AdapterError::Platform(
                "Discord gateway discovery refused".into(),
            ));
        }
    };
    let body = reply.json("Discord").map_err(|_| endpoint_error())?;
    let body = body.as_object().ok_or_else(endpoint_error)?;
    match body.get("url") {
        None | Some(Value::Null) => Endpoint::admit(DEFAULT_ENDPOINT).ok_or_else(endpoint_error),
        Some(Value::String(url)) => Endpoint::admit(url).ok_or_else(endpoint_error),
        Some(_) => Err(endpoint_error()),
    }
}

struct Session {
    id: String,
    bot_id: String,
    endpoint: Option<Endpoint>,
    cursor: u64,
}

impl Session {
    fn ready(data: &Value, sequence: Option<u64>) -> Option<Self> {
        let field = |value: &Value| {
            value
                .as_str()
                .filter(|field| !field.trim().is_empty())
                .map(str::to_owned)
        };
        Some(Self {
            id: field(&data["session_id"])?,
            bot_id: field(&data["user"]["id"])?,
            endpoint: Some(Endpoint::admit(data["resume_gateway_url"].as_str()?)?),
            cursor: sequence?,
        })
    }
}

#[derive(PartialEq, Eq)]
enum Phase {
    Identifying,
    Resuming,
    Established,
}

enum End {
    Backoff,
    InvalidSession,
    Fresh,
    Fatal,
    Closed,
}

/// Runs the dormant gateway session for one channel.
///
/// Activation requires a fail-closed process log filter for WebSocket dependency
/// targets that operator debug or trace directives cannot override. An isolated
/// fake gateway must verify at TRACE that the token, message body, and peer close
/// reason stay out of captured logs before activation wires this runner.
pub(super) async fn run(
    http: &PlatformHttp,
    rate_limit: &RateLimitReporter,
    token: &str,
    loopback: Option<SocketAddr>,
    channel: &str,
    sink: &dyn InboundSink,
) -> Result<(), AdapterError> {
    let discovery = match admit_step() {
        Ok(_discovering) => discover(http, rate_limit).await?,
        Err(()) => return Ok(()),
    };
    let mut session: Option<Session> = None;
    let mut failures = 0;
    loop {
        let endpoint = session
            .as_ref()
            .and_then(|session| session.endpoint.as_ref())
            .unwrap_or(&discovery);
        let dialed = match admit_step() {
            Ok(_dialing) => endpoint.dial(loopback).await,
            Err(()) => return Ok(()),
        };
        let reason = if let Some(mut socket) = dialed {
            run_connection(
                &mut socket,
                token,
                channel,
                sink,
                &mut session,
                &mut failures,
            )
            .await?
        } else {
            if let Some(session) = &mut session {
                session.endpoint = None;
            }
            End::Backoff
        };
        let invalid_session = match reason {
            End::Fatal => {
                return Err(AdapterError::Config(
                    "Discord gateway refused the session configuration".into(),
                ));
            }
            End::Fresh => {
                session = None;
                true
            }
            End::InvalidSession => true,
            End::Backoff => false,
            End::Closed => return Ok(()),
        };
        failures += 1;
        if failures >= FAILURE_BUDGET {
            return Err(AdapterError::Transient(
                "Discord gateway reconnect budget exhausted".into(),
            ));
        }
        let jitter = jitter_fraction()?;
        let delay = if invalid_session {
            Duration::from_secs_f64(1.0 + 4.0 * jitter)
        } else {
            let base = f64::from(1 << (failures - 1));
            Duration::from_secs_f64((base * (1.0 + jitter * 0.5)).min(MAX_RETRY_WAIT.as_secs_f64()))
        };
        sleep(delay).await;
    }
}

fn jitter_fraction() -> Result<f64, AdapterError> {
    let mut bytes = [0; 4];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| AdapterError::Transient("Discord gateway jitter unavailable".into()))?;
    Ok(f64::from(u32::from_ne_bytes(bytes)) / (f64::from(u32::MAX) + 1.0))
}

struct Heartbeat {
    interval: Duration,
    next: Instant,
    awaiting_ack: bool,
}

impl Heartbeat {
    fn new(interval: Duration) -> Result<Self, AdapterError> {
        Ok(Self {
            interval,
            next: Instant::now() + interval.mul_f64(jitter_fraction()?),
            awaiting_ack: false,
        })
    }

    async fn send(&mut self, socket: &mut GatewaySocket, sequence: Option<u64>) -> bool {
        let budget = if self.awaiting_ack {
            WRITE_BUDGET.min(self.next.saturating_duration_since(Instant::now()))
        } else {
            WRITE_BUDGET
        };
        let sent = send_json(socket, json!({"op": 1, "d": sequence}), budget).await;
        if sent && !self.awaiting_ack {
            self.awaiting_ack = true;
            self.next = Instant::now() + self.interval;
        }
        sent
    }
}

async fn run_connection(
    socket: &mut GatewaySocket,
    token: &str,
    channel: &str,
    sink: &dyn InboundSink,
    session: &mut Option<Session>,
    failures: &mut u32,
) -> Result<End, AdapterError> {
    let packet = match timeout(HELLO_BUDGET, receive(socket)).await {
        Ok(Ok(packet)) => packet,
        Ok(Err(ended)) => return Ok(ended),
        Err(_) => return Ok(End::Backoff),
    };
    let Some(interval) = packet["d"]["heartbeat_interval"]
        .as_u64()
        .filter(|millis| packet["op"].as_u64() == Some(10) && (1_000..=120_000).contains(millis))
    else {
        return Ok(End::Backoff);
    };
    let (mut phase, auth, mut received_sequence) = if let Some(session) = session.as_ref() {
        (
            Phase::Resuming,
            json!({"op":6, "d":{"token":token,"session_id":session.id,"seq":session.cursor}}),
            Some(session.cursor),
        )
    } else {
        (
            Phase::Identifying,
            json!({"op":2, "d":{
                "token":token, "intents":IDENTIFY_INTENTS,
                "properties":{"os":"linux","browser":"gobby","device":"gobby"}
            }}),
            None,
        )
    };
    let mut heartbeat = Heartbeat::new(Duration::from_millis(interval))?;
    let sent = match admit_step() {
        Ok(_sending) => send_json(socket, auth, WRITE_BUDGET).await,
        Err(()) => return Ok(End::Closed),
    };
    if !sent {
        return Ok(End::Backoff);
    }
    let auth_deadline = Instant::now() + AUTH_BUDGET;
    loop {
        let next = if phase == Phase::Established {
            heartbeat.next
        } else {
            heartbeat.next.min(auth_deadline)
        };
        let packet = tokio::select! {
            biased;
            _ = sleep_until(next) => {
                if phase != Phase::Established && Instant::now() >= auth_deadline {
                    return Ok(End::Backoff);
                }
                if heartbeat.awaiting_ack {
                    let _ = timeout(WRITE_BUDGET, socket.close(Some(CloseFrame {
                        code: CloseCode::from(4000), reason: "Heartbeat ACK timeout".into(),
                    }))).await;
                    return Ok(End::Backoff);
                }
                if !heartbeat.send(socket, received_sequence).await {
                    return Ok(End::Backoff);
                }
                continue;
            }
            packet = receive(socket) => match packet {
                Ok(packet) => packet,
                Err(ended) => return Ok(ended),
            }
        };
        match packet["op"].as_u64() {
            Some(0) => {
                let sequence = packet["s"].as_u64();
                if let Some(sequence) = sequence {
                    received_sequence = received_sequence.max(Some(sequence));
                }
                let event = packet["t"].as_str().unwrap_or_default();
                if event == "READY" && phase == Phase::Identifying {
                    let Some(ready) = Session::ready(&packet["d"], sequence) else {
                        return Ok(End::Backoff);
                    };
                    received_sequence = Some(ready.cursor);
                    *session = Some(ready);
                    phase = Phase::Established;
                    *failures = 0;
                    continue;
                }
                let recovered =
                    event == "RESUMED" && phase == Phase::Resuming && sequence.is_some();
                if let Some(session) = session.as_mut().filter(|_| phase != Phase::Identifying) {
                    if !dispatch(packet, sequence, session, channel, sink, next).await {
                        // A normal close invalidates the server's session. Drop the transport
                        // so the previous committed cursor can be used for replay.
                        return Ok(End::Backoff);
                    }
                    if recovered {
                        phase = Phase::Established;
                        *failures = 0;
                    }
                }
            }
            Some(1) => {
                if !heartbeat.send(socket, received_sequence).await {
                    return Ok(End::Backoff);
                }
            }
            Some(7) => return Ok(End::Backoff),
            Some(9) if packet["d"].as_bool() == Some(true) => return Ok(End::InvalidSession),
            Some(9) => return Ok(End::Fresh),
            Some(11) => heartbeat.awaiting_ack = false,
            _ => {}
        }
    }
}

async fn dispatch(
    mut packet: Value,
    sequence: Option<u64>,
    session: &mut Session,
    channel: &str,
    sink: &dyn InboundSink,
    deadline: Instant,
) -> bool {
    if sequence.is_some_and(|sequence| sequence <= session.cursor) {
        tracing::debug!("ignoring duplicate Discord gateway dispatch");
        return true;
    }
    let data = packet
        .as_object_mut()
        .and_then(|packet| packet.remove("d"))
        .unwrap_or_default();
    match normalize(
        packet["t"].as_str().unwrap_or_default(),
        data,
        sequence,
        session,
    ) {
        Ok(Some(message)) => {
            let deadline = deadline.min(Instant::now() + WRITE_BUDGET);
            let result = timeout_at(deadline, sink.handle_inbound(channel, vec![message])).await;
            if !matches!(result, Ok(Ok(_))) {
                tracing::debug!("Discord gateway delivery did not complete");
                return false;
            }
        }
        Ok(None) => tracing::debug!("ignoring Discord gateway dispatch"),
        Err(_) => tracing::debug!("ignoring malformed Discord gateway dispatch"),
    }
    if let Some(sequence) = sequence {
        session.cursor = sequence;
    }
    true
}

fn normalize(
    event: &str,
    data: Value,
    sequence: Option<u64>,
    session: &Session,
) -> Result<Option<InboundMessage>, AdapterError> {
    match event {
        "MESSAGE_CREATE" => {
            let author = &data["author"];
            if author["bot"].as_bool() == Some(true)
                || author["id"].as_str() == Some(&session.bot_id)
            {
                return Ok(None);
            }
            let Value::Object(data) = data else {
                return Err(AdapterError::Malformed);
            };
            parse_text(data)
        }
        "MESSAGE_REACTION_ADD" => {
            if data["user_id"].as_str() == Some(&session.bot_id) {
                return Ok(None);
            }
            let mut message = parse_reaction(Some(data))?;
            if let (Some(message), Some(sequence)) = (&mut message, sequence) {
                message.platform_message_id =
                    Some(format!("reaction-event:added:{}:{sequence}", session.id));
            }
            Ok(message)
        }
        _ => Ok(None),
    }
}

async fn send_json(socket: &mut GatewaySocket, payload: Value, budget: Duration) -> bool {
    matches!(
        timeout(
            budget,
            socket.send(Message::Text(payload.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    )
}

async fn receive(socket: &mut GatewaySocket) -> Result<Value, End> {
    loop {
        let packet = match socket.next().await {
            Some(Ok(Message::Text(text))) => serde_json::from_str(&text),
            Some(Ok(Message::Binary(bytes))) => serde_json::from_slice(&bytes),
            Some(Ok(Message::Close(frame))) => {
                return Err(match frame.map(|frame| u16::from(frame.code)) {
                    Some(4004 | 4010..=4014) => End::Fatal,
                    Some(4007 | 4009) => End::Fresh,
                    _ => End::Backoff,
                });
            }
            Some(Ok(Message::Ping(_))) => {
                if !matches!(timeout(WRITE_BUDGET, socket.flush()).await, Ok(Ok(()))) {
                    return Err(End::Backoff);
                }
                continue;
            }
            Some(Ok(Message::Pong(_) | Message::Frame(_))) => continue,
            _ => return Err(End::Backoff),
        };
        return match packet {
            Ok(packet @ Value::Object(_)) => Ok(packet),
            _ => Err(End::Backoff),
        };
    }
}
