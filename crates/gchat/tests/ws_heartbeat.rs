use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{TimeDelta, Utc};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const CONVERSATION: &str = "chat-ws-idle";
const PROJECT: &str = "10000000-0000-4000-8000-000000000001";
const SESSION: &str = "10000000-0000-4000-8000-000000000002";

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
