//! Family claim selection and the broker port for a single admitted connection.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::Router;
use futures_util::{Sink, poll, sink};
use gobby_core::admission::{AgentClaims, Caller};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FramePublisher;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsConnectionId, WsConversationIds, WsDisconnectPhase,
    WsDisconnectReason, WsFamilyPorts, WsFrame, WsHandlerError, WsLifecyclePort, WsSchedule,
    WsSendRefused, WsSender,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{
    Batch, BroadcastBroker, BroadcastBrokerPublisher, ConnectionId, Registration,
};
use gobby_daemon::websocket::registry::ClaimMatch;
use gobby_daemon::websocket::subscriptions::EntryMode;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

const MESSAGE_TYPE: &str = "synthetic_family_message";
const EVENT: &str = "terminal_output";

struct Family(&'static str, RouteBackend);

static FIRST: Family = Family("first_fixture", RouteBackend::Proxy);
static SECOND: Family = Family("second_fixture", RouteBackend::Native);
static RESERVED: Family = Family("reserved_fixture", RouteBackend::Native);

#[derive(Default)]
struct Port {
    retained: Mutex<Option<Arc<dyn WsSender>>>,
    reserved: bool,
    name: &'static str,
}

impl WsClaimPort for Port {
    fn claims(&self) -> &'static [WsClaim] {
        if self.reserved {
            return &[
                WsClaim {
                    message_type: "subscribe",
                    schedule: |_| WsSchedule::OnLoop,
                },
                WsClaim {
                    message_type: "unsubscribe",
                    schedule: |_| WsSchedule::OnLoop,
                },
                WsClaim {
                    message_type: "ping",
                    schedule: |_| WsSchedule::OnLoop,
                },
            ];
        }
        &[WsClaim {
            message_type: MESSAGE_TYPE,
            schedule: |_| WsSchedule::OnLoop,
        }]
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        _message_type: &'static str,
        _frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            *self.retained.lock().expect("record retained sender") =
                Some(Arc::clone(&connection.sender));
            Ok(())
        })
    }
}

impl WsLifecyclePort for Port {
    fn connected<'a>(
        &'a self,
        connection: &'a WsConnection,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            connection
                .sender
                .send(WsFrame::Text(self.name.to_owned()))
                .await
                .map_err(|_| WsHandlerError)
        })
    }
}

impl WsConversationIds for Port {
    fn conversation_ids(&self) -> Vec<String> {
        vec!["conversation-fixture".to_owned()]
    }
}

impl RouteFamily<FrontDoorState> for Family {
    fn name(&self) -> &'static str {
        self.0
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        self.1
    }

    fn websocket(&self, _state: &FrontDoorState) -> WsFamilyPorts {
        let port = Arc::new(Port {
            reserved: self.0 == RESERVED.0,
            name: self.0,
            ..Port::default()
        });
        WsFamilyPorts {
            claims: Some(port.clone()),
            lifecycle: Some(port.clone()),
            conversation_ids: Some(port),
        }
    }
}

fn route_state() -> FrontDoorState {
    FrontDoorState::new(
        ([127, 0, 0, 1], 1).into(),
        BackendState::Down,
        Arc::new(AuthState::new("synthetic".into(), None, Default::default()).expect("auth")),
    )
}

