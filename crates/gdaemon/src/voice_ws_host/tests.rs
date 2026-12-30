use std::sync::Arc;

use chrono::Utc;
use gobby_chat::ws_heartbeat::LiveConversation;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::json;

use super::*;

struct Sink;

impl WsSender for Sink {
    fn send(&self, _frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

fn socket(id: u64) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(id),
        caller: Caller::Browser {
            user_id: "reader".into(),
        },
        sender: Arc::new(Sink),
    }
}

const CHAT: &str = "conversation";
const SESSION: &str = "stored-session";
const OTHER_CHAT: &str = "other-conversation";

async fn bound_chat() -> (ChatRuntime, WsConnection) {
    let chat = ChatRuntime::default();
    let connection = socket(1);
    for (id, session_id) in [(CHAT, SESSION), (OTHER_CHAT, "other-stored-session")] {
        chat.register_conversation(
            id.into(),
            LiveConversation {
                project_id: "project".into(),
                session_id: session_id.into(),
                last_activity: Utc::now(),
            },
        );
    }
    chat.handle(&connection, "heartbeat", json!({ "conversation_id": CHAT }))
        .await
        .expect("heartbeat");
    (chat, connection)
}

#[tokio::test]
async fn voice_uses_the_session_resolved_by_chat_ingress() {
    let (chat, connection) = bound_chat().await;
    let expected = VoiceTarget {
        conversation_id: CHAT.into(),
        session_id: SESSION.into(),
        attached_session_id: None,
    };
    assert_eq!(
        resolve_chat_target(&chat, &connection, Some(CHAT)),
        Some(expected)
    );
    assert_eq!(
        resolve_chat_target(&chat, &connection, None)
            .expect("verified connection binding")
            .session_id,
        SESSION
    );
}

#[tokio::test]
async fn voice_payload_cannot_replace_or_create_a_chat_binding() {
    let (chat, connection) = bound_chat().await;
    assert!(resolve_chat_target(&chat, &connection, Some(OTHER_CHAT)).is_none());
    assert!(resolve_chat_target(&chat, &connection, Some(SESSION)).is_none());
    assert!(resolve_chat_target(&chat, &socket(2), Some(CHAT)).is_none());
}
