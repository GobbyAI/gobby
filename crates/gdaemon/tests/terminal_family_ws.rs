//! Terminal-family claim selection, scheduling, and refusal over the public socket.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::websocket::{WsDisconnectPhase, WsSchedule};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::registry::ClaimMatch;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::native_ws_transport::SeamBridge;

const TERMINAL_FAMILY: &str = "terminal_ws";

const OFF_LOOP_CLAIMS: &[&str] = &[
    "terminal_attach",
    "terminal_input",
    "terminal_paste",
    "terminal_detach",
    "terminal_focus",
    "terminal_release_control",
    "terminal_take_control",
];
const DURABLE_CLAIMS: &[&str] = &["terminal_create", "terminal_kill"];

fn routes(backend: RouteBackend) -> RouteTable {
    let state = FrontDoorState::new(
        ([127, 0, 0, 1], 1).into(),
        BackendState::Down,
        Arc::new(
            AuthState::new("synthetic".into(), None, Default::default()).expect("fixture auth"),
        ),
    );
    RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(TERMINAL_FAMILY.to_owned(), backend)]),
        &state,
    )
}

fn schedule(table: &RouteTable, message_type: &str, payload: &Value) -> WsSchedule {
    match table.websocket().lookup(message_type) {
        ClaimMatch::Claimed(registered) => {
            assert_eq!(registered.family, TERMINAL_FAMILY);
            (registered.claim.schedule)(payload)
        }
        ClaimMatch::Unclaimed => panic!("expected native terminal claim for {message_type}"),
        ClaimMatch::Conflict => panic!("conflicting native terminal claim for {message_type}"),
    }
}

#[tokio::test]
async fn terminal_native_claims_have_exact_ownership_and_proxy_stays_dormant() {
    let native = routes(RouteBackend::Native);
    let proxy = routes(RouteBackend::Proxy);
    let compare = routes(RouteBackend::Compare);
    for &message_type in OFF_LOOP_CLAIMS.iter().chain(DURABLE_CLAIMS) {
        for inactive in [&proxy, &compare] {
            assert!(matches!(
                inactive.websocket().lookup(message_type),
                ClaimMatch::Unclaimed
            ));
        }
        assert!(
            matches!(
                native.websocket().lookup(message_type),
                ClaimMatch::Claimed(registered) if registered.family == TERMINAL_FAMILY
            ),
            "expected native terminal claim for {message_type}"
        );
    }
    for unclaimed in [
        "terminal_synthetic_unknown",
        "Terminal_attach",
        "terminal_attach_extra",
    ] {
        assert!(matches!(
            native.websocket().lookup(unclaimed),
            ClaimMatch::Unclaimed
        ));
    }
}

#[tokio::test]
async fn terminal_claim_scheduling_preserves_python_classes_and_chain_keys() {
    let native = routes(RouteBackend::Native);
    for &message_type in OFF_LOOP_CLAIMS {
        let payload = json!({
            "type": message_type,
            "terminal_id": "terminal-a",
            "attachment_id": "attachment-b",
        });
        assert!(matches!(
            schedule(&native, message_type, &payload),
            WsSchedule::OffLoop { chain_key } if chain_key == "terminal-a"
        ));
    }
    for &message_type in DURABLE_CLAIMS {
        let payload = json!({"type": message_type, "terminal_id": "terminal-a"});
        assert!(matches!(
            schedule(&native, message_type, &payload),
            WsSchedule::Durable { chain_key } if chain_key == "terminal-a"
        ));
    }
    let attachment_fallback =
        json!({"type": "terminal_detach", "terminal_id": "", "attachment_id": "attachment-b"});
    assert!(matches!(
        schedule(&native, "terminal_detach", &attachment_fallback),
        WsSchedule::OffLoop { chain_key } if chain_key == "attachment-b"
    ));
    let type_fallback = json!({"type": "terminal_attach", "terminal_id": []});
    assert!(matches!(
        schedule(&native, "terminal_attach", &type_fallback),
        WsSchedule::OffLoop { chain_key } if chain_key == "terminal_attach"
    ));
    let durable_attachment_fallback =
        json!({"type": "terminal_kill", "terminal_id": null, "attachment_id": "attachment-b"});
    assert!(matches!(
        schedule(&native, "terminal_kill", &durable_attachment_fallback),
        WsSchedule::Durable { chain_key } if chain_key == "attachment-b"
    ));
    let durable_type_fallback = json!({"type": "terminal_create", "attachment_id": false});
    assert!(matches!(
        schedule(&native, "terminal_create", &durable_type_fallback),
        WsSchedule::Durable { chain_key } if chain_key == "terminal_create"
    ));
}