#[tokio::test]
async fn native_registry_uses_only_effective_native_backend() {
    let state = route_state();
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        let routes = BTreeMap::from([(FIRST.0.to_owned(), backend)]);
        let table = RouteTable::new(&[&FIRST], &routes, &state);
        let registry = table.websocket();
        assert!(matches!(
            registry.lookup(MESSAGE_TYPE),
            ClaimMatch::Unclaimed
        ));
        assert!(registry.lifecycle().is_empty());
        assert!(registry.conversation_ids().is_empty());
    }
    let routes = BTreeMap::from([(FIRST.0.to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&[&FIRST], &routes, &state);
    let registry = table.websocket();
    assert!(
        matches!(registry.lookup(MESSAGE_TYPE), ClaimMatch::Claimed(claim) if claim.family == FIRST.0)
    );
    assert_eq!(registry.lifecycle().len(), 1);
    assert_eq!(registry.conversation_ids(), ["conversation-fixture"]);

    let routes = BTreeMap::from([(SECOND.0.to_owned(), RouteBackend::Proxy)]);
    let table = RouteTable::new(&[&SECOND], &routes, &state);
    assert!(matches!(
        table.websocket().lookup(MESSAGE_TYPE),
        ClaimMatch::Unclaimed
    ));
    assert!(table.websocket().lifecycle().is_empty());
    assert!(table.websocket().conversation_ids().is_empty());
}

#[tokio::test]
async fn registry_refuses_conflicting_claims() {
    let state = route_state();
    let routes = BTreeMap::from([
        (FIRST.0.to_owned(), RouteBackend::Native),
        (SECOND.0.to_owned(), RouteBackend::Native),
    ]);
    let table = RouteTable::new(&[&FIRST, &SECOND], &routes, &state);
    assert!(matches!(
        table.websocket().lookup(MESSAGE_TYPE),
        ClaimMatch::Conflict
    ));
    assert!(table.websocket().conversation_ids().is_empty());
}

#[tokio::test]
async fn registry_refuses_claims_for_reserved_message_types() {
    let state = route_state();
    let table = RouteTable::new(&[&RESERVED], &BTreeMap::new(), &state);
    for message_type in ["subscribe", "unsubscribe", "ping"] {
        assert!(
            matches!(table.websocket().lookup(message_type), ClaimMatch::Conflict),
            "a family cannot register reserved message type {message_type}"
        );
    }
}

fn connected(
    broker: &BroadcastBroker,
    id: ConnectionId,
) -> (Registration, mpsc::UnboundedReceiver<Message>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let socket = sink::unfold(tx, |tx, message| async move {
        tx.send(message)?;
        Ok::<_, mpsc::error::SendError<Message>>(tx)
    });
    let registration = broker
        .register(id, EntryMode::Browser, false, socket, || {})
        .expect("register fixture connection");
    (registration, rx)
}

#[tokio::test]
async fn registry_preserves_registration_order_within_session_phase() {
    let state = route_state();
    let routes = BTreeMap::from([(FIRST.0.to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&[&SECOND, &FIRST], &routes, &state);
    let broker = BroadcastBroker::default();
    let id = ConnectionId::new(9);
    let (registration, mut frames) = connected(&broker, id);
    let connection = WsConnection {
        id: WsConnectionId::new(id.get()),
        caller: Caller::ApiKey {
            user_id: "user".into(),
            machine_id: "machine".into(),
            key_id: "key".into(),
        },
        sender: broker.sender(&registration),
    };
    let lifecycle = table.websocket().lifecycle();
    assert_eq!(lifecycle.len(), 2);
    for (port, family) in lifecycle.iter().zip([&SECOND, &FIRST]) {
        assert_eq!(port.disconnect_phase(), WsDisconnectPhase::Session);
        port.connected(&connection)
            .await
            .expect("connected hook marker");
        assert_eq!(frames.recv().await, Some(Message::text(family.0)));
    }
}

#[tokio::test]
async fn publisher_subscribes_only_the_active_connection() {
    let broker = BroadcastBroker::default();
    let publisher = BroadcastBrokerPublisher::new(broker.clone());
    let first = ConnectionId::new(10);
    let second = ConnectionId::new(11);
    let (registration, mut selected) = connected(&broker, first);
    let (other, mut unselected) = connected(&broker, second);
    let id = WsConnectionId::new(first.get());
    publisher
        .subscribe(id, vec![EVENT.to_owned()])
        .expect("active subscription");
    publisher
        .publish_frames(&json!({"type": EVENT}), vec![EVENT.to_owned()])
        .expect("publish event");
    let marker = "writer fence";
    broker.reply(
        &other,
        Batch::new(vec![marker.to_owned()]).expect("marker batch"),
    );
    assert_eq!(unselected.recv().await, Some(Message::text(marker)));
    assert_eq!(selected.recv().await, Some(Message::text(EVENT)));
    broker.disconnect(&registration);
    assert!(publisher.subscribe(id, vec![EVENT.to_owned()]).is_err());
}

#[tokio::test]
async fn retained_sender_targets_one_connection_and_refuses_after_close() {
    let broker = BroadcastBroker::default();
    let id = ConnectionId::new(20);
    let (registration, mut selected) = connected(&broker, id);
    let (other, mut wildcard) = connected(&broker, ConnectionId::new(21));
    broker.add_subscriptions(other.id(), vec!["*".to_owned()]);
    let port = Port::default();
    let connection = WsConnection {
        id: WsConnectionId::new(id.get()),
        caller: Caller::ApiKey {
            user_id: "user".into(),
            machine_id: "machine".into(),
            key_id: "key".into(),
        },
        sender: broker.sender(&registration),
    };
    port.handle(&connection, MESSAGE_TYPE, json!({}))
        .await
        .expect("retain sender");
    let sender = port
        .retained
        .lock()
        .expect("retained slot")
        .take()
        .expect("retained sender");
    drop(connection);

    // Calling send queues immediately, including if the caller never polls its receipt.
    drop(sender.send(WsFrame::Text("early".into())));
    sender
        .send(WsFrame::Binary(vec![1, 2]))
        .await
        .expect("write binary");
    broker
        .sender(&other)
        .send(WsFrame::Text("writer fence".into()))
        .await
        .expect("fence");
    assert_eq!(wildcard.recv().await, Some(Message::text("writer fence")));
    assert_eq!(selected.recv().await, Some(Message::text("early")));
    assert_eq!(selected.recv().await, Some(Message::binary(vec![1, 2])));

    sender
        .close(1001, "fixture shut down".into())
        .await
        .expect("close frame written");
    let Some(Message::Close(Some(close))) = selected.recv().await else {
        panic!("expected a close frame");
    };
    assert_eq!(u16::from(close.code), 1001);
    assert_eq!(close.reason.as_str(), "fixture shut down");
    let (_replacement, _frames) = connected(&broker, id);
    assert_eq!(
        sender.send(WsFrame::Text("stale".into())).await,
        Err(WsSendRefused)
    );
    assert_eq!(sender.close(1001, "stale".into()).await, Err(WsSendRefused));
}

struct GatedWriter {
    attempts: mpsc::UnboundedReceiver<Message>,
    permits: mpsc::UnboundedSender<()>,
    registration: Registration,
}

struct GatedSink {
    attempts: mpsc::UnboundedSender<Message>,
    permits: mpsc::UnboundedReceiver<()>,
    pending: bool,
}

impl Sink<Message> for GatedSink {
    type Error = ();

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), ()> {
        let sink = self.get_mut();
        sink.pending = true;
        sink.attempts.send(message).map_err(|_| ())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        let sink = self.get_mut();
        if sink.pending {
            match sink.permits.poll_recv(cx) {
                Poll::Ready(Some(())) => sink.pending = false,
                Poll::Ready(None) => return Poll::Ready(Err(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        self.poll_flush(cx)
    }
}

fn gated_writer(broker: &BroadcastBroker, id: ConnectionId) -> GatedWriter {
    let (tx, attempts) = mpsc::unbounded_channel();
    let (permits, permit_rx) = mpsc::unbounded_channel();
    let socket = GatedSink {
        attempts: tx,
        permits: permit_rx,
        pending: false,
    };
    let registration = broker
        .register(id, EntryMode::Browser, false, socket, || {})
        .expect("register gated connection");
    GatedWriter {
        attempts,
        permits,
        registration,
    }
}

#[tokio::test(start_paused = true)]
async fn targeted_send_ack_waits_for_socket_write() {
    let broker = BroadcastBroker::default();
    let mut writer = gated_writer(&broker, ConnectionId::new(30));
    let sender = broker.sender(&writer.registration);
    let mut receipt = sender.send(WsFrame::Text("first".into()));
    assert!(poll!(&mut receipt).is_pending(), "enqueue is not delivery");
    assert_eq!(writer.attempts.recv().await, Some(Message::text("first")));
    assert!(
        poll!(&mut receipt).is_pending(),
        "a pending sink has not delivered"
    );
    writer.permits.send(()).expect("finish write");
    assert_eq!(receipt.await, Ok(()));

    let receipt = sender.send(WsFrame::Text("fails".into()));
    assert_eq!(writer.attempts.recv().await, Some(Message::text("fails")));
    drop(writer.permits);
    assert_eq!(receipt.await, Err(WsSendRefused));

    let mut writer = gated_writer(&broker, ConnectionId::new(31));
    let sender = broker.sender(&writer.registration);
    let pending = sender.send(WsFrame::Text("in-flight".into()));
    assert_eq!(
        writer.attempts.recv().await,
        Some(Message::text("in-flight"))
    );
    let queued = sender.send(WsFrame::Text("queued".into()));
    broker.disconnect(&writer.registration);
    assert_eq!(pending.await, Err(WsSendRefused));
    assert_eq!(queued.await, Err(WsSendRefused));
}

#[tokio::test(start_paused = true)]
async fn broadcast_burst_drains_in_order_after_socket_backpressure() {
    let broker = BroadcastBroker::default();
    let id = ConnectionId::new(32);
    let mut writer = gated_writer(&broker, id);
    broker.add_subscriptions(id, vec![EVENT.to_owned()]);
    let filter = json!({"type": EVENT});
    let publish = |frame: String| {
        broker.publish(&filter, &Batch::new(vec![frame]).expect("small batch"));
    };

    publish("in-flight".to_owned());
    assert_eq!(
        writer.attempts.recv().await,
        Some(Message::text("in-flight"))
    );
    let queued: Vec<_> = (0..24).map(|index| format!("queued-{index}")).collect();
    for frame in &queued {
        publish(frame.clone());
    }
    assert_eq!(
        broker.connection_count(),
        1,
        "small burst keeps socket registered"
    );

    for frame in queued {
        writer.permits.send(()).expect("finish previous write");
        assert_eq!(writer.attempts.recv().await, Some(Message::text(frame)));
    }
    writer.permits.send(()).expect("finish final write");
    let fence = broker.sender(&writer.registration);
    let receipt = fence.send(WsFrame::Text("fence".into()));
    assert_eq!(writer.attempts.recv().await, Some(Message::text("fence")));
    writer.permits.send(()).expect("finish fence write");
    assert_eq!(receipt.await, Ok(()));
}

#[tokio::test(start_paused = true)]
async fn targeted_close_acknowledges_retirement_write_when_queue_is_full() {
    let broker = BroadcastBroker::default();
    broker.configure_queue(&queue_config(1));
    let mut writer = gated_writer(&broker, ConnectionId::new(32));
    let sender = broker.sender(&writer.registration);
    let mut in_flight = sender.send(WsFrame::Text("in-flight".into()));
    assert!(
        poll!(&mut in_flight).is_pending(),
        "live write must be queued"
    );
    assert_eq!(
        writer.attempts.recv().await,
        Some(Message::text("in-flight"))
    );
    let queued = sender.send(WsFrame::Text("queued".into()));
    let mut close = sender.close(1001, "retirement".into());
    assert_eq!(in_flight.await, Err(WsSendRefused));
    assert_eq!(queued.await, Err(WsSendRefused));
    let Some(Message::Close(Some(frame))) = writer.attempts.recv().await else {
        panic!("expected retirement close");
    };
    assert_eq!(frame.reason.as_str(), "retirement");
    assert!(
        poll!(&mut close).is_pending(),
        "close has not finished writing"
    );
    writer.permits.send(()).expect("finish close write");
    assert_eq!(close.await, Ok(()));
    assert_eq!(
        sender.close(1001, "retired".into()).await,
        Err(WsSendRefused)
    );
}

use super::native_ws_transport::{Leg, Public, SeamBridge, queue_config, within};

const BRIDGED_WELCOME: &str = r#"{"type":"welcome"}"#;
const CONNECTED_REPLY: &str = r#"{"type":"fixture_connected"}"#;
const FIXTURE_USER: &str = "seam-fixture-user";
const FIXTURE_PROJECT: &str = "seam-fixture-project";
const FIXTURE_SESSION: &str = "seam-fixture-session";
const FIXTURE_MACHINE: &str = "seam-fixture-machine";
const FIXTURE_KEY: &str = "seam-fixture-key";
const TERMINAL_ATTACH: &str = "terminal_attach";

pub(super) fn confined_refusal_frame() -> String {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/seam_ws/frame_confined_type.json"
    ))
    .expect("valid Python recording");
    recording["response"][0]
        .as_str()
        .expect("recorded refusal frame")
        .to_owned()
}

fn fixture_key() -> String {
    api_key_format::encode(&[31; 32])
}

fn fixture_caller() -> Caller {
    Caller::ApiKey {
        user_id: FIXTURE_USER.into(),
        machine_id: FIXTURE_MACHINE.into(),
        key_id: FIXTURE_KEY.into(),
    }
}

struct FixtureKeys(String);

impl KeyResolver for FixtureKeys {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        let identity = (self.0 == hash).then(|| KeyIdentity {
            user_id: FIXTURE_USER.into(),
            machine_id: FIXTURE_MACHINE.into(),
            key_id: FIXTURE_KEY.into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

struct LiveFixture;

impl CapabilityLiveness for LiveFixture {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(claims.session_id == FIXTURE_SESSION) })
    }
}

#[derive(Debug, PartialEq)]
enum BridgeEvent {
    Connected(Caller),
    Handled(Caller, &'static str, Value),
    Disconnected(WsDisconnectReason),
}

struct BridgeProbe {
    events: mpsc::UnboundedSender<BridgeEvent>,
    gate: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    announce_lifecycle: bool,
}

impl WsClaimPort for BridgeProbe {
    fn claims(&self) -> &'static [WsClaim] {
        &[
            WsClaim {
                message_type: MESSAGE_TYPE,
                schedule: |_| WsSchedule::OnLoop,
            },
            WsClaim {
                message_type: TERMINAL_ATTACH,
                schedule: |frame| WsSchedule::OffLoop {
                    chain_key: frame["terminal_id"].as_str().unwrap_or_default().into(),
                },
            },
        ]
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        kind: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            let reply = json!({"type": "fixture_handled", "tag": frame["tag"]}).to_string();
            let held = frame["hold"] == true;
            let _ = self
                .events
                .send(BridgeEvent::Handled(connection.caller.clone(), kind, frame));
            if held {
                let gate = self.gate.lock().await.take().expect("a held fixture claim");
                gate.await.expect("release held fixture claim");
            }
            connection
                .sender
                .send(WsFrame::Text(reply))
                .await
                .map_err(|_| WsHandlerError)
        })
    }
}

impl WsLifecyclePort for BridgeProbe {
    fn connected<'a>(
        &'a self,
        connection: &'a WsConnection,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if self.announce_lifecycle {
                let _ = self
                    .events
                    .send(BridgeEvent::Connected(connection.caller.clone()));
                connection
                    .sender
                    .send(WsFrame::Text(CONNECTED_REPLY.into()))
                    .await
                    .map_err(|_| WsHandlerError)?;
            }
            Ok(())
        })
    }

    fn disconnected<'a>(
        &'a self,
        _: &'a WsConnection,
        reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if self.announce_lifecycle {
                let _ = self.events.send(BridgeEvent::Disconnected(reason));
            }
            Ok(())
        })
    }
}

