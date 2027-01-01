#[path = "common/fake_http.rs"]
mod fake_http;

#[cfg(unix)]
#[path = "common/inbound_sink.rs"]
pub mod inbound_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use fake_http::{FakeHttp, Reply, ticking};
use futures_util::{SinkExt, StreamExt};
use gobby_comms::adapter::{AdapterError, ChannelAdapter, InboundMessage, SecretLookup};
use gobby_comms::discord::DiscordAdapter;
use gobby_comms::model::ChannelConfig;
use gobby_comms::polling::{InboundSink, SinkError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite::tungstenite::http::Response as HttpResponse;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error, Message, error::ProtocolError, protocol::CloseFrame};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};
use uuid::Uuid;

const TOKEN: &str = "dc2-fixture-bot-token";
const URL: &str = "wss://gateway.discord.gg/initial?v=2&private=discard";
const RESUME_URL: &str = "wss://gateway-us-east1-b.discord.gg/resume?encoding=etf";
const BUDGET: Duration = Duration::from_secs(10);
type Socket = WebSocketStream<TcpStream>;

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        (name == "DISCORD_BOT_TOKEN").then(|| TOKEN.into())
    }
}

#[derive(Default)]
struct Sink {
    delegate: Option<(Arc<dyn InboundSink>, UnboundedSender<bool>)>,
    seen: Mutex<Vec<String>>,
    stored: Mutex<Vec<InboundMessage>>,
}

impl InboundSink for Sink {
    fn handle_inbound<'a>(
        &'a self,
        channel: &'a str,
        batch: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        if let Some((sink, outcomes)) = &self.delegate {
            return Box::pin(async move {
                let result = sink.handle_inbound(channel, batch).await;
                let _ = outcomes.send(result.is_ok());
                result
            });
        }
        Box::pin(async move {
            let mut seen = self.seen.lock().unwrap();
            for message in &batch {
                let id = message.platform_message_id.as_ref().unwrap();
                if id == "retry-me" && !seen.iter().any(|seen| seen == id) {
                    seen.push(id.clone());
                    return Err(std::io::Error::other("dc2-private-sink-detail").into());
                }
                seen.push(id.clone());
            }
            self.stored.lock().unwrap().extend(batch.iter().cloned());
            Ok(batch)
        })
    }

    fn idle<'a>(&'a self, _channel: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Debug, PartialEq)]
struct Upgrade {
    host: String,
    path: String,
    had_authorization: bool,
}

struct RecordUpgrade<'a>(&'a mut Option<Upgrade>);

impl Callback for RecordUpgrade<'_> {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        *self.0 = Some(Upgrade {
            host: request.headers()["host"].to_str().unwrap().into(),
            path: request.uri().to_string(),
            had_authorization: request.headers().contains_key("authorization"),
        });
        Ok(response)
    }
}

struct RedirectUpgrade(&'static str);

impl Callback for RedirectUpgrade {
    fn on_request(self, _: &Request, _: Response) -> Result<Response, ErrorResponse> {
        Err(HttpResponse::builder()
            .status(302)
            .header("location", self.0)
            .body(None)
            .unwrap())
    }
}

struct Harness {
    discovery: Option<FakeHttp>,
    gateway: TcpListener,
    gateway_run: JoinHandle<Result<(), AdapterError>>,
    sink: Arc<Sink>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.gateway_run.abort();
    }
}

impl Harness {
    async fn start(replies: Vec<Reply>) -> Self {
        Self::start_with_sink(replies, Arc::new(Sink::default())).await
    }

    async fn start_with_sink(replies: Vec<Reply>, sink: Arc<Sink>) -> Self {
        let discovery = FakeHttp::serve(replies);
        let rest_address = discovery
            .root()
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .unwrap();
        let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let adapter =
            DiscordAdapter::with_loopback_gateway(rest_address, gateway.local_addr().unwrap())
                .expect("literal loopback endpoints");
        let config = ChannelConfig {
            id: Uuid::nil(),
            channel_type: "discord".into(),
            name: "fixture".into(),
            enabled: true,
            config_json: Map::new(),
            webhook_secret: None,
        };
        adapter.connect(&config, &Secrets).await.unwrap();
        let target = Arc::clone(&sink);
        let gateway_run =
            tokio::spawn(async move { adapter.run_gateway("fixture", target.as_ref()).await });
        Self {
            discovery: Some(discovery),
            gateway,
            gateway_run,
            sink,
        }
    }

