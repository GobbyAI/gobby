//! What the terminal WebSocket handlers send, publish and settle over synthetic effects.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::Snapshot;
use gobby_terminals::frames::{FrameError, RenderEncoding, ServerMessage, TerminalFrame};
use gobby_terminals::repository::{State, Terminal};
use gobby_terminals::turn_observer::TerminalTurnObserver;
use gobby_terminals::write::BoxFuture;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream,
    HOST_UPGRADE_BUDGET, HostFrame, Locator, TerminalEffects, TerminalHandle, TerminalLease,
    TerminalWs,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::common::terminal;

const TERMINAL: Uuid = Uuid::from_u128(3);
const EPOCH: &str = "fixture-host-epoch";

fn row() -> Terminal {
    Terminal {
        id: TERMINAL,
        state: State::Live,
        host_epoch: Some(EPOCH.into()),
        ..terminal()
    }
}

fn locator(epoch: &str, generation: u64) -> Locator {
    Locator {
        host_epoch: epoch.into(),
        generation: Some(generation),
        frame_socket: PathBuf::from("/fixture/gterm-frames.sock"),
        host_terminal_id: Some("host-terminal".into()),
        capabilities: vec!["terminal_theme".into(), "other".into()],
    }
}

/// Ends with a closed stream once its sender is dropped.
struct Stream(mpsc::UnboundedReceiver<HostFrame>);

impl FrameStream for Stream {
    fn recv(&mut self) -> BoxFuture<'_, Result<HostFrame, FrameError>> {
        Box::pin(async { self.0.recv().await.ok_or(FrameError::Closed) })
    }
}

struct Effects {
    /// Answered in order. The last answer repeats.
    locators: Mutex<VecDeque<Result<Locator, AttachFailure>>>,
    streams: Mutex<VecDeque<Stream>>,
    window: Duration,
}

impl Effects {
    /// Effects with one stream per sender returned.
    fn new(
        locators: impl IntoIterator<Item = Result<Locator, AttachFailure>>,
        streams: usize,
    ) -> (Self, VecDeque<mpsc::UnboundedSender<HostFrame>>) {
        let (senders, receivers): (VecDeque<_>, VecDeque<_>) = (0..streams)
            .map(|_| {
                let (sender, receiver) = mpsc::unbounded_channel();
                (sender, Stream(receiver))
            })
            .unzip();
        let effects = Self {
            locators: Mutex::new(locators.into_iter().collect()),
            streams: Mutex::new(receivers),
            window: HOST_UPGRADE_BUDGET,
        };
        (effects, senders)
    }
}

impl TerminalEffects for Effects {
    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        Box::pin(async move { Ok((id == TERMINAL).then(row)) })
    }

    fn machine_owner(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        panic!("a break-glass caller is bound to no user")
    }

    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        Box::pin(async {
            let mut locators = self.locators.lock().expect("locators");
            if locators.len() > 1 {
                locators.pop_front().expect("a queued answer")
            } else {
                locators.front().cloned().expect("a last answer")
            }
        })
    }

    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        Box::pin(async {
            let stream = self.streams.lock().expect("streams").pop_front();
            Ok(Box::new(stream.expect("no stream is left to open")) as Box<dyn FrameStream>)
        })
    }

    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        Box::pin(async { Ok(Snapshot::default()) })
    }

    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        Box::pin(async {
            CreateOutcome {
                terminal_id: Some(TERMINAL),
                success: true,
                error: None,
                error_detail: None,
            }
        })
    }

    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn reopen_window(&self) -> Duration {
        self.window
    }
}

struct Published(mpsc::UnboundedSender<Value>);

impl FramePublisher for Published {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        let [frame] = frames.as_slice() else {
            panic!("a terminal event is one frame");
        };
        let frame: Value = serde_json::from_str(frame).expect("event JSON");
        assert_eq!(&frame, filter);
        self.0.send(frame).map_err(|_| PublishRefused)
    }
}

struct Socket(mpsc::UnboundedSender<Value>);

impl WsSender for Socket {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("the family sends text frames");
        };
        let frame = serde_json::from_str(&text).expect("frame JSON");
        let sent = self.0.send(frame).map_err(|_| WsSendRefused);
        Box::pin(async move { sent })
    }

    fn close(&self, _: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("unexpected close: {reason}")
    }
}

struct Fixture {
    port: Arc<dyn WsClaimPort>,
    lease: Arc<TerminalLease>,
    published: mpsc::UnboundedReceiver<Value>,
}

impl Fixture {
    fn new(effects: Effects) -> Self {
        Self::with(effects, Extensions::new())
    }

    fn with(effects: Effects, mut extensions: Extensions) -> Self {
        let lease = TerminalLease::new(Arc::new(effects));
        let handle = TerminalHandle::default();
        handle.bind(Arc::clone(&lease));
        extensions.insert(handle);
        let (publisher, published) = mpsc::unbounded_channel();
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(Published(publisher)),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Self {
            port: TerminalWs::ports(Arc::new(context))
                .claims
                .expect("the family claims messages"),
            lease,
            published,
        }
    }