struct BridgeFamily(Mutex<Option<Arc<BridgeProbe>>>);

impl RouteFamily<FrontDoorState> for BridgeFamily {
    fn name(&self) -> &'static str {
        "seam_bridge_fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn websocket(&self, _: &FrontDoorState) -> WsFamilyPorts {
        let port = self
            .0
            .lock()
            .unwrap()
            .take()
            .expect("one fixture route table");
        WsFamilyPorts {
            claims: Some(port.clone()),
            lifecycle: Some(port),
            conversation_ids: None,
        }
    }
}

struct BridgeFixture {
    bridge: SeamBridge,
    events: mpsc::UnboundedReceiver<BridgeEvent>,
    release: oneshot::Sender<()>,
    cookie: String,
}

impl BridgeFixture {
    async fn start(backend: RouteBackend, announce_lifecycle: bool) -> Self {
        let (send, events) = mpsc::unbounded_channel();
        let (release, gate) = oneshot::channel();
        let family: &'static BridgeFamily = Box::leak(Box::new(BridgeFamily(Mutex::new(Some(
            Arc::new(BridgeProbe {
                events: send,
                gate: tokio::sync::Mutex::new(Some(gate)),
                announce_lifecycle,
            }),
        )))));
        let registry = Arc::new(BrowserTestingRegistry::new());
        let token = registry.mint(
            FIXTURE_USER,
            &AgentClaims {
                kind: "agent_run".into(),
                session_id: FIXTURE_SESSION.into(),
                project_id: FIXTURE_PROJECT.into(),
                machine_id: FIXTURE_MACHINE.into(),
                agent_run_id: Some("seam-fixture-run".into()),
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            },
        );
        let bridge = SeamBridge::start(|native, backend_address| {
            let resolver = Arc::new(FixtureKeys(api_key_format::hash(&fixture_key())));
            let auth = Arc::new(
                AuthState::new(
                    "seam-fixture-bootstrap".into(),
                    Some(resolver),
                    Default::default(),
                )
                .unwrap(),
            );
            let mut state = FrontDoorState::new(backend_address, BackendState::Down, auth)
                .with_browser_testing(BrowserTestingOwner::Native, registry, Arc::new(LiveFixture));
            state.native_ws = native;
            let mut families = FAMILIES.to_vec();
            families.push(family);
            // The fixture supplies the terminal_attach claimant for these bridge tests.
            let routes = BTreeMap::from([
                (family.name().to_owned(), backend),
                ("terminal_ws".to_owned(), RouteBackend::Proxy),
            ]);
            let table = RouteTable::new(&families, &routes, &state);
            FrontDoor::new(state, table)
        })
        .await;
        Self {
            bridge,
            events,
            release,
            cookie: format!("gobby_session={token}"),
        }
    }

    async fn keyed(&mut self, confined: bool) -> (Public, Leg) {
        let auth = format!("Bearer {}", fixture_key());
        self.open(&[("authorization", &auth)], confined).await
    }

    async fn keyed_before_welcome(&mut self) -> (Public, Leg) {
        let auth = format!("Bearer {}", fixture_key());
        self.bridge
            .open(&[("authorization", &auth)], false, None)
            .await
    }

    async fn confined(&mut self) -> (Public, Leg) {
        let cookie = self.cookie.clone();
        self.open(&[("cookie", &cookie)], true).await
    }

    async fn open(&mut self, headers: &[(&str, &str)], confined: bool) -> (Public, Leg) {
        let (mut public, leg) = self
            .bridge
            .open(headers, confined, Some(BRIDGED_WELCOME))
            .await;
        assert_eq!(
            public.text("first application frame").await,
            BRIDGED_WELCOME
        );
        (public, leg)
    }
}