    async fn tcp(&mut self) -> TcpStream {
        tokio::select! {
            result = &mut self.gateway_run => panic!("gateway returned before expected upgrade: {result:?}"),
            result = timeout(Duration::from_secs(150), self.gateway.accept()) => result.expect("expected gateway upgrade").unwrap().0,
        }
    }

    async fn accept(&mut self) -> (Socket, Upgrade) {
        let tcp = self.tcp().await;
        let mut event = None;
        let socket = timeout(BUDGET, accept_hdr_async(tcp, RecordUpgrade(&mut event)))
            .await
            .expect("bounded handshake")
            .unwrap();
        (socket, event.expect("record upgrade"))
    }

    async fn stopped(&mut self) -> Result<(), AdapterError> {
        timeout(BUDGET, &mut self.gateway_run)
            .await
            .expect("bounded terminal stop")
            .unwrap()
    }

    fn discovery_requests(&mut self) -> Vec<fake_http::Request> {
        self.discovery.take().unwrap().finish()
    }
}

fn discovery() -> Vec<Reply> {
    vec![Reply::json(&json!({"url": URL}))]
}

async fn frame(socket: &mut Socket, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn recv(socket: &mut Socket) -> Value {
    let raw = timeout(BUDGET, socket.next())
        .await
        .expect("expected gateway frame")
        .expect("socket open")
        .expect("valid websocket frame");
    serde_json::from_str(raw.to_text().expect("JSON text")).unwrap()
}

async fn hello(socket: &mut Socket, milliseconds: u64) {
    frame(
        socket,
        json!({"op": 10, "d": {"heartbeat_interval": milliseconds}}),
    )
    .await;
}

async fn ready(socket: &mut Socket, session: &str, seq: u64, resume: &str) {
    frame(
        socket,
        json!({"op": 0, "t": "READY", "s": seq, "d": {
            "session_id": session, "resume_gateway_url": resume, "user": {"id": "bot"}
        }}),
    )
    .await;
}

async fn provider_close(socket: &mut Socket, code: u16) {
    socket
        .close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "dc2-private-provider-reason".into(),
        }))
        .await
        .unwrap();
}

async fn expect_termination(socket: &mut Socket, resumable: bool) {
    timeout(BUDGET, async {
        loop {
            match socket.next().await {
                None
                | Some(Err(Error::ConnectionClosed | Error::AlreadyClosed))
                | Some(Err(Error::Protocol(ProtocolError::ResetWithoutClosingHandshake))) => break,
                Some(Err(Error::Io(error)))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                    ) =>
                {
                    break;
                }
                Some(Ok(Message::Close(frame))) => {
                    if resumable {
                        assert!(
                            frame.is_none_or(|frame| !matches!(u16::from(frame.code), 1000 | 1001))
                        );
                    }
                    break;
                }
                Some(Ok(Message::Text(text))) if resumable => {
                    let heartbeat: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(
                        heartbeat["op"], 1,
                        "only an already queued heartbeat can precede termination"
                    );
                }
                frame => panic!(
                    "expected transport termination before any further protocol action: {frame:?}"
                ),
            }
        }
    })
    .await
    .expect("transport must terminate within the budget");
}

fn assert_resume(value: Value, session: &str, sequence: u64) {
    assert_eq!(
        value,
        json!({"op": 6, "d": {"token": TOKEN, "session_id": session, "seq": sequence}})
    );
}

fn assert_safe_error(error: &AdapterError) {
    let diagnostic = format!("{error:?} {error}");
    for private in [
        TOKEN,
        "dc2-private",
        "private=discard",
        "gateway.discord.gg",
    ] {
        assert!(!diagnostic.contains(private));
    }
}

