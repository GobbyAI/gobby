//! The real chat family through the native WebSocket registry and both front doors.

use std::net::SocketAddr;

use chrono::{DateTime, Utc};
use gobby_chat::CHAT;
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_reconnect::{ReconnectHost, ReconnectPlan, ReconnectSnapshot};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::family::websocket::WsConnectionId;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_daemon::websocket::transport::Settings;

use super::*;
use crate::native_ws_transport::{handshake, upgrade_request};

const FIRST_CHAT: &str = "chat-alpha";
const SECOND_CHAT: &str = "chat-bravo";
const STALE_CHAT: &str = "chat-stale";

struct PendingFixture;

impl ReconnectHost for PendingFixture {
    fn pending<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        let mut snapshot = ReconnectSnapshot {
            target: target.clone(),
            plan: None,
            interactions: Vec::new(),
        };
        match target.conversation_id.as_str() {
            FIRST_CHAT => {
                snapshot.plan = Some(ReconnectPlan {
                    content: "Pending plan".to_owned(),
                    allowed_prompts: json!([]),
                    source: None,
                    options: Vec::new(),
                });
                snapshot.interactions.push(json!({
                    "kind": "tool", "interaction_id": "pending-tool", "tool_name": "Read"
                }));
            }
            SECOND_CHAT => snapshot.interactions.push(json!({
                "kind": "question", "interaction_id": "pending-question", "questions": []
            })),
            STALE_CHAT => {
                snapshot.target.session_id = "replaced-session".to_owned();
                snapshot.interactions.push(json!({
                    "kind": "question", "interaction_id": "stale-question", "questions": []
                }));
            }
            other => panic!("unexpected reconnect target {other}"),
        }
        Box::pin(async move { Some(snapshot) })
    }
}

fn runtime() -> Arc<ChatRuntime> {
    let runtime = Arc::new(ChatRuntime::default().with_reconnect_host(Arc::new(PendingFixture)));
    for (id, project_id, session_id) in [
        (FIRST_CHAT, FIXTURE_PROJECT, FIXTURE_SESSION),
        (SECOND_CHAT, "second-project", "second-session"),
        (STALE_CHAT, "stale-project", "current-session"),
    ] {
        runtime.register_conversation(
            id.to_owned(),
            LiveConversation {
                project_id: project_id.to_owned(),
                session_id: session_id.to_owned(),
                last_activity: DateTime::<Utc>::UNIX_EPOCH,
            },
        );
    }
    runtime
}