async fn assert_fixture_reply(public: &mut Public, context: &str, tag: &str) {
    let actual: Value =
        serde_json::from_str(&public.text(context).await).expect("fixture reply is JSON");
    assert_eq!(
        actual,
        json!({"type": "fixture_handled", "tag": tag}),
        "{context}"
    );
}

#[tokio::test]
async fn bridged_claims_follow_backend_and_verified_caller() {
    let frame = json!({"type": MESSAGE_TYPE, "user_id": "forged", "tag": "key"});
    let wire = Message::text(frame.to_string());
    for backend in [
        RouteBackend::Proxy,
        RouteBackend::Compare,
        RouteBackend::Native,
    ] {
        let mut fixture = BridgeFixture::start(backend, false).await;
        let (mut public, mut leg) = fixture.keyed(false).await;
        public.send(wire.clone()).await;
        if backend != RouteBackend::Native {
            assert_eq!(leg.next("proxy/compare frame").await, wire);
            assert!(fixture.events.try_recv().is_err());
            continue;
        }
        let event = tokio::select! {
            event = within("verified native callback", fixture.events.recv()) => event,
            _ = leg.next("unexpected native claim relay") => panic!("native claim reached the Python leg"),
        };
        assert_eq!(
            event,
            Some(BridgeEvent::Handled(
                fixture_caller(),
                MESSAGE_TYPE,
                frame.clone()
            ))
        );
        assert_fixture_reply(&mut public, "native handler reply", "key").await;
    }
}