#[tokio::test(start_paused = true)]
async fn discovers_and_admits_gateway_endpoints() {
    ticking(async {
        let mut harness = Harness::start(discovery()).await;
        let (_socket, upgrade) = harness.accept().await;
        assert_eq!(upgrade, Upgrade {
            host: "gateway.discord.gg".into(),
            path: "/initial?v=10&encoding=json".into(),
            had_authorization: false,
        });
        let http = harness.discovery_requests();
        assert_eq!(http.len(), 1);
        assert_eq!(http[0].method, "GET");
        assert_eq!(http[0].path, "/api/v10/gateway/bot");
        assert_eq!(http[0].header("authorization"), Some("Bot dc2-fixture-bot-token"));

        let mut fallback = Harness::start(vec![
            Reply::Answer(503, vec![], "{}".into()),
            Reply::Answer(503, vec![], "{}".into()),
            Reply::Answer(503, vec![], "{}".into()),
            Reply::Answer(503, vec![], "{}".into()),
        ]).await;
        let (_, upgrade) = fallback.accept().await;
        assert_eq!(upgrade.path, "/?v=10&encoding=json");

        for reply in [
            Reply::json(&json!({"url": "ws://gateway.discord.gg/?dc2-private"})),
            Reply::json(&json!({"url":"wss://gateway.discord.gg.attacker.invalid/"})),
            Reply::json(&json!({"url":"wss://gateway.discord.gg:444/"})),
            Reply::json(&json!({"url":"wss://dc2-private@gateway.discord.gg/"})),
            Reply::Answer(401, vec![], TOKEN.into()),
        ] {
            let mut invalid = Harness::start(vec![reply]).await;
            tokio::select! {
                result = &mut invalid.gateway_run => {
                    let failure = result.unwrap().expect_err("invalid discovery must stop");
                    assert!(!matches!(failure, AdapterError::Unsupported));
                    assert_safe_error(&failure);
                },
                unexpected = invalid.gateway.accept() => panic!("unsafe discovery dialed fake gateway: {unexpected:?}"),
            }
        }
    }).await;
}