    async fn send(&self, client: &Client, kind: &'static str, mut payload: Value) {
        payload["type"] = json!(kind);
        payload["terminal_id"] = json!(TERMINAL);
        self.port
            .handle(&client.connection, kind, payload)
            .await
            .expect("the claim is handled");
    }

    /// Attach and return the accepted result.
    async fn attach(&self, client: &mut Client, delivery: &str) -> Value {
        let payload = json!({"frame_delivery": delivery});
        self.send(client, "terminal_attach", payload).await;
        let result = client.next("terminal_attach_result").await;
        assert_eq!(result["success"], true, "{result}");
        result
    }
}

struct Client {
    connection: WsConnection,
    frames: mpsc::UnboundedReceiver<Value>,
}

impl Client {
    fn new(id: u64) -> Self {
        let (sender, frames) = mpsc::unbounded_channel();
        Self {
            connection: WsConnection {
                id: WsConnectionId::new(id),
                caller: Caller::BreakGlass,
                sender: Arc::new(Socket(sender)),
            },
            frames,
        }
    }

    async fn next(&mut self, kind: &str) -> Value {
        let frame = self.frames.recv().await.expect("an open socket");
        assert_eq!(frame["type"], kind, "{frame}");
        frame
    }
}

fn output(text: &str) -> HostFrame {
    HostFrame {
        message: ServerMessage::Terminal(TerminalFrame {
            seq: 1,
            width: 80,
            height: 24,
            full: true,
            bytes: text.as_bytes().to_vec(),
        }),
        raw: Vec::new(),
    }
}

#[tokio::test]
async fn focus_is_recorded_for_the_creating_connection_only() {
    let (effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 0);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let id = fixture.attach(&mut client, "direct").await["attachment_id"].clone();
    let take = json!({"attachment_id": id});
    fixture.send(&client, "terminal_take_control", take).await;
    assert_eq!(
        client.next("terminal_control_result").await["granted"],
        true
    );

    let registry = fixture.lease.registry();
    let focus = |focused: bool| json!({"attachment_id": id, "focused": focused});
    let mut other = Client::new(2);
    fixture.send(&other, "terminal_focus", focus(true)).await;
    assert!(!registry.focus_held(TERMINAL).await);
    fixture.send(&client, "terminal_focus", focus(true)).await;
    assert!(registry.focus_held(TERMINAL).await);
    fixture.send(&other, "terminal_focus", focus(false)).await;
    assert!(registry.focus_held(TERMINAL).await);
    fixture.send(&client, "terminal_focus", focus(false)).await;
    assert!(!registry.focus_held(TERMINAL).await);
    assert!(client.frames.try_recv().is_err(), "focus has no reply");
    assert!(other.frames.try_recv().is_err(), "focus has no reply");
}

#[tokio::test]
async fn a_direct_attach_hands_over_the_host_coordinates() {
    let (effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);

    let direct = fixture.attach(&mut client, "direct").await;
    assert_eq!(
        direct["direct"],
        json!({
            "host_epoch": EPOCH,
            "frame_socket_path": "/fixture/gterm-frames.sock",
            "host_terminal_id": "host-terminal",
            "pane": null,
        })
    );
    assert_eq!(
        direct["host_capabilities"],
        json!(["terminal_theme", "other"])
    );

    let proxy = fixture.attach(&mut client, "proxy").await;
    assert_eq!(proxy["direct"], Value::Null);
    assert_eq!(proxy["host_capabilities"], json!(["terminal_theme"]));
}

#[tokio::test]
async fn an_incomplete_locator_is_refused_for_direct_delivery() {
    let mut incomplete = locator(EPOCH, 1);
    incomplete.host_terminal_id = None;
    let (effects, _) = Effects::new([Ok(incomplete)], 0);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let payload = json!({"frame_delivery": "direct"});
    fixture.send(&client, "terminal_attach", payload).await;
    let refused = client.next("terminal_attach_result").await;
    assert_eq!(refused["success"], false);
    assert_eq!(refused["code"], "locator_invalid");
    assert!(fixture.lease.registry().close_admission().await.is_empty());
}