async fn assert_untrusted_bridge_blocks_claim(
    events: &mut mpsc::UnboundedReceiver<BridgeEvent>,
    mut public: Public,
    mut leg: Leg,
) -> String {
    let claimed = json!({"type": MESSAGE_TYPE, "tag": "untrusted"});
    public.send(Message::text(claimed.to_string())).await;
    let refusal = tokio::select! {
        reply = public.text("untrusted claim refusal") => reply,
        _ = leg.next("unexpected untrusted claim relay") => panic!("registered claim reached the Python leg without trusted scope"),
    };
    let unclaimed = Message::text(r#"{"type":"heartbeat","tag":"unclaimed"}"#);
    public.send(unclaimed.clone()).await;
    assert_eq!(
        leg.next("unclaimed frame reaches the Python leg").await,
        unclaimed
    );
    assert!(events.try_recv().is_err());
    refusal
}

#[tokio::test]
async fn confined_controls_and_claims_emit_identical_python_frame() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    let (mut public, mut leg) = fixture.confined().await;
    for frame in [
        json!({"type":"subscribe","events":["*"]}),
        json!({"type":"unsubscribe","events":["*"]}),
        json!({"type": MESSAGE_TYPE}),
        json!({"type": TERMINAL_ATTACH, "terminal_id":"A", "nested":[{"selector":{"sessionId":"other-session"}}]}),
    ] {
        public.send(Message::text(frame.to_string())).await;
        let reply = tokio::select! {
            reply = public.text("confined request refusal") => reply,
            _ = leg.next("unexpected confined request relay") => panic!("refused frame reached the Python leg: {frame}"),
        };
        assert_eq!(reply, confined_refusal_frame(), "{frame}");
    }
    let marker = Message::text(r#"{"type":"heartbeat","tag":"marker"}"#);
    public.send(marker.clone()).await;
    assert_eq!(leg.next("next allowed bridge frame").await, marker);
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn confined_bridge_refuses_unclassifiable_frames() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    let cookie = fixture.cookie.clone();
    for private_confined in [true, false] {
        let (mut public, mut leg) = fixture.open(&[("cookie", &cookie)], private_confined).await;
        for frame in [
            Message::binary(b"fixture".as_slice()),
            Message::binary([0xff].as_slice()),
            Message::text("fixture"),
        ] {
            public.send(frame).await;
            let reply = tokio::select! {
                reply = public.text("unclassifiable frame refusal") => reply,
                _ = leg.next("unexpected relay") => panic!("unclassifiable frame reached the private connection"),
            };
            assert_eq!(reply, confined_refusal_frame());
        }
        let marker = Message::text(r#"{"type":"heartbeat","tag":"after refusal"}"#);
        public.send(marker.clone()).await;
        assert_eq!(leg.next("allowed frame after refusal").await, marker);
    }
}

#[tokio::test]
async fn off_loop_refusal_waits_behind_its_key() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    let (mut public, mut leg) = fixture.confined().await;
    let held = json!({"type": TERMINAL_ATTACH, "terminal_id":"A", "hold":true, "tag":"held"});
    let rejected =
        json!({"type": TERMINAL_ATTACH, "terminal_id":"A", "nested":{"sessionId":"other-session"}});
    let other = json!({"type": TERMINAL_ATTACH, "terminal_id":"B", "tag":"other"});
    public.send(Message::text(held.to_string())).await;
    let event = tokio::select! {
        event = within("first native callback", fixture.events.recv()) => event,
        _ = leg.next("unexpected scheduled claim relay") => panic!("scheduled claim reached the Python leg"),
    };
    assert!(
        matches!(event, Some(BridgeEvent::Handled(Caller::BrowserConfined(_), TERMINAL_ATTACH, ref frame)) if frame == &held)
    );
    public.send(Message::text(rejected.to_string())).await;
    public.send(Message::text(other.to_string())).await;
    assert_fixture_reply(&mut public, "different-key reply first", "other").await;
    fixture.release.send(()).expect("release first key");
    assert_fixture_reply(&mut public, "first-key allowed reply", "held").await;
    assert_eq!(
        public.text("first-key queued refusal").await,
        confined_refusal_frame()
    );
    assert!(
        matches!(fixture.events.try_recv(), Ok(BridgeEvent::Handled(Caller::BrowserConfined(_), TERMINAL_ATTACH, ref frame)) if frame == &other)
    );
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_binary_claim_and_unclaimed_opcode() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    let (mut public, mut leg) = fixture.keyed(false).await;
    let frame = json!({"type":MESSAGE_TYPE,"tag":"binary"});
    public
        .send(Message::binary(frame.to_string().into_bytes()))
        .await;
    let event = tokio::select! {
        event = within("binary JSON reaches the native claim", fixture.events.recv()) => event,
        _ = leg.next("unexpected binary claim relay") => panic!("binary claim reached the Python leg"),
    };
    assert_eq!(
        event,
        Some(BridgeEvent::Handled(fixture_caller(), MESSAGE_TYPE, frame))
    );
    let encode = |text: &str| {
        text.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let frame = json!({"type":MESSAGE_TYPE,"tag":"wide binary"});
    public
        .send(Message::binary(encode(&frame.to_string())))
        .await;
    let event = tokio::select! {
        event = within("UTF-16 JSON reaches the native claim", fixture.events.recv()) => event,
        _ = leg.next("unexpected UTF-16 claim relay") => panic!("UTF-16 claim reached the Python leg"),
    };
    assert_eq!(
        event,
        Some(BridgeEvent::Handled(fixture_caller(), MESSAGE_TYPE, frame))
    );
    let unknown = Message::binary(encode(r#"{ "type": "unclaimed_fixture" }"#));
    public.send(unknown.clone()).await;
    assert_eq!(leg.next("unclaimed binary relay").await, unknown);
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_binary_subscription_controls_get_broker_replies() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    let (mut public, mut leg) = fixture.keyed(false).await;
    let cases = [
        ("subscribe", "subscribe_success", json!(["fixture_event"])),
        ("unsubscribe", "unsubscribe_success", json!([])),
    ];
    for (kind, reply_type, reply_events) in cases {
        let request = json!({"type": kind, "events": ["fixture_event"]});
        public
            .send(Message::binary(request.to_string().into_bytes()))
            .await;
        let reply = tokio::select! {
            reply = public.text("binary subscription reply") => reply,
            _ = leg.next("unexpected subscription relay") => panic!("subscription control reached the private connection"),
        };
        let reply: Value = serde_json::from_str(&reply).expect("subscription reply JSON");
        assert_eq!(reply, json!({"type": reply_type, "events": reply_events}));
    }
}

#[tokio::test]
async fn bridged_broadcast_starts_after_welcome() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    let (mut public, mut leg) = fixture.keyed_before_welcome().await;
    let early = json!({"type": "fixture_event", "event": "before welcome"});
    fixture.bridge.publish(&early).await;
    leg.send(Message::text(BRIDGED_WELCOME)).await;
    assert_eq!(
        public.text("first application frame").await,
        BRIDGED_WELCOME
    );

    let later = json!({"type": "fixture_event", "event": "after welcome"});
    fixture.bridge.publish(&later).await;
    let observed: Value =
        serde_json::from_str(&public.text("eligible broadcast").await).expect("event JSON");
    assert_eq!(observed, later);
}

#[tokio::test]
async fn bridged_lifecycle_follows_welcome_and_cleans_up_once() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    let (mut public, leg) = fixture.keyed(false).await;
    assert_eq!(
        public.text("connect reply follows welcome").await,
        CONNECTED_REPLY
    );
    assert_eq!(
        fixture.events.try_recv(),
        Ok(BridgeEvent::Connected(fixture_caller()))
    );
    public.send(Message::Close(None)).await;
    drop(leg);
    assert_eq!(
        within("one disconnect callback", fixture.events.recv()).await,
        Some(BridgeEvent::Disconnected(WsDisconnectReason::SocketClose))
    );
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_registered_claim_fails_closed_on_contradictory_scope() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    let (public, leg) = fixture.keyed(true).await;
    assert_eq!(
        assert_untrusted_bridge_blocks_claim(&mut fixture.events, public, leg).await,
        confined_refusal_frame()
    );
}

/// The broker holds a socket confined when either the front door or Python confines its
/// caller, so a principal disagreement never widens subscription authority. Every Cookie
/// header reaches Python as one, so both read the same last `gobby_session`.
#[tokio::test]
async fn bridged_subscription_authority_never_exceeds_either_principal() {
    let subscribe = Message::text(json!({"type": "subscribe", "events": ["*"]}).to_string());
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;

    let (mut public, _leg) = fixture.keyed(false).await;
    public.send(subscribe.clone()).await;
    let ack: Value = serde_json::from_str(&public.text("agreed unconfined subscribe").await)
        .expect("subscribe reply is JSON");
    assert_eq!(ack["type"], "subscribe_success", "{ack}");

    let (mut public, _leg) = fixture.confined().await;
    public.send(subscribe.clone()).await;
    assert_eq!(
        public.text("agreed confined subscribe").await,
        confined_refusal_frame()
    );

    let (mut public, _leg) = fixture.keyed(true).await;
    public.send(subscribe.clone()).await;
    assert_eq!(
        public.text("Python-only confined subscribe").await,
        confined_refusal_frame()
    );

    // The front door reads the last `gobby_session`, the class B cookie.
    let cookie = fixture.cookie.clone();
    let (mut public, leg) = fixture
        .open(
            &[("cookie", "gobby_session=stale"), ("cookie", &cookie)],
            false,
        )
        .await;
    public.send(subscribe).await;
    assert_eq!(
        public.text("front-door-only confined subscribe").await,
        confined_refusal_frame()
    );
    assert_eq!(
        leg.single("cookie"),
        format!("gobby_session=stale; {cookie}")
    );
}

#[tokio::test]
async fn bridged_registered_claim_fails_closed_without_typed_identity() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, false).await;
    // A session selector beside the key withholds the caller.
    let auth = format!("Bearer {}", fixture_key());
    let headers = [
        ("authorization", auth.as_str()),
        ("x-gobby-session-id", FIXTURE_SESSION),
    ];
    let (public, leg) = fixture.open(&headers, false).await;
    assert_eq!(
        assert_untrusted_bridge_blocks_claim(&mut fixture.events, public, leg).await,
        confined_refusal_frame()
    );
}

