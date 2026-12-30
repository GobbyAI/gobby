use std::sync::{Arc, Mutex};

use chrono::Utc;
use gobby_chat::ws_heartbeat::LiveConversation;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsClaim, WsConnectionId, WsFrame, WsSendRefused, WsSender};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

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

#[derive(Default)]
struct Ingress {
    calls: Mutex<Vec<(WsConnectionId, &'static str, Value)>>,
    refuse: bool,
}

impl WsClaimPort for Ingress {
    fn claims(&self) -> &'static [WsClaim] {
        &[]
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("ingress log")
                .push((connection.id, message_type, frame));
            if self.refuse {
                return Err(WsHandlerError);
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn voice_submits_exactly_one_chat_message_to_the_resolved_conversation() {
    let (chat, connection) = bound_chat().await;
    let target = resolve_chat_target(&chat, &connection, Some(CHAT)).expect("bound target");
    let ingress = Ingress::default();
    forward_transcript(
        &ingress,
        &connection,
        &target,
        VoiceDestination::Conversation {
            project_id: Some("project"),
        },
        "voice-request",
        "scripted transcript",
    )
    .await
    .expect("forwarded");
    assert_eq!(
        *ingress.calls.lock().expect("ingress log"),
        [(
            connection.id,
            "chat_message",
            json!({
                "type": "chat_message",
                "conversation_id": CHAT,
                "session_id": SESSION,
                "project_id": "project",
                "request_id": "voice-request",
                "content": "scripted transcript",
            }),
        )]
    );
}

#[tokio::test]
async fn voice_sends_the_cli_request_once_and_preserves_an_ingress_refusal() {
    let (chat, connection) = bound_chat().await;
    let target = resolve_chat_target(&chat, &connection, Some(CHAT)).expect("bound target");
    let ingress = Ingress {
        refuse: true,
        ..Ingress::default()
    };
    assert!(
        forward_transcript(
            &ingress,
            &connection,
            &target,
            VoiceDestination::AttachedSession {
                session_id: "requested-terminal",
            },
            "voice-request",
            "scripted transcript",
        )
        .await
        .is_err()
    );
    assert_eq!(
        *ingress.calls.lock().expect("ingress log"),
        [(
            connection.id,
            "send_to_cli_session",
            json!({
                "type": "send_to_cli_session",
                "session_id": "requested-terminal",
                "client_message_id": "voice-request",
                "content": "scripted transcript",
            }),
        )]
    );
}
