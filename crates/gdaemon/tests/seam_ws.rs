//! Family claim selection and the broker port for a single admitted connection.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::Router;
use futures_util::{Sink, poll, sink};
use gobby_core::admission::Caller;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FramePublisher;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsConnectionId, WsConversationIds, WsDisconnectPhase,
    WsFamilyPorts, WsFrame, WsHandlerError, WsLifecyclePort, WsSchedule, WsSendRefused, WsSender,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::websocket::broker::{
    Batch, BroadcastBroker, BroadcastBrokerPublisher, ConnectionId, MAX_QUEUED_BATCHES,
    Registration,
};
use gobby_daemon::websocket::registry::ClaimMatch;
use gobby_daemon::websocket::subscriptions::EntryMode;
use serde_json::{Value, json};
use tokio::sync::mpsc;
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
async fn targeted_close_acknowledges_retirement_write_when_queue_is_full() {
    let broker = BroadcastBroker::default();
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
    let receipts: Vec<_> = (0..MAX_QUEUED_BATCHES)
        .map(|_| sender.send(WsFrame::Text("queued".into())))
        .collect();
    let mut close = sender.close(1001, "retirement".into());
    assert_eq!(in_flight.await, Err(WsSendRefused));
    for receipt in receipts {
        assert_eq!(receipt.await, Err(WsSendRefused));
    }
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