#[tokio::test(start_paused = true)]
async fn identifies_and_heartbeats_after_hello() {
    ticking(async {
        let mut harness = Harness::start(discovery()).await;
        let (mut socket, _) = harness.accept().await;
        assert!(
            timeout(Duration::from_secs(2), socket.next())
                .await
                .is_err(),
            "auth before HELLO"
        );
        hello(&mut socket, 4000).await;
        assert_eq!(
            recv(&mut socket).await,
            json!({"op": 2, "d": {
                "token": TOKEN, "intents": 46592,
                "properties": {"os":"linux","browser":"gobby","device":"gobby"}
            }})
        );
        ready(&mut socket, "session", 7, RESUME_URL).await;
        let first = recv(&mut socket).await;
        assert_eq!(first["op"], 1);
        assert!(first["d"].is_null() || first["d"] == 7);
        frame(&mut socket, json!({"op": 11})).await;
        frame(&mut socket, json!({"op": 0, "t": "OTHER", "s": 8, "d": {}})).await;
        frame(&mut socket, json!({"op": 1})).await;
        assert_eq!(recv(&mut socket).await, json!({"op": 1, "d": 8}));
        frame(&mut socket, json!({"op": 11})).await;
        assert_eq!(recv(&mut socket).await, json!({"op": 1, "d": 8}));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn resumes_at_ready_endpoint_after_disconnect() {
    ticking(async {
        let mut harness = Harness::start(discovery()).await;
        let (mut initial, _) = harness.accept().await;
        hello(&mut initial, 60_000).await;
        assert_eq!(recv(&mut initial).await["op"], 2);
        ready(&mut initial, "session", 7, RESUME_URL).await;
        frame(
            &mut initial,
            json!({"op": 0, "t": "OTHER", "s": 8, "d": {}}),
        )
        .await;
        provider_close(&mut initial, 1000).await;
        let (mut resumed, upgrade) = harness.accept().await;
        assert_eq!(upgrade.host, "gateway-us-east1-b.discord.gg");
        assert_eq!(upgrade.path, "/resume?v=10&encoding=json");
        hello(&mut resumed, 60_000).await;
        assert_resume(recv(&mut resumed).await, "session", 8);
        frame(
            &mut resumed,
            json!({"op": 0, "t": "RESUMED", "s": 9, "d": {}}),
        )
        .await;
        frame(&mut resumed, json!({"op": 7})).await;
        let (mut requested, _) = harness.accept().await;
        hello(&mut requested, 60_000).await;
        assert_resume(recv(&mut requested).await, "session", 9);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn refuses_untrusted_resume_and_redirect() {
    ticking(async {
        let mut harness = Harness::start(discovery()).await;
        let (mut initial, _) = harness.accept().await;
        hello(&mut initial, 60_000).await;
        assert_eq!(recv(&mut initial).await["op"], 2);
        ready(
            &mut initial,
            "incomplete",
            7,
            "wss://gateway.discord.gg.attacker.invalid/?dc2-private",
        )
        .await;
        let (mut restarted, upgrade) = harness.accept().await;
        assert_eq!(upgrade.host, "gateway.discord.gg");
        assert_eq!(upgrade.path, "/initial?v=10&encoding=json");
        hello(&mut restarted, 60_000).await;
        assert_eq!(recv(&mut restarted).await["op"], 2);

        let location = "wss://gateway-us-east1-b.discord.gg/redirect?v=10&encoding=json";
        provider_close(&mut restarted, 1000).await;
        let tcp = harness.tcp().await;
        let rejected = accept_hdr_async(tcp, RedirectUpgrade(location)).await;
        assert!(rejected.is_err());
        let (_, next) = timeout(BUDGET, harness.accept())
            .await
            .expect("bounded retry after redirect");
        assert_eq!(
            next,
            Upgrade {
                host: "gateway.discord.gg".into(),
                path: "/initial?v=10&encoding=json".into(),
                had_authorization: false,
            }
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn recovers_and_stops_on_gateway_failures() {
    ticking(async {
        let mut harness = Harness::start(discovery()).await;
        let (mut initial, _) = harness.accept().await;
        hello(&mut initial, 4000).await;
        assert_eq!(recv(&mut initial).await["op"], 2);
        ready(&mut initial, "session", 7, RESUME_URL).await;
        assert_eq!(recv(&mut initial).await["op"], 1);
        let first_heartbeat = Instant::now();
        sleep(Duration::from_secs(2)).await;
        frame(&mut initial, json!({"op": 1})).await;
        assert_eq!(recv(&mut initial).await, json!({"op": 1, "d": 7}));
        let close = timeout_at(first_heartbeat + Duration::from_secs(5), initial.next())
            .await
            .expect("the server request must not extend the outstanding ACK deadline")
            .unwrap()
            .unwrap();
        assert!(matches!(close, Message::Close(Some(frame)) if u16::from(frame.code) == 4000));
        let (mut resumed, _) = harness.accept().await;
        hello(&mut resumed, 60_000).await;
        assert_resume(recv(&mut resumed).await, "session", 7);
        frame(&mut resumed, json!({"op": 9, "d": true})).await;
        let (mut retry, _) = harness.accept().await;
        hello(&mut retry, 60_000).await;
        assert_resume(recv(&mut retry).await, "session", 7);
        frame(&mut retry, json!({"op": 9, "d": false})).await;
        let (mut identified, upgrade) = harness.accept().await;
        assert_eq!(upgrade.path, "/initial?v=10&encoding=json");
        hello(&mut identified, 60_000).await;
        assert_eq!(recv(&mut identified).await["op"], 2);
        ready(&mut identified, "fresh", 1, RESUME_URL).await;
        provider_close(&mut identified, 4009).await;
        let (mut stale, _) = harness.accept().await;
        hello(&mut stale, 60_000).await;
        assert_eq!(recv(&mut stale).await["op"], 2);
        provider_close(&mut stale, 4014).await;
        let error = harness
            .stopped()
            .await
            .expect_err("fatal close must end the gateway");
        assert!(matches!(error, AdapterError::Config(_)));
        assert_safe_error(&error);
    })
    .await;
}

fn chat(seq: u64, id: &str, sender: &str, bot: bool) -> Value {
    json!({"op":0, "t":"MESSAGE_CREATE", "s":seq, "d":{
        "id": id, "channel_id":"channel", "content":"Hello", "author":{"id":sender,"bot":bot}
    }})
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn native_sink_failure_leaves_the_gateway_cursor_for_durable_retry() {
    use inbound_support::{Effect, Fixture, Insert};

    ticking(async {
        let inbound = Fixture::new("discord", json!({}), false);
        inbound.state.lock().unwrap().insert = Some(Insert::Fail("durable-retry".into()));
        let (outcomes, mut handled) = tokio::sync::mpsc::unbounded_channel();
        let sink = Arc::new(Sink {
            delegate: Some((inbound.sink.clone(), outcomes)),
            ..Sink::default()
        });
        let mut harness = Harness::start_with_sink(discovery(), sink).await;
        let (mut initial, _) = harness.accept().await;
        hello(&mut initial, 60_000).await;
        assert_eq!(recv(&mut initial).await["op"], 2);
        ready(&mut initial, "storage-session", 10, RESUME_URL).await;
        frame(&mut initial, chat(11, "durable-retry", "human", false)).await;
        expect_termination(&mut initial, true).await;
        assert!(
            !handled
                .try_recv()
                .expect("first dispatch reaches the inbound sink")
        );
        assert!(inbound.state.lock().unwrap().rows.is_empty());

        let (mut retry, _) = harness.accept().await;
        hello(&mut retry, 60_000).await;
        assert_resume(recv(&mut retry).await, "storage-session", 10);
        frame(&mut retry, chat(11, "durable-retry", "human", false)).await;
        assert_eq!(
            timeout(BUDGET, handled.recv())
                .await
                .expect("replay must reach the inbound sink"),
            Some(true),
            "the native sink must accept the replay after the transient insert failure"
        );
        frame(&mut retry, json!({"op": 7})).await;
        let (mut resumed, _) = harness.accept().await;
        hello(&mut resumed, 60_000).await;
        assert_resume(recv(&mut resumed).await, "storage-session", 11);
        provider_close(&mut resumed, 4014).await;
        assert!(harness.stopped().await.is_err());

        let state = inbound.state.lock().unwrap();
        assert_eq!(state.rows.len(), 1);
        assert_eq!(
            state.rows[0].platform_message_id.as_deref(),
            Some("durable-retry")
        );
        assert_eq!(
            state
                .effects
                .iter()
                .filter(|effect| **effect == Effect::Insert("durable-retry".into()))
                .count(),
            2
        );
        assert_eq!(
            state
                .effects
                .iter()
                .filter(|effect| **effect == Effect::Event("durable-retry".into()))
                .count(),
            1
        );
    })
    .await;
}

fn reaction(seq: u64, sender: &str) -> Value {
    json!({"op":0, "t":"MESSAGE_REACTION_ADD", "s":seq, "d":{
        "message_id":"test", "channel_id":"channel", "user_id":sender, "emoji":{"name":"plus"}
    }})
}

#[tokio::test(start_paused = true)]
async fn filters_and_dedupes_gateway_dispatches() {
    ticking(async {
        let mut harness = Harness::start(discovery()).await;
        let (mut initial, _) = harness.accept().await;
        hello(&mut initial, 60_000).await;
        assert_eq!(recv(&mut initial).await["op"], 2);
        frame(&mut initial, chat(1, "pre-ready", "human", false)).await;
        frame(
            &mut initial,
            json!({"op": 0, "t": "READY", "s": 2, "d": {
                "session_id":"incomplete", "resume_gateway_url":RESUME_URL
            }}),
        )
        .await;
        let _ = initial
            .send(Message::Text(
                chat(3, "after-incomplete-ready", "human", false)
                    .to_string()
                    .into(),
            ))
            .await;
        let (mut active, _) = harness.accept().await;
        hello(&mut active, 60_000).await;
        assert_eq!(recv(&mut active).await["op"], 2);
        ready(&mut active, "session", 3, RESUME_URL).await;
        frame(&mut active, chat(4, "other-bot", "other", true)).await;
        frame(&mut active, chat(5, "self", "bot", false)).await;
        frame(&mut active, reaction(6, "bot")).await;
        frame(&mut active, chat(7, "good", "human", false)).await;
        frame(&mut active, reaction(8, "human")).await;
        frame(&mut active, reaction(9, "human")).await;
        frame(
            &mut active,
            json!({"op":0, "t":"MESSAGE_CREATE", "s":10, "d":{
                "id":"poison", "content":32, "channel_id":"channel", "author":{"id":"human"}
            }}),
        )
        .await;
        frame(&mut active, chat(11, "retry-me", "human", false)).await;
        expect_termination(&mut active, true).await;

        let (mut retry, _) = harness.accept().await;
        hello(&mut retry, 60_000).await;
        assert_resume(recv(&mut retry).await, "session", 10);
        frame(&mut retry, chat(11, "retry-me", "human", false)).await;
        frame(&mut retry, reaction(12, "bot")).await;
        frame(&mut retry, json!({"op": 1})).await;
        let mut heartbeat = recv(&mut retry).await;
        if heartbeat == json!({"op":1, "d":10}) || heartbeat == json!({"op":1, "d":11}) {
            heartbeat = recv(&mut retry).await;
        }
        assert_eq!(heartbeat, json!({"op":1, "d":12}));
        {
            let seen = harness.sink.seen.lock().unwrap();
            assert_eq!(seen.iter().filter(|id| *id == "retry-me").count(), 2);
            assert!(
                !seen
                    .iter()
                    .any(|id| id == "reaction-event:added:session:12")
            );
        }
        frame(&mut retry, json!({"op":0, "t":"RESUMED", "s":13, "d":{}})).await;
        frame(&mut retry, chat(11, "retry-me", "human", false)).await;
        frame(&mut retry, json!({"op":9, "d":false})).await;
        let (mut new_session, _) = harness.accept().await;
        hello(&mut new_session, 60_000).await;
        assert_eq!(recv(&mut new_session).await["op"], 2);
        ready(&mut new_session, "second", 7, RESUME_URL).await;
        frame(&mut new_session, reaction(8, "human")).await;
        provider_close(&mut new_session, 4014).await;
        assert!(harness.stopped().await.is_err());
        let stored = harness.sink.stored.lock().unwrap();
        let ids: Vec<_> = stored
            .iter()
            .map(|message| message.platform_message_id.as_deref().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "good",
                "reaction-event:added:session:8",
                "reaction-event:added:session:9",
                "retry-me",
                "reaction-event:added:second:8"
            ]
        );
        assert_eq!(stored[0].platform_destination, "channel");
        assert_eq!(stored[0].sender.as_ref().unwrap().platform_user_id, "human");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn bounds_gateway_io_and_redacts_diagnostics() {
    ticking(async {
        let mut harness = Harness::start(discovery()).await;
        let (mut incomplete, _) = harness.accept().await;
        hello(&mut incomplete, 0).await;
        let (mut oversized, _) = harness.accept().await;
        let valid_hello = json!({"op":10, "d":{
            "heartbeat_interval":60_000, "padding":"x".repeat(8 * 1024 * 1024)
        }})
        .to_string();
        assert!(valid_hello.len() > 8 * 1024 * 1024);
        // The reader may close as soon as it has the oversized frame header.
        let _ = timeout(BUDGET, oversized.send(Message::Text(valid_hello.into())))
            .await
            .expect("bounded oversized frame send");
        expect_termination(&mut oversized, false).await;
        let (_silent, _) = harness.accept().await;
        for _ in 3..8 {
            // Fail the upgrade before any provider auth frame can be sent.
            drop(harness.tcp().await);
        }
        let (mut ninth_attempt, _) = harness.accept().await;
        hello(&mut ninth_attempt, 60_000).await;
        assert_eq!(recv(&mut ninth_attempt).await["op"], 2);
        provider_close(&mut ninth_attempt, 4014).await;
        let error = harness
            .stopped()
            .await
            .expect_err("fatal close must end the gateway");
        assert!(matches!(error, AdapterError::Config(_)));
        assert_safe_error(&error);
    })
    .await;
}