#[tokio::test]
async fn terminal_claims_register_one_attachment_cleanup_phase() {
    let proxy = routes(RouteBackend::Proxy);
    let native = routes(RouteBackend::Native);
    let attachment_hooks = |table: &RouteTable| {
        table
            .websocket()
            .lifecycle()
            .iter()
            .filter(|hook| hook.disconnect_phase() == WsDisconnectPhase::Attachment)
            .count()
    };
    assert_eq!(attachment_hooks(&native), attachment_hooks(&proxy) + 1);
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        let identity = (self.0 == hash).then(|| KeyIdentity {
            user_id: uuid::Uuid::from_u128(1).to_string(),
            machine_id: uuid::Uuid::from_u128(2).to_string(),
            key_id: "fixture-key".to_owned(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

pub(super) async fn terminal_bridge(context: Arc<FamilyContext>) -> (SeamBridge, String) {
    terminal_bridge_with(context, |state| state).await
}

async fn terminal_bridge_with(
    context: Arc<FamilyContext>,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> (SeamBridge, String) {
    let key = api_key_format::encode(&[31; 32]);
    let resolver = Arc::new(FixtureKey(api_key_format::hash(&key)));
    let bridge = SeamBridge::start(|native, backend_address| {
        let auth = Arc::new(
            AuthState::new(
                "fixture-bootstrap".into(),
                Some(resolver),
                Default::default(),
            )
            .expect("fixture auth"),
        );
        let mut state = FrontDoorState::new(backend_address, BackendState::Down, auth);
        state.native_ws = native;
        state.context = context;
        let state = configure(state);
        let table = RouteTable::new(
            FAMILIES,
            &BTreeMap::from([(TERMINAL_FAMILY.to_owned(), RouteBackend::Native)]),
            &state,
        );
        assert!(matches!(
            table.websocket().lookup("terminal_attach"),
            ClaimMatch::Claimed(claim) if claim.family == TERMINAL_FAMILY
        ));
        FrontDoor::new(state, table)
    })
    .await;
    (bridge, format!("Bearer {key}"))
}

pub(super) async fn terminal_leg_free(context: Arc<FamilyContext>) -> (SeamBridge, String) {
    terminal_bridge_with(context, |mut state| {
        state.native_ws = state.native_ws.with_leg_free(Some(
            serde_json::from_value(json!({
                "max_message_size": 64 * 1024,
                "ping_interval": 30,
                "ping_timeout": 10,
            }))
            .expect("WebSocket settings"),
        ));
        state
    })
    .await
}

#[tokio::test]
async fn leg_free_terminal_control_and_sizing_refuse_unknown_attachments() {
    let (mut door, authorization) =
        terminal_leg_free(Arc::new(FamilyContext::unconfigured())).await;
    let mut socket = door
        .open_leg_free(&[("authorization", &authorization)])
        .await;
    let welcome: Value = serde_json::from_str(&socket.text("terminal welcome").await).unwrap();
    assert_eq!(welcome["type"], "connection_established");
    let attachment = "unissued-attachment";
    let terminal = uuid::Uuid::from_u128(3).to_string();
    for kind in [
        "terminal_take_control",
        "terminal_release_control",
        "terminal_resize",
        "terminal_set_viewport",
        "terminal_set_scroll_offset",
        "terminal_set_theme",
        "terminal_paste",
    ] {
        socket
            .send(Message::text(
                json!({
                    "type":kind,"terminal_id":terminal,"attachment_id":attachment,
                    "rows":24,"cols":80,"rows_from_live_edge":4,"text":"fixture paste",
                })
                .to_string(),
            ))
            .await;
        let reply: Value = serde_json::from_str(&socket.text(kind).await).unwrap();
        match kind {
            "terminal_take_control" | "terminal_release_control" => assert_eq!(
                reply,
                json!({"type":"terminal_control_result","attachment_id":attachment,"granted":false,"reason":"stale_attachment"}),
                "{kind}"
            ),
            "terminal_paste" => {
                assert_eq!(reply["type"], "terminal_write_outcome", "{reply}");
                assert_eq!(reply["attachment_id"], attachment, "{reply}");
                assert_eq!(reply["outcome"], "refused", "{reply}");
                assert_eq!(reply["reason"], "stale_attachment", "{reply}");
            }
            "terminal_set_theme" => assert_eq!(
                reply,
                json!({"type":"terminal_error","code":"stale_attachment","terminal_id":terminal})
            ),
            _ => assert_eq!(
                reply,
                json!({"type":"terminal_error","code":"stale_attachment","attachment_id":attachment}),
                "{kind}"
            ),
        }
    }
    door.assert_no_leg("terminal control and sizing");
    door.shutdown(1).await;
}

#[tokio::test]
async fn terminal_attach_refuses_when_the_native_ports_are_unconfigured() {
    let (mut bridge, authorization) =
        terminal_bridge(Arc::new(FamilyContext::unconfigured())).await;
    let welcome = r#"{"type":"welcome"}"#;
    let terminal_id = uuid::Uuid::from_u128(3).to_string();
    let (mut public, mut leg) = bridge
        .open(&[("authorization", &authorization)], false, Some(welcome))
        .await;
    assert_eq!(public.text("bridged welcome").await, welcome);
    public
        .send(Message::text(
            json!({
                "type": "terminal_attach",
                "request_id": "attach-without-ports",
                "terminal_id": terminal_id,
                "frame_delivery": "proxy",
            })
            .to_string(),
        ))
        .await;
    let reply: Value = serde_json::from_str(&public.text("native attach refusal").await)
        .expect("terminal result JSON");
    assert_eq!(
        reply,
        json!({
            "type": "terminal_attach_result",
            "request_id": "attach-without-ports",
            "terminal_id": terminal_id,
            "success": false,
            "code": "terminal_gone",
            "reason": "terminal row is unavailable",
        })
    );
    let marker = Message::text(r#"{"type":"fixture_unclaimed_marker"}"#);
    public.send(marker.clone()).await;
    assert_eq!(
        leg.next("only the unclaimed marker reaches Python").await,
        marker
    );
}

mod effects {
    mod interrupt;
    mod recorded;

    use super::{TERMINAL_FAMILY, terminal_bridge, terminal_bridge_with};
    use crate::mcp_runtime::ContextHandles;
    use crate::native_ws_transport::within;
    use crate::seam_ws::confined_refusal_frame;

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{collections::BTreeMap, sync::Arc};

    use gobby_core::admission::{AgentClaims, Caller, Confinement};
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::websocket::{
        WsConnection, WsConnectionId, WsDisconnectPhase, WsDisconnectReason, WsFrame,
        WsSendRefused, WsSender,
    };
    use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
    use gobby_core::route_family::BoxFut;
    use gobby_daemon::front_door::FrontDoorState;
    use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
    use gobby_daemon::front_door::admission::browser::{
        BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
    };
    use gobby_daemon::front_door::auth::AuthState;
    use gobby_daemon::front_door::health::BackendState;
    use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
    use gobby_daemon::websocket::registry::ClaimMatch;
    use gobby_terminals::control::Snapshot;
    use gobby_terminals::frames::{FrameError, RenderEncoding, ServerMessage, TerminalFrame};
    use gobby_terminals::repository::{Backend, Ownership, State, Terminal};
    use gobby_terminals::write::BoxFuture;
    use gobby_terminals::ws::{
        AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, HostFrame,
        Locator, TerminalEffects, TerminalHandle, TerminalLease,
    };
    use gobby_terminals::ws_protocol::TERMINAL_WS_FRAME_QUEUE_ENTRIES;
    use serde_json::{Value, json};
    use tokio::sync::{Notify, mpsc, oneshot};
    use tokio_tungstenite::tungstenite::Message;
    use uuid::Uuid;

    const OWNER: Uuid = Uuid::from_u128(1);
    const MACHINE: Uuid = Uuid::from_u128(2);
    const TERMINAL: Uuid = Uuid::from_u128(3);
    const GLOBAL_PROJECT: &str = "00000000-0000-0000-0000-000000000002";

    struct FixtureEffects {
        owner: Result<Option<Uuid>, EffectUnavailable>,
        reads: AtomicUsize,
        kills: AtomicUsize,
        locates: AtomicUsize,
        creates: Mutex<Vec<String>>,
        relay: Option<Arc<RelayProbe>>,
        scheduling: Option<Arc<ScheduleProbe>>,
        operator_write: Option<gobby_terminals::turn_observer::OperatorWriteOutcome>,
    }

    impl FixtureEffects {
        fn new(owner: Result<Option<Uuid>, EffectUnavailable>) -> Self {
            Self {
                owner,
                reads: AtomicUsize::new(0),
                kills: AtomicUsize::new(0),
                locates: AtomicUsize::new(0),
                creates: Mutex::new(Vec::new()),
                relay: None,
                scheduling: None,
                operator_write: None,
            }
        }
    }

    impl TerminalEffects for FixtureEffects {
        fn operator_write<'a>(
            &'a self,
            _: &'a tokio::sync::OwnedMutexGuard<()>,
            _terminal: &'a Terminal,
            _request: &'a gobby_terminals::ws::OperatorWrite,
        ) -> BoxFuture<
            'a,
            Result<gobby_terminals::turn_observer::OperatorWriteOutcome, EffectUnavailable>,
        > {
            let outcome = self.operator_write.clone().ok_or(EffectUnavailable);
            Box::pin(async move { outcome })
        }

        fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
            Box::pin(async move {
                self.reads.fetch_add(1, Ordering::Relaxed);
                if let Some(probe) = &self.scheduling
                    && id == TERMINAL
                {
                    let _cancellation = ReadCancellation(probe);
                    probe.attach_entered.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(
                    (id == TERMINAL || (self.scheduling.is_some() && id == KILL_TERMINAL)).then(
                        || Terminal {
                            id,
                            backend: Backend::Native,
                            ownership: Ownership::Gobby,
                            state: State::Live,
                            spawn_key: None,
                            machine_id: MACHINE,
                            project_id: Uuid::from_u128(4),
                            session_id: None,
                            agent_run_id: None,
                            locator: None,
                            locator_key: None,
                            title: None,
                            host_epoch: Some("fixture-host-epoch".into()),
                            rows: Some(24),
                            cols: Some(80),
                            attempt_generation: 1,
                            attempt_started_at: Default::default(),
                            process: None,
                            unresolved_writes: json!({}),
                            automatic_write_quarantined_at: None,
                            automatic_write_quarantine_action_key: None,
                            created_at: Default::default(),
                            updated_at: Default::default(),
                            liveness_at: None,
                        },
                    ),
                )
            })
        }

        fn machine_owner(
            &self,
            machine: Uuid,
        ) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
            assert_eq!(machine, MACHINE);
            Box::pin(async { self.owner })
        }

        fn locate<'a>(
            &'a self,
            terminal: &'a Terminal,
        ) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
            assert_eq!(terminal.id, TERMINAL);
            self.locates.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                Ok(Locator {
                    host_epoch: "fixture-host-epoch".into(),
                    generation: None,
                    frame_socket: "fixture-frame.sock".into(),
                    host_terminal_id: Some(TERMINAL.to_string()),
                    capabilities: Vec::new(),
                })
            })
        }

        fn open<'a>(
            &'a self,
            _locator: &'a Locator,
            _encoding: RenderEncoding,
        ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
            let probe = self
                .relay
                .clone()
                .expect("direct attachment must not open a relay");
            Box::pin(async move {
                let stream: Box<dyn FrameStream> = match probe.script.lock().unwrap().take() {
                    Some(output) => Box::new(interrupt::ScriptedStream::new(output)),
                    None => Box::new(FixtureStream {
                        probe: Arc::clone(&probe),
                        sent: 0,
                    }),
                };
                Ok(stream)
            })
        }

        fn history<'a>(
            &'a self,
            _terminal: &'a Terminal,
        ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
            let probe = self
                .relay
                .as_ref()
                .expect("direct attachment must not load relay history");
            probe.histories.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                Ok(Snapshot {
                    text: "before attach".into(),
                    ..Snapshot::default()
                })
            })
        }

        fn create(&self, request: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
            Box::pin(async move {
                let terminal_id = if self.scheduling.is_some() {
                    Uuid::parse_str(&request.project_id).ok()
                } else {
                    Some(TERMINAL)
                };
                if let Some(probe) = &self.scheduling
                    && request.project_id == BLOCKED_PROJECT.to_string()
                {
                    probe.durable_starts.fetch_add(1, Ordering::Relaxed);
                    probe.durable_entered.notify_one();
                    probe.finish_durable.notified().await;
                }
                self.creates
                    .lock()
                    .expect("create trace")
                    .push(request.project_id);
                if let Some(probe) = &self.scheduling {
                    probe.creation_finished.notify_one();
                }
                CreateOutcome {
                    terminal_id,
                    success: true,
                    error: None,
                    error_detail: None,
                }
            })
        }

        fn kill<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
            Box::pin(async move {
                if let Some(probe) = &self.scheduling {
                    assert_eq!(terminal.id, KILL_TERMINAL);
                    probe.kill_entered.notify_one();
                    probe.finish_kill.notified().await;
                    self.kills.fetch_add(1, Ordering::Relaxed);
                    probe.kill_finished.notify_one();
                } else {
                    assert_eq!(terminal.id, TERMINAL);
                    self.kills.fetch_add(1, Ordering::Relaxed);
                }
                Ok(true)
            })
        }
    }

    struct LiveBrowserFixture;

    impl CapabilityLiveness for LiveBrowserFixture {
        fn try_is_live<'a>(
            &'a self,
            claims: &'a AgentClaims,
        ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
            Box::pin(async { Ok(claims.session_id == "terminal-fixture-session") })
        }
    }

    const BLOCKED_PROJECT: Uuid = Uuid::from_u128(4);
    const INDEPENDENT_PROJECT: Uuid = Uuid::from_u128(5);
    const KILL_TERMINAL: Uuid = Uuid::from_u128(7);

    #[derive(Default)]
    struct ScheduleProbe {
        attach_entered: Notify,
        attach_cancelled: Notify,
        durable_entered: Notify,
        durable_starts: AtomicUsize,
        finish_durable: Notify,
        creation_finished: Notify,
        kill_entered: Notify,
        finish_kill: Notify,
        kill_finished: Notify,
    }

    struct ReadCancellation<'a>(&'a ScheduleProbe);

    impl Drop for ReadCancellation<'_> {
        fn drop(&mut self) {
            self.0.attach_cancelled.notify_one();
        }
    }

    #[derive(Default)]
    struct RelayProbe {
        script: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
        histories: AtomicUsize,
        drops: AtomicUsize,
        dropped: Notify,
        overflow: bool,
        first_output: Notify,
        closed: Notify,
    }

    struct FixtureStream {
        probe: Arc<RelayProbe>,
        sent: usize,
    }

    impl FrameStream for FixtureStream {
        fn recv(&mut self) -> BoxFuture<'_, Result<HostFrame, FrameError>> {
            Box::pin(async {
                let frame_count = if self.probe.overflow {
                    TERMINAL_WS_FRAME_QUEUE_ENTRIES + 2
                } else {
                    1
                };
                if self.sent == frame_count {
                    return std::future::pending().await;
                }
                if self.probe.overflow && self.sent == 1 {
                    self.probe.first_output.notified().await;
                }
                self.sent += 1;
                Ok(HostFrame {
                    message: ServerMessage::Terminal(TerminalFrame {
                        seq: self.sent as u64,
                        width: 80,
                        height: 24,
                        full: true,
                        bytes: b"after attach".to_vec(),
                    }),
                    raw: Vec::new(),
                })
            })
        }
    }

    impl Drop for FixtureStream {
        fn drop(&mut self) {
            self.probe.drops.fetch_add(1, Ordering::Relaxed);
            self.probe.dropped.notify_one();
        }
    }

    fn fixture_context(effects: Arc<FixtureEffects>) -> Arc<FamilyContext> {
        let mut extensions = Extensions::new();
        let handle = TerminalHandle::default();
        handle.bind(TerminalLease::new(effects));
        extensions.insert(handle);
        Arc::new(ContextHandles::new(None, ConfigEpoch::unpublished()).context(extensions))
    }

    struct ReceiptSender(mpsc::UnboundedSender<WsFrame>);

    impl WsSender for ReceiptSender {
        fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
            let result = self.0.send(frame).map_err(|_| WsSendRefused);
            Box::pin(async move { result })
        }

        fn close(&self, _code: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
            panic!("unexpected close: {reason}")
        }
    }

    struct GatedReceipt {
        frames: ReceiptSender,
        ack: Mutex<Option<oneshot::Receiver<Result<(), WsSendRefused>>>>,
        overflow: Option<Arc<RelayProbe>>,
    }

    impl WsSender for GatedReceipt {
        fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
            let gate = self.overflow.is_none()
                || matches!(&frame, WsFrame::Text(text)
                if serde_json::from_str::<Value>(text).is_ok_and(|value| value["type"] == "terminal_output"));
            let receipt = self.frames.send(frame);
            let ack = if gate {
                self.ack.lock().expect("first receipt").take()
            } else {
                None
            };
            if ack.is_some()
                && let Some(probe) = &self.overflow
            {
                probe.first_output.notify_one();
            }
            Box::pin(async move {
                receipt.await?;
                match ack {
                    Some(ack) => ack.await.unwrap_or(Err(WsSendRefused)),
                    None => Ok(()),
                }
            })
        }

        fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
            if let Some(probe) = &self.overflow {
                probe.closed.notify_one();
            }
            Box::pin(async { Ok(()) })
        }
    }

    fn fixture_connection(id: u64) -> (WsConnection, mpsc::UnboundedReceiver<WsFrame>) {
        let (sender, frames) = mpsc::unbounded_channel();
        let connection = WsConnection {
            id: WsConnectionId::new(id),
            caller: Caller::ApiKey {
                user_id: OWNER.to_string(),
                machine_id: MACHINE.to_string(),
                key_id: "fixture-key".into(),
            },
            sender: Arc::new(ReceiptSender(sender)),
        };
        (connection, frames)
    }

    async fn dispatch_claim(
        table: &RouteTable,
        connection: &WsConnection,
        kind: &'static str,
        payload: Value,
    ) {
        let ClaimMatch::Claimed(claim) = table.websocket().lookup(kind) else {
            panic!("missing native terminal claim for {kind}");
        };
        assert_eq!(claim.family, TERMINAL_FAMILY);
        claim
            .port
            .handle(connection, kind, payload)
            .await
            .expect("terminal claim handles fixture");
    }

    async fn next_result(frames: &mut mpsc::UnboundedReceiver<WsFrame>) -> Value {
        let WsFrame::Text(text) = within("terminal claim response", frames.recv())
            .await
            .expect("open frame recorder")
        else {
            panic!("expected text from terminal claim");
        };
        serde_json::from_str(&text).expect("terminal response JSON")
    }

    fn native_table(context: Arc<FamilyContext>) -> RouteTable {
        let mut state = FrontDoorState::new(
            ([127, 0, 0, 1], 1).into(),
            BackendState::Down,
            Arc::new(
                AuthState::new("synthetic".into(), None, Default::default()).expect("fixture auth"),
            ),
        );
        state.context = context;
        RouteTable::new(
            FAMILIES,
            &BTreeMap::from([(TERMINAL_FAMILY.to_owned(), RouteBackend::Native)]),
            &state,
        )
    }

    async fn attach_direct(
        table: &RouteTable,
        connection: &WsConnection,
        frames: &mut mpsc::UnboundedReceiver<WsFrame>,
    ) -> String {
        connect_terminal(table, connection).await;
        dispatch_claim(
            table,
            connection,
            "terminal_attach",
            json!({
                "type": "terminal_attach",
                "terminal_id": TERMINAL.to_string(),
                "frame_delivery": "direct",
            }),
        )
        .await;
        let reply = next_result(frames).await;
        assert_eq!(reply["type"], "terminal_attach_result");
        assert_eq!(reply["success"], true);
        assert_eq!(reply["lease_holder"], Value::Null, "attach is observe-only");
        reply["attachment_id"]
            .as_str()
            .expect("attachment id")
            .to_owned()
    }

    async fn connect_terminal(table: &RouteTable, connection: &WsConnection) {
        if let Some(hook) = table
            .websocket()
            .lifecycle()
            .iter()
            .find(|hook| hook.disconnect_phase() == WsDisconnectPhase::Attachment)
        {
            hook.connected(connection)
                .await
                .expect("terminal connection lifecycle");
        }
    }

    async fn control(
        table: &RouteTable,
        connection: &WsConnection,
        frames: &mut mpsc::UnboundedReceiver<WsFrame>,
        kind: &'static str,
        attachment_id: &str,
        takeover: bool,
    ) -> Value {
        dispatch_claim(
            table,
            connection,
            kind,
            json!({
                "type": kind,
                "terminal_id": TERMINAL.to_string(),
                "attachment_id": attachment_id,
                "takeover": takeover,
            }),
        )
        .await;
        let mut reply = next_result(frames).await;
        if takeover && reply["type"] == "terminal_lease_lost" {
            reply = next_result(frames).await;
        }
        assert_eq!(reply["type"], "terminal_control_result");
        assert_eq!(reply["attachment_id"], attachment_id);
        reply
    }

    #[tokio::test]
    async fn terminal_listener_tables_share_control_with_proxy_host() {
        let context = fixture_context(Arc::new(FixtureEffects::new(Ok(Some(OWNER)))));
        let first = native_table(Arc::clone(&context));
        let second = native_table(context);
        let (a, mut a_frames) = fixture_connection(1);
        let (b, mut b_frames) = fixture_connection(2);
        let a_id = attach_direct(&first, &a, &mut a_frames).await;
        let b_id = attach_direct(&second, &b, &mut b_frames).await;
        assert_ne!(a_id, b_id);

        let granted = control(
            &first,
            &a,
            &mut a_frames,
            "terminal_take_control",
            &a_id,
            false,
        )
        .await;
        assert_eq!(granted["granted"], true);
        let generation = granted["lease_generation"]
            .as_u64()
            .expect("holder generation");
        let held = control(
            &second,
            &b,
            &mut b_frames,
            "terminal_take_control",
            &b_id,
            false,
        )
        .await;
        assert_eq!(held["granted"], false);
        assert_eq!(held["reason"], "held");
        assert_eq!(held["lease_generation"], generation);
        assert!(a_frames.try_recv().is_err());

        let released = control(
            &second,
            &b,
            &mut b_frames,
            "terminal_release_control",
            &b_id,
            false,
        )
        .await;
        assert_eq!(released["granted"], false);
        assert_eq!(released["reason"], "released");
        assert_eq!(released["lease_generation"], generation);
        let stale = control(
            &second,
            &b,
            &mut b_frames,
            "terminal_release_control",
            &a_id,
            false,
        )
        .await;
        assert_eq!(stale["reason"], "stale_attachment");
        assert_eq!(stale["lease_generation"], Value::Null);

        let takeover = control(
            &second,
            &b,
            &mut b_frames,
            "terminal_take_control",
            &b_id,
            true,
        )
        .await;
        assert_eq!(takeover["granted"], true);
        assert_eq!(takeover["lease_generation"], generation + 1);
        let lost = next_result(&mut a_frames).await;
        assert_eq!(lost["type"], "terminal_lease_lost");
        assert_eq!(lost["attachment_id"], a_id);
        assert_eq!(lost["holder"], b_id);
        assert_eq!(lost["lease_generation"], generation + 1);
    }

    #[tokio::test]
    async fn terminal_kill_checks_machine_owner_before_the_effect() {
        for (owner, code) in [
            (Ok(None), "machine_not_found"),
            (Ok(Some(Uuid::from_u128(9))), "machine_not_owned"),
            (Err(EffectUnavailable), "machine_ownership_unavailable"),
        ] {
            let effects = Arc::new(FixtureEffects::new(owner));
            let (mut bridge, authorization) =
                terminal_bridge(fixture_context(Arc::clone(&effects))).await;
            let welcome = r#"{"type":"welcome"}"#;
            let (mut public, _leg) = bridge
                .open(&[("authorization", &authorization)], false, Some(welcome))
                .await;
            assert_eq!(public.text("bridged welcome").await, welcome);
            for (kind, result) in [
                ("terminal_attach", "terminal_attach_result"),
                ("terminal_kill", "terminal_kill_result"),
            ] {
                public
                    .send(Message::text(
                        json!({
                            "type": kind,
                            "request_id": kind,
                            "terminal_id": TERMINAL.to_string(),
                            "frame_delivery": "direct",
                        })
                        .to_string(),
                    ))
                    .await;
                let reply: Value =
                    serde_json::from_str(&public.text("machine-owner refusal").await)
                        .expect("terminal reply JSON");
                assert_eq!(reply["type"], result);
                assert_eq!(reply["request_id"], kind);
                assert_eq!(reply["success"], false);
                assert_eq!(reply["code"], code);
            }
            assert_eq!(effects.locates.load(Ordering::Relaxed), 0);
            assert_eq!(effects.kills.load(Ordering::Relaxed), 0);
        }

        let effects = Arc::new(FixtureEffects::new(Ok(None)));
        let table = native_table(fixture_context(Arc::clone(&effects)));
        let (mut connection, mut frames) = fixture_connection(1);
        connection.caller = Caller::BreakGlass;
        attach_direct(&table, &connection, &mut frames).await;
        assert_eq!(effects.locates.load(Ordering::Relaxed), 1);
    }

    /// D106: attach reaches only a terminal the caller could list. The fixture terminal
    /// belongs to project 4 on a machine the caller's user owns; each caller is held to
    /// project 9.
    #[tokio::test]
    async fn terminal_attach_refuses_a_confined_caller_outside_the_terminals_project() {
        let other = Uuid::from_u128(9).to_string();
        let agent = Caller::Agent(AgentClaims {
            kind: "agent_run".into(),
            session_id: "terminal-fixture-session".into(),
            project_id: other.clone(),
            machine_id: MACHINE.to_string(),
            agent_run_id: Some("terminal-fixture-run".into()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        });
        let browser = Caller::BrowserConfined(Confinement {
            user_id: OWNER.to_string(),
            project_id: other,
            session_id: None,
            run_id: None,
            expires_at: 0,
        });
        for (class, caller) in [("agent", agent), ("confined browser", browser)] {
            let effects = Arc::new(FixtureEffects::new(Ok(Some(OWNER))));
            let table = native_table(fixture_context(Arc::clone(&effects)));
            let (mut connection, mut frames) = fixture_connection(1);
            connection.caller = caller;
            connect_terminal(&table, &connection).await;
            dispatch_claim(
                &table,
                &connection,
                "terminal_attach",
                json!({
                    "type": "terminal_attach",
                    "request_id": "out-of-scope",
                    "terminal_id": TERMINAL.to_string(),
                    "frame_delivery": "direct",
                }),
            )
            .await;
            let reply = next_result(&mut frames).await;
            assert_eq!(
                (
                    &reply["type"],
                    &reply["request_id"],
                    &reply["success"],
                    &reply["code"],
                    &reply["terminal_id"],
                ),
                (
                    &json!("terminal_attach_result"),
                    &json!("out-of-scope"),
                    &json!(false),
                    &json!("terminal_out_of_scope"),
                    &json!(TERMINAL.to_string()),
                ),
                "{class}",
            );
            assert_eq!(effects.locates.load(Ordering::Relaxed), 0, "{class}");
        }
    }

    #[tokio::test]
    async fn terminal_claims_scope_and_attach_are_fenced() {
        let effects = Arc::new(FixtureEffects::new(Ok(Some(OWNER))));
        let browser = Arc::new(BrowserTestingRegistry::new());
        let project_id = Uuid::from_u128(4).to_string();
        let token = browser.mint(
            &OWNER.to_string(),
            &AgentClaims {
                kind: "agent_run".into(),
                session_id: "terminal-fixture-session".into(),
                project_id: project_id.clone(),
                machine_id: MACHINE.to_string(),
                agent_run_id: Some("terminal-fixture-run".into()),
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            },
        );
        let (mut bridge, _) =
            terminal_bridge_with(fixture_context(Arc::clone(&effects)), |state| {
                state.with_browser_testing(
                    BrowserTestingOwner::Native,
                    browser,
                    Arc::new(LiveBrowserFixture),
                )
            })
            .await;
        let welcome = r#"{"type":"welcome"}"#;
        let cookie = format!("gobby_session={token}");
        let (mut public, mut leg) = bridge
            .open(&[("cookie", &cookie)], true, Some(welcome))
            .await;
        assert_eq!(public.text("bridged welcome").await, welcome);
        let mut attach = json!({
            "type": "terminal_attach",
            "project_id": Uuid::from_u128(9).to_string(),
            "terminal_id": TERMINAL.to_string(),
            "frame_delivery": "direct",
        });
        public.send(Message::text(attach.to_string())).await;
        let refused = tokio::select! {
            reply = public.text("terminal scope refusal") => reply,
            _ = leg.next("unexpected terminal frame on Python leg") => panic!("confined attach reached Python"),
        };
        assert_eq!(refused, confined_refusal_frame());
        assert_eq!(effects.reads.load(Ordering::Relaxed), 0);
        assert_eq!(effects.locates.load(Ordering::Relaxed), 0);

        attach["project_id"] = json!(project_id);
        public.send(Message::text(attach.to_string())).await;
        let admitted: Value = serde_json::from_str(&public.text("terminal attach accepted").await)
            .expect("attach reply JSON");
        assert_eq!(admitted["type"], "terminal_attach_result");
        assert_eq!(admitted["success"], true);
        assert_eq!(effects.reads.load(Ordering::Relaxed), 1);
        assert_eq!(effects.locates.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn terminal_create_passes_explicit_or_global_project_to_the_effect() {
        let effects = Arc::new(FixtureEffects::new(Ok(Some(OWNER))));
        let table = native_table(fixture_context(Arc::clone(&effects)));
        let (connection, mut frames) = fixture_connection(1);
        let project = Uuid::from_u128(4).to_string();
        for project_id in [None, Some(project.as_str())] {
            let mut payload = json!({ "type": "terminal_create", "rows": 24, "cols": 80 });
            if let Some(id) = project_id {
                payload["project_id"] = json!(id);
            }
            dispatch_claim(&table, &connection, "terminal_create", payload).await;
            let reply = next_result(&mut frames).await;
            assert_eq!(reply["type"], "terminal_create_result");
            assert_eq!(reply["success"], true);
        }
        dispatch_claim(
            &table,
            &connection,
            "terminal_create",
            json!({
                "type": "terminal_create",
                "project_id": ["not-a-project-id"],
                "rows": 24,
                "cols": 80,
            }),
        )
        .await;
        let refusal = next_result(&mut frames).await;
        assert_eq!(refusal["type"], "terminal_create_result");
        assert_eq!(refusal["success"], false);
        assert_eq!(refusal["code"], "project_unresolved");
        assert_eq!(
            *effects.creates.lock().expect("create trace"),
            [GLOBAL_PROJECT, project.as_str()]
        );
    }

    #[tokio::test]
    async fn terminal_relay_settles_on_every_exit() {
        for (accepted, disconnect) in [
            (false, None),
            (true, None),
            (true, Some(WsDisconnectReason::SocketClose)),
            (true, Some(WsDisconnectReason::DaemonShutdown)),
        ] {
            let probe = Arc::new(RelayProbe::default());
            let mut effects = FixtureEffects::new(Ok(Some(OWNER)));
            effects.relay = Some(Arc::clone(&probe));
            let context = fixture_context(Arc::new(effects));
            let lease = context
                .extension::<TerminalHandle>()
                .expect("fixture handle")
                .current()
                .expect("fixture lease");
            let table = native_table(context);
            let (mut connection, _) = fixture_connection(1);
            let (wire, mut frames) = mpsc::unbounded_channel();
            let (release, ack) = oneshot::channel();
            connection.sender = Arc::new(GatedReceipt {
                frames: ReceiptSender(wire),
                ack: Mutex::new(Some(ack)),
                overflow: None,
            });
            connect_terminal(&table, &connection).await;
            let ClaimMatch::Claimed(attach) = table.websocket().lookup("terminal_attach") else {
                panic!("missing native terminal claim for terminal_attach");
            };
            let handling = attach.port.handle(
                &connection,
                "terminal_attach",
                json!({
                    "type": "terminal_attach",
                    "terminal_id": TERMINAL.to_string(),
                    "frame_delivery": "proxy",
                    "encoding": "terminal_ansi",
                }),
            );
            tokio::pin!(handling);

            let reply = tokio::select! {
                biased;
                result = &mut handling => panic!("attach returned before its socket receipt: {result:?}"),
                reply = next_result(&mut frames) => reply,
            };
            assert_eq!(reply["type"], "terminal_attach_result");
            assert_eq!(reply["success"], true);
            assert_eq!(probe.histories.load(Ordering::Relaxed), 0);
            assert!(frames.try_recv().is_err());

            release
                .send(accepted.then_some(()).ok_or(WsSendRefused))
                .expect("attachment is waiting for its socket receipt");
            let outcome = within("attach receipt completes", &mut handling).await;
            if accepted {
                outcome.expect("successful receipt");
                assert_eq!(
                    next_result(&mut frames).await["type"],
                    "terminal_attach_history"
                );
                let output = next_result(&mut frames).await;
                assert_eq!(output["type"], "terminal_output");
                assert_eq!(output["data"], "after attach");
                if let Some(reason) = disconnect {
                    let cleanup = table
                        .websocket()
                        .lifecycle()
                        .iter()
                        .find(|hook| hook.disconnect_phase() == WsDisconnectPhase::Attachment)
                        .expect("terminal attachment lifecycle hook");
                    within(
                        "terminal disconnect settles",
                        cleanup.disconnected(&connection, reason),
                    )
                    .await
                    .expect("terminal disconnect");
                } else {
                    dispatch_claim(
                        &table,
                        &connection,
                        "terminal_detach",
                        json!({
                            "type": "terminal_detach",
                            "terminal_id": TERMINAL.to_string(),
                            "attachment_id": reply["attachment_id"],
                        }),
                    )
                    .await;
                }
            } else {
                assert_eq!(probe.histories.load(Ordering::Relaxed), 0);
            }

            within("host stream drops", probe.dropped.notified()).await;
            assert_eq!(probe.drops.load(Ordering::Relaxed), 1);
            assert!(lease.registry().close_admission().await.is_empty());
        }
    }

    #[tokio::test]
    async fn terminal_relay_overflow_retires_the_attachment_and_closes_the_socket() {
        let probe = Arc::new(RelayProbe {
            overflow: true,
            ..RelayProbe::default()
        });
        let mut effects = FixtureEffects::new(Ok(Some(OWNER)));
        effects.relay = Some(Arc::clone(&probe));
        let context = fixture_context(Arc::new(effects));
        let lease = context
            .extension::<TerminalHandle>()
            .expect("fixture handle")
            .current()
            .expect("fixture lease");
        let table = native_table(context);
        let (mut connection, _) = fixture_connection(1);
        let (wire, mut frames) = mpsc::unbounded_channel();
        let (_blocked_receipt, ack) = oneshot::channel();
        connection.sender = Arc::new(GatedReceipt {
            frames: ReceiptSender(wire),
            ack: Mutex::new(Some(ack)),
            overflow: Some(Arc::clone(&probe)),
        });
        connect_terminal(&table, &connection).await;
        dispatch_claim(
            &table,
            &connection,
            "terminal_attach",
            json!({
                "type": "terminal_attach",
                "terminal_id": TERMINAL.to_string(),
                "frame_delivery": "proxy",
                "encoding": "terminal_ansi",
            }),
        )
        .await;
        assert_eq!(
            next_result(&mut frames).await["type"],
            "terminal_attach_result"
        );
        assert_eq!(
            next_result(&mut frames).await["type"],
            "terminal_attach_history"
        );
        assert_eq!(next_result(&mut frames).await["type"], "terminal_output");

        within("overflow closes the public socket", probe.closed.notified()).await;
        within("overflow drops the host stream", probe.dropped.notified()).await;
        assert_eq!(probe.drops.load(Ordering::Relaxed), 1);
        assert!(lease.registry().close_admission().await.is_empty());
    }

    #[tokio::test]
    async fn terminal_scheduling_preserves_durable_and_independent_work() {
        let probe = Arc::new(ScheduleProbe::default());
        let mut effects = FixtureEffects::new(Ok(Some(OWNER)));
        effects.scheduling = Some(Arc::clone(&probe));
        let effects = Arc::new(effects);
        let (mut bridge, authorization) =
            terminal_bridge(fixture_context(Arc::clone(&effects))).await;
        let welcome = r#"{"type":"welcome"}"#;
        let (mut public, mut leg) = bridge
            .open(&[("authorization", &authorization)], false, Some(welcome))
            .await;
        assert_eq!(public.text("bridged welcome").await, welcome);
        public
            .send(Message::text(
                json!({
                    "type": "terminal_attach",
                    "terminal_id": TERMINAL.to_string(),
                    "frame_delivery": "direct",
                })
                .to_string(),
            ))
            .await;
        within(
            "attach is blocked in terminal lookup",
            probe.attach_entered.notified(),
        )
        .await;

        for (terminal, project) in [
            (TERMINAL, BLOCKED_PROJECT),
            (Uuid::from_u128(6), INDEPENDENT_PROJECT),
        ] {
            public
                .send(Message::text(
                    json!({
                        "type": "terminal_create",
                        "request_id": project.to_string(),
                        "terminal_id": terminal.to_string(),
                        "project_id": project.to_string(),
                        "rows": 24,
                        "cols": 80,
                    })
                    .to_string(),
                ))
                .await;
        }
        let reply: Value = serde_json::from_str(&public.text("independent create completed").await)
            .expect("create response JSON");
        assert_eq!(reply["request_id"], INDEPENDENT_PROJECT.to_string());
        assert_eq!(reply["success"], true);
        within(
            "independent create effect finished",
            probe.creation_finished.notified(),
        )
        .await;
        let marker = Message::text(r#"{"type":"fixture_unclaimed_marker"}"#);
        public.send(marker.clone()).await;
        assert_eq!(leg.next("claim admission boundary").await, marker);
        assert_eq!(
            *effects.creates.lock().expect("create trace"),
            [INDEPENDENT_PROJECT.to_string()]
        );
        assert_eq!(probe.durable_starts.load(Ordering::Relaxed), 0);

        public
            .send(Message::text(
                json!({
                    "type": "terminal_kill",
                    "terminal_id": KILL_TERMINAL.to_string(),
                })
                .to_string(),
            ))
            .await;
        within(
            "kill starts on an independent terminal",
            probe.kill_entered.notified(),
        )
        .await;

        public.reset();
        within(
            "socket close cancels the attach",
            probe.attach_cancelled.notified(),
        )
        .await;
        within(
            "admitted durable claim starts after attach is cancelled",
            probe.durable_entered.notified(),
        )
        .await;
        probe.finish_durable.notify_one();
        probe.finish_kill.notify_one();
        within(
            "admitted durable claim settles after socket close",
            probe.creation_finished.notified(),
        )
        .await;
        assert_eq!(probe.durable_starts.load(Ordering::Relaxed), 1);
        within(
            "admitted kill settles after socket close",
            probe.kill_finished.notified(),
        )
        .await;
        assert_eq!(effects.kills.load(Ordering::Relaxed), 1);
        assert_eq!(
            *effects.creates.lock().expect("create trace"),
            [INDEPENDENT_PROJECT.to_string(), BLOCKED_PROJECT.to_string()]
        );
    }
}