#[tokio::test]
async fn bridged_public_close_after_early_frame_closes_silent_leg() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    let (mut public, mut leg) = fixture.keyed_before_welcome().await;
    public
        .send(Message::text(r#"{"type":"fixture_early"}"#))
        .await;
    public.send(Message::Close(None)).await;
    assert!(
        leg.next("private leg closes before welcome")
            .await
            .is_close()
    );
    assert_eq!(
        within("one public-close callback", fixture.events.recv()).await,
        Some(BridgeEvent::Disconnected(WsDisconnectReason::SocketClose))
    );
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_public_eof_after_early_frame_closes_silent_leg() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    let (mut public, mut leg) = fixture.keyed_before_welcome().await;
    public.send(Message::binary(b"fixture".as_slice())).await;
    drop(public);
    assert!(leg.next("private leg closes on EOF").await.is_close());
    assert_eq!(
        within("one public-EOF callback", fixture.events.recv()).await,
        Some(BridgeEvent::Disconnected(WsDisconnectReason::SocketClose))
    );
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_early_frames_relay_in_order_after_welcome() {
    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    let (mut public, mut leg) = fixture.keyed_before_welcome().await;
    let mut early = vec![Message::text(r#"{ "type": "fixture_early" }"#)];
    early.extend((0..24).map(|index| Message::binary(vec![index])));
    for frame in &early {
        public.send(frame.clone()).await;
    }
    let fence = b"early frame fence".as_slice();
    public.send(Message::Ping(fence.into())).await;
    assert_eq!(
        public.next_frame("pong after the early burst").await,
        Message::Pong(fence.into())
    );
    leg.send(Message::text(BRIDGED_WELCOME)).await;
    assert_eq!(public.text("welcome before connect").await, BRIDGED_WELCOME);
    assert_eq!(public.text("connect reply").await, CONNECTED_REPLY);
    for frame in early {
        assert_eq!(leg.next("ordered early frame").await, frame);
    }
}

#[tokio::test]
async fn bridged_greeting_backlog_uses_configured_byte_budget() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    fixture.bridge.configure_queue(&queue_config(1));
    let (mut public, mut leg) = fixture.keyed_before_welcome().await;
    public.send(Message::binary(b"fixture".as_slice())).await;
    let fence = b"first frame queued".as_slice();
    public.send(Message::Ping(fence.into())).await;
    assert_eq!(
        public.next_frame("first frame fits").await,
        Message::Pong(fence.into())
    );
    public.send(Message::binary(Vec::new())).await;
    let overflow = Message::Close(Some(CloseFrame {
        code: CloseCode::Error,
        reason: "Broadcast queue overflow".into(),
    }));
    assert_eq!(public.next("public queue overflow").await, overflow);
    assert_eq!(leg.next("private queue overflow").await, overflow);
    assert_eq!(
        within("one overflow callback", fixture.events.recv()).await,
        Some(BridgeEvent::Disconnected(WsDisconnectReason::SocketClose))
    );
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_leg_close_before_welcome_disconnects_without_connecting() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    let (mut public, mut leg) = fixture.keyed_before_welcome().await;
    let early_close = Message::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "before welcome".into(),
    }));
    leg.send(early_close.clone()).await;
    assert_eq!(public.next("close before welcome").await, early_close);
    assert_eq!(
        within("one pre-welcome disconnect", fixture.events.recv()).await,
        Some(BridgeEvent::Disconnected(WsDisconnectReason::SocketClose))
    );
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_failed_public_welcome_write_closes_leg_and_disconnects() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    let (public, mut leg) = fixture.keyed_before_welcome().await;
    public.reset();
    leg.send(Message::text(BRIDGED_WELCOME)).await;
    assert_eq!(
        leg.next("failed welcome closes leg").await,
        Message::Close(Some(CloseFrame {
            code: CloseCode::Error,
            reason: "".into()
        }))
    );
    assert_eq!(
        within("one failed-welcome disconnect", fixture.events.recv()).await,
        Some(BridgeEvent::Disconnected(WsDisconnectReason::SocketClose))
    );
    assert!(fixture.events.try_recv().is_err());
}