#[tokio::test]
async fn create_and_kill_publish_numbered_events_and_kill_ends_the_relay() {
    let (effects, streams) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let mut fixture = Fixture::new(effects);
    let mut creator = Client::new(1);
    let size = json!({"rows": 24, "cols": 80});
    fixture.send(&creator, "terminal_create", size).await;
    let result = creator.next("terminal_create_result").await;
    assert_eq!(result["success"], true);
    let created = fixture.published.recv().await.expect("a created event");
    assert_eq!(created["type"], "terminal_event");
    assert_eq!(created["event"], "created");
    assert_eq!(created["terminal_id"], json!(TERMINAL));
    assert!(created["terminal"].is_object(), "{created}");
    assert!(created["timestamp"].is_string(), "{created}");

    let mut viewer = Client::new(2);
    let attached = fixture.attach(&mut viewer, "proxy").await;
    viewer.next("terminal_attach_history").await;
    fixture.send(&creator, "terminal_kill", json!({})).await;
    let result = creator.next("terminal_kill_result").await;
    assert_eq!(result["success"], true);
    let finalized = viewer.next("terminal_attachment_finalized").await;
    assert_eq!(finalized["attachment_id"], attached["attachment_id"]);
    assert_eq!(finalized["reason"], "terminal_killed");
    let killed = fixture.published.recv().await.expect("a killed event");
    assert_eq!(killed["event"], "killed");
    assert_eq!(killed.get("terminal"), None);

    let numbers = [&created, &finalized, &killed].map(|event| event["seq"].as_u64());
    assert_eq!(numbers, [Some(1), Some(2), Some(3)]);
    for event in [&finalized, &killed] {
        assert_eq!(event["daemon_epoch"], created["daemon_epoch"]);
    }
    assert!(streams[0].is_closed(), "kill drops the host stream");
    assert!(fixture.lease.registry().close_admission().await.is_empty());
}

/// The window is `HOST_BUDGET_SECONDS` in Python's `src/gobby/terminals/host_upgrade.py`.
#[tokio::test]
async fn a_relay_resumes_on_the_upgraded_host() {
    assert_eq!(HOST_UPGRADE_BUDGET, Duration::from_secs(15));
    let (effects, mut streams) = Effects::new(
        [
            Ok(locator(EPOCH, 1)),
            Err(AttachFailure::HostNotReady),
            Ok(locator(EPOCH, 2)),
        ],
        2,
    );
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let id = fixture.attach(&mut client, "proxy").await["attachment_id"].clone();
    let before = streams.pop_front().expect("the first stream");
    let after = streams.pop_front().expect("the second stream");

    for (stream, text) in [(before, "before"), (after.clone(), "after")] {
        client.next("terminal_attach_history").await;
        stream.send(output(text)).expect("the relay reads");
        let relayed = client.next("terminal_output").await;
        assert_eq!(relayed["data"], text);
        assert_eq!(relayed["attachment_id"], id);
        // Dropping the first stream's sender is the host going away.
    }
    assert!(!after.is_closed());
}

#[tokio::test]
async fn a_relay_ends_when_the_host_is_not_the_upgraded_one() {
    for (answer, window) in [
        (Ok(locator("another-epoch", 2)), HOST_UPGRADE_BUDGET),
        (Ok(locator(EPOCH, 1)), HOST_UPGRADE_BUDGET),
        (Err(AttachFailure::HostUnavailable), HOST_UPGRADE_BUDGET),
        (Err(AttachFailure::HostNotReady), Duration::from_millis(50)),
    ] {
        let (mut effects, streams) = Effects::new([Ok(locator(EPOCH, 1)), answer], 1);
        effects.window = window;
        let fixture = Fixture::new(effects);
        let mut client = Client::new(1);
        let id = fixture.attach(&mut client, "proxy").await["attachment_id"].clone();
        client.next("terminal_attach_history").await;
        drop(streams);
        let finalized = client.next("terminal_attachment_finalized").await;
        assert_eq!(finalized["attachment_id"], id);
        assert_eq!(finalized["reason"], "proxy_frame_eof");
        assert!(fixture.lease.registry().close_admission().await.is_empty());
    }
}

struct Observer(mpsc::UnboundedSender<(Uuid, Uuid, Value)>);

impl TerminalTurnObserver for Observer {
    fn output_frame(&self, terminal_id: Uuid, attachment_id: Uuid, frame: &WsFrame) {
        let WsFrame::Text(text) = frame else {
            panic!("the relay sends text frames");
        };
        let frame = serde_json::from_str(text).expect("frame JSON");
        let _ = self.0.send((terminal_id, attachment_id, frame));
    }
}

#[tokio::test]
async fn the_turn_observer_sees_the_relayed_output_in_order() {
    let (seen, mut observed) = mpsc::unbounded_channel();
    let observer: Arc<dyn TerminalTurnObserver> = Arc::new(Observer(seen));
    let mut extensions = Extensions::new();
    extensions.insert(observer);
    let (effects, streams) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let fixture = Fixture::with(effects, extensions);
    let mut client = Client::new(1);
    let attached = fixture.attach(&mut client, "proxy").await;
    let id = attached["attachment_id"].as_str().expect("attachment id");
    let id = Uuid::parse_str(id).expect("attachment UUID");
    client.next("terminal_attach_history").await;

    for text in ["first", "second"] {
        streams[0].send(output(text)).expect("the relay reads");
    }
    for text in ["first", "second"] {
        let sent = client.next("terminal_output").await;
        assert_eq!(sent["data"], text);
        assert_eq!(observed.recv().await, Some((TERMINAL, id, sent)));
    }
    assert!(observed.try_recv().is_err(), "history is not output");
}