fn install_runtime(state: &mut FrontDoorState, runtime: Arc<ChatRuntime>) {
    let mut extensions = Extensions::new();
    extensions.insert_shared(runtime);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: state.context.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: Default::default(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
}

#[test]
fn production_chat_registers_the_shared_runtime_only_when_native() {
    let mut state = route_state();
    let chat = runtime();
    install_runtime(&mut state, Arc::clone(&chat));
    for routes in [
        BTreeMap::new(),
        BTreeMap::from([("chat".to_owned(), RouteBackend::Compare)]),
    ] {
        let table = RouteTable::new(&[&CHAT], &routes, &state);
        assert!(matches!(
            table.websocket().lookup("heartbeat"),
            ClaimMatch::Unclaimed
        ));
        assert!(table.websocket().lifecycle().is_empty());
        assert!(table.websocket().conversation_ids().is_empty());
    }

    let routes = BTreeMap::from([("chat".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&[&CHAT], &routes, &state);
    let registry = table.websocket();
    let claim_port: Arc<dyn WsClaimPort> = chat.clone();
    for expected in claim_port.claims() {
        let ClaimMatch::Claimed(registered) = registry.lookup(expected.message_type) else {
            panic!(
                "Native chat must register {} exactly once",
                expected.message_type
            );
        };
        assert_eq!(registered.family, "chat");
        assert!(Arc::ptr_eq(&registered.port, &claim_port));
    }
    let lifecycle_port: Arc<dyn WsLifecyclePort> = chat;
    let [registered] = registry.lifecycle() else {
        panic!("Native chat must register one lifecycle port");
    };
    assert!(Arc::ptr_eq(registered, &lifecycle_port));
    assert_eq!(
        registry.conversation_ids(),
        [FIRST_CHAT, SECOND_CHAT, STALE_CHAT]
    );
}

#[derive(Clone, Copy, Debug)]
enum Door {
    Bridged,
    LegFree,
}

struct ChatDoor {
    bridge: SeamBridge,
    mode: Door,
    cookie: String,
}

impl ChatDoor {
    async fn start(mode: Door, runtime: Option<Arc<ChatRuntime>>) -> Self {
        let browsers = Arc::new(BrowserTestingRegistry::new());
        let token = browsers.mint(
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
        let bridge = SeamBridge::start(|native, backend: SocketAddr| {
            let resolver = Arc::new(FixtureKeys(api_key_format::hash(&fixture_key())));
            let auth = Arc::new(
                AuthState::new(
                    "seam-chat-bootstrap".into(),
                    Some(resolver),
                    Default::default(),
                )
                .unwrap(),
            );
            let mut state = FrontDoorState::new(backend, BackendState::Down, auth)
                .with_browser_testing(BrowserTestingOwner::Native, browsers, Arc::new(LiveFixture));
            state.native_ws = match mode {
                Door::Bridged => native,
                Door::LegFree => native.with_leg_free(Some(settings())),
            };
            if let Some(runtime) = runtime {
                install_runtime(&mut state, runtime);
            }
            let routes = BTreeMap::from([("chat".to_owned(), RouteBackend::Native)]);
            let table = RouteTable::new(FAMILIES, &routes, &state);
            FrontDoor::new(state, table)
        })
        .await;
        Self {
            bridge,
            mode,
            cookie: format!("gobby_session={token}"),
        }
    }

    async fn open(&mut self, confined: bool, ids: &[&str]) -> (Public, Option<Leg>) {
        let auth = format!("Bearer {}", fixture_key());
        let headers = if confined {
            [("cookie", self.cookie.as_str())]
        } else {
            [("authorization", auth.as_str())]
        };
        let (mut public, leg) = match self.mode {
            Door::Bridged => {
                let welcome = json!({"type": "connection_established", "conversation_ids": ids});
                let (public, leg) = self
                    .bridge
                    .open(&headers, confined, Some(&welcome.to_string()))
                    .await;
                (public, Some(leg))
            }
            Door::LegFree => {
                let request = upgrade_request("/ws", &headers)
                    .replace("host: gobby.test\r\n", "host: 127.0.0.1\r\n");
                let (stream, head, rest) = handshake(self.bridge.address(), request).await;
                self.bridge
                    .assert_no_leg("leg-free chat has no Python WebSocket");
                (Public::upgraded(stream, head, rest).await, None)
            }
        };
        let welcome = read_json(&mut public, "chat welcome").await;
        assert_eq!(welcome["type"], "connection_established");
        assert_eq!(welcome["conversation_ids"], json!(ids), "{:?}", self.mode);
        (public, leg)
    }
}

fn settings() -> Settings {
    serde_json::from_value(
        json!({"max_message_size": 1024 * 1024, "ping_interval": 30, "ping_timeout": 10}),
    )
    .expect("valid WebSocket settings")
}

async fn read_json(public: &mut Public, context: &str) -> Value {
    serde_json::from_str(&public.text(context).await).expect("JSON application frame")
}

async fn queue_marker(public: &mut Public, leg: Option<&mut Leg>) -> Value {
    if let Some(leg) = leg {
        let marker = json!({"type": "chat_fixture_marker"});
        leg.send(Message::text(marker.to_string())).await;
        marker
    } else {
        public.send(Message::text(r#"{"type":"ping"}"#)).await;
        json!({"type": "pong", "latency": 0.0})
    }
}

async fn assert_queue_drained(public: &mut Public, leg: Option<&mut Leg>) {
    let expected = queue_marker(public, leg).await;
    assert_eq!(
        read_json(public, "only the queue marker follows").await,
        expected
    );
}

async fn assert_pending(public: &mut Public, leg: Option<&mut Leg>) {
    let marker = queue_marker(public, leg).await;
    let plan = read_json(public, "pending plan from first conversation").await;
    assert_eq!(plan["type"], "plan_pending_approval");
    assert_eq!(plan["conversation_id"], FIRST_CHAT);
    let tool = read_json(public, "pending tool from first conversation").await;
    assert_eq!(tool["type"], "tool_status");
    assert_eq!(tool["conversation_id"], FIRST_CHAT);
    assert_eq!(tool["interaction"]["interaction_id"], "pending-tool");
    let question = read_json(public, "pending question from second conversation").await;
    assert_eq!(question["type"], "pending_interaction");
    assert_eq!(question["conversation_id"], SECOND_CHAT);
    assert_eq!(
        question["interaction"]["interaction_id"],
        "pending-question"
    );
    assert_eq!(
        read_json(public, "no stale or duplicate replay").await,
        marker
    );
}

#[tokio::test]
async fn production_chat_runtime_dispatches_and_reconnects_on_bridged_door() {
    assert_eq!(
        assert_runtime_door(Door::Bridged).await.session_id,
        FIXTURE_SESSION
    );
}

#[tokio::test]
async fn production_chat_runtime_dispatches_and_reconnects_on_leg_free_door() {
    assert_eq!(
        assert_runtime_door(Door::LegFree).await.session_id,
        FIXTURE_SESSION
    );
}

async fn assert_runtime_door(mode: Door) -> LiveConversation {
    let chat = runtime();
    let mut door = ChatDoor::start(mode, Some(Arc::clone(&chat))).await;
    let ids = [FIRST_CHAT, SECOND_CHAT, STALE_CHAT];
    let (mut public, mut leg) = door.open(false, &ids).await;
    assert_pending(&mut public, leg.as_mut()).await;

    // Each fresh transport issues connection 1 to the first admitted socket.
    let connection = WsConnectionId::new(1);
    public
        .send(Message::text(
            json!({"type": "heartbeat", "conversation_id": FIRST_CHAT}).to_string(),
        ))
        .await;
    within("heartbeat binds to the shared runtime", async {
        while chat.connection_conversation_id(connection).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(
        chat.connection_conversation_id(connection).as_deref(),
        Some(FIRST_CHAT)
    );
    public.send(Message::Close(None)).await;
    within("disconnect removes the shared runtime binding", async {
        while chat.connection_conversation_id(connection).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let (mut confined, mut leg) = door.open(true, &[]).await;
    assert_queue_drained(&mut confined, leg.as_mut()).await;
    confined.send(Message::Close(None)).await;

    let (mut reconnected, mut leg) = door.open(false, &ids).await;
    assert_pending(&mut reconnected, leg.as_mut()).await;
    door.bridge.shutdown(1).await;
    chat.conversation(FIRST_CHAT)
        .expect("closed sockets leave the live conversation intact")
}

#[tokio::test]
async fn absent_production_chat_runtime_never_claims_a_chat_frame() {
    for mode in [Door::Bridged, Door::LegFree] {
        let mut door = ChatDoor::start(mode, None).await;
        let (mut public, mut leg) = door.open(false, &[]).await;
        assert_queue_drained(&mut public, leg.as_mut()).await;
        let frame =
            Message::text(json!({"type": "heartbeat", "conversation_id": FIRST_CHAT}).to_string());
        public.send(frame.clone()).await;
        if let Some(leg) = &mut leg {
            assert_eq!(leg.next("Python owns unclaimed heartbeat").await, frame);
        } else {
            let refusal = read_json(&mut public, "unbound native chat refusal").await;
            assert_eq!(refusal["type"], "error");
            assert_eq!(refusal["message"], "Unknown message type: heartbeat");
        }
        door.bridge.shutdown(1).await;
    }
}