#[tokio::test]
async fn bridged_shutdown_closes_both_sides_before_and_after_welcome() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

    let mut fixture = BridgeFixture::start(RouteBackend::Native, true).await;
    let (mut connected_public, mut connected_leg) = fixture.keyed(false).await;
    assert_eq!(
        connected_public.text("connect callback reply").await,
        CONNECTED_REPLY
    );
    assert_eq!(
        fixture.events.try_recv(),
        Ok(BridgeEvent::Connected(fixture_caller()))
    );
    let (mut pending_public, mut pending_leg) = fixture.keyed_before_welcome().await;

    fixture.bridge.shutdown(2).await;
    let expected = Message::Close(Some(CloseFrame {
        code: CloseCode::Away,
        reason: "Server shutting down".into(),
    }));
    assert_eq!(
        connected_public.next("connected public shutdown").await,
        expected
    );
    assert_eq!(connected_leg.next("connected leg shutdown").await, expected);
    assert_eq!(
        pending_public.next("pre-welcome public shutdown").await,
        expected
    );
    assert_eq!(pending_leg.next("pre-welcome leg shutdown").await, expected);
    for _ in 0..2 {
        assert_eq!(
            fixture.events.try_recv(),
            Ok(BridgeEvent::Disconnected(
                WsDisconnectReason::DaemonShutdown
            ))
        );
    }
    assert!(fixture.events.try_recv().is_err());
}

#[path = "seam_ws/chat_runtime.rs"]
mod chat_runtime;
#[path = "seam_ws/connection_lifetime.rs"]
mod connection_lifetime;
#[path = "seam_ws/public_entry.rs"]
mod public_entry;
