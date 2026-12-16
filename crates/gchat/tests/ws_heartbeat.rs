use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{TimeDelta, Utc};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_core::admission::{AgentClaims, Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsDisconnectReason, WsFrame, WsLifecyclePort,
    WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const CONVERSATION: &str = "chat-ws-idle";
const PROJECT: &str = "10000000-0000-4000-8000-000000000001";
const SESSION: &str = "10000000-0000-4000-8000-000000000002";
const OTHER_PROJECT: &str = "10000000-0000-4000-8000-000000000003";
const OTHER_SESSION: &str = "10000000-0000-4000-8000-000000000004";

#[derive(Default)]
struct Output(AtomicUsize);

impl WsSender for Output {
    fn send(&self, _frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }
}

fn connection(id: u64, caller: Caller) -> (WsConnection, Arc<Output>) {
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(id),
        caller,
        sender: output.clone(),
    };
    (connection, output)
}

fn live_conversation() -> LiveConversation {
    LiveConversation {
        project_id: PROJECT.to_owned(),
        session_id: SESSION.to_owned(),
        last_activity: Utc::now() - TimeDelta::minutes(5),
    }
}

fn confined(project_id: &str, session_id: Option<&str>) -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: "20000000-0000-4000-8000-000000000001".into(),
        project_id: project_id.into(),
        session_id: session_id.map(str::to_owned),
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn agent_claims(project_id: &str, session_id: &str) -> AgentClaims {
    AgentClaims {
        kind: "session".into(),
        session_id: session_id.into(),
        project_id: project_id.into(),
        machine_id: "20000000-0000-4000-8000-000000000002".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}

async fn heartbeat(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| claim.message_type == "heartbeat")
        .expect("an exact heartbeat claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("heartbeat dispatch completed");
}

#[tokio::test]
async fn heartbeat_refreshes_a_live_conversation_and_binds_the_connection() {
    let runtime = ChatRuntime::default();
    let live = live_conversation();
    let before = live.last_activity;
    runtime.register_conversation(CONVERSATION.into(), live);
    let (connection, output) = connection(1, Caller::BreakGlass);

    heartbeat(
        &runtime,
        &connection,
        json!({"type": "heartbeat", "conversation_id": CONVERSATION}),
    )
    .await;

    let after = runtime
        .conversation(CONVERSATION)
        .expect("live conversation");
    assert!(after.last_activity > before, "heartbeat refreshed activity");
    assert_eq!(
        runtime.connection_conversation(connection.id),
        Some((CONVERSATION.into(), PROJECT.into()))
    );
    // The recorded heartbeat emits no inline frame after connection establishment.
    assert_eq!(output.0.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn missing_unknown_and_malformed_conversations_are_silent_no_ops() {
    let runtime = ChatRuntime::default();
    let live = live_conversation();
    runtime.register_conversation(CONVERSATION.into(), live.clone());
    let (connection, output) = connection(1, Caller::BreakGlass);

    for frame in [
        json!({"type": "heartbeat"}),
        json!({"type": "heartbeat", "conversation_id": "unknown"}),
        json!({"type": "heartbeat", "conversation_id": [CONVERSATION]}),
    ] {
        heartbeat(&runtime, &connection, frame).await;
    }

    assert_eq!(runtime.conversation(CONVERSATION), Some(live));
    assert_eq!(runtime.conversation("unknown"), None);
    assert_eq!(runtime.connection_conversation(connection.id), None);
    assert_eq!(output.0.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn confined_heartbeat_cannot_refresh_a_conversation_in_another_project() {
    let runtime = ChatRuntime::default();
    let live = live_conversation();
    runtime.register_conversation(CONVERSATION.into(), live.clone());
    // Python checks frame selectors before dispatch, then refreshes by conversation ID.
    // Native chat also checks the stored project for confined cookies and agent tokens.
    for (id, caller) in [
        (1, confined(OTHER_PROJECT, None)),
        (2, Caller::Agent(agent_claims(OTHER_PROJECT, SESSION))),
    ] {
        let (connection, output) = connection(id, caller);
        heartbeat(
            &runtime,
            &connection,
            json!({"type": "heartbeat", "conversation_id": CONVERSATION}),
        )
        .await;

        assert_eq!(runtime.conversation(CONVERSATION).as_ref(), Some(&live));
        assert_eq!(runtime.connection_conversation(connection.id), None);
        assert_eq!(output.0.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn heartbeat_requires_a_current_caller_with_matching_stored_session_scope() {
    let runtime = ChatRuntime::default();
    let live = live_conversation();
    runtime.register_conversation(OTHER_SESSION.into(), live.clone());
    // The frame's conversation selector matches the grant. Python's heartbeat does not
    // compare the session behind that conversation with the grant. Native chat checks both.
    for (id, caller) in [
        (1, confined(PROJECT, Some(OTHER_SESSION))),
        (2, Caller::Agent(agent_claims(PROJECT, OTHER_SESSION))),
        (3, Caller::AgentRenewal(agent_claims(PROJECT, SESSION))),
    ] {
        let (connection, output) = connection(id, caller);
        heartbeat(
            &runtime,
            &connection,
            json!({"type": "heartbeat", "conversation_id": OTHER_SESSION}),
        )
        .await;

        assert_eq!(runtime.conversation(OTHER_SESSION).as_ref(), Some(&live));
        assert_eq!(runtime.connection_conversation(connection.id), None);
        assert_eq!(output.0.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn disconnect_releases_only_that_connections_binding() {
    let runtime = ChatRuntime::default();
    runtime.register_conversation(SESSION.into(), live_conversation());
    let (first, first_output) = connection(1, confined(PROJECT, Some(SESSION)));
    let (second, second_output) = connection(2, Caller::Agent(agent_claims(PROJECT, SESSION)));
    for socket in [&first, &second] {
        heartbeat(
            &runtime,
            socket,
            json!({"type": "heartbeat", "conversation_id": SESSION}),
        )
        .await;
        assert_eq!(
            runtime.connection_conversation(socket.id),
            Some((SESSION.into(), PROJECT.into()))
        );
    }

    runtime
        .disconnected(&first, WsDisconnectReason::SocketClose)
        .await
        .expect("disconnect completed");

    assert_eq!(runtime.connection_conversation(first.id), None);
    assert_eq!(
        runtime.connection_conversation(second.id),
        Some((SESSION.into(), PROJECT.into()))
    );
    assert!(runtime.conversation(SESSION).is_some());
    assert_eq!(first_output.0.load(Ordering::Relaxed), 0);
    assert_eq!(second_output.0.load(Ordering::Relaxed), 0);
}
