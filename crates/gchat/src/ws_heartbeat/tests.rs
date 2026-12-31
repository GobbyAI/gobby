//! The hold-open lane's view of a connection's binding (B1 of the gdaemon pending interaction
//! store): the conversation whatever its project, with an empty one kept distinct from unbound.

use gobby_core::family::websocket::WsConnectionId;
use uuid::Uuid;

use super::{ChatBinding, ChatRuntime, LiveConversation};
use crate::ws_turn::TurnIdentity;

const EMPTY: WsConnectionId = WsConnectionId::new(1);
const NO_PROJECT: WsConnectionId = WsConnectionId::new(2);
const WITH_PROJECT: WsConnectionId = WsConnectionId::new(3);
const UNBOUND: WsConnectionId = WsConnectionId::new(4);

#[test]
fn wake_target_uses_the_durable_session_and_full_live_identity() {
    let runtime = ChatRuntime::default();
    let session = Uuid::from_u128(1);
    let other = Uuid::from_u128(2);
    let conversation = |session: Uuid| LiveConversation {
        project_id: "live-project".into(),
        session_id: session.to_string(),
        last_activity: chrono::Utc::now(),
    };
    runtime.register_conversation(session.to_string(), conversation(other));
    runtime.register_conversation("live-chat".into(), conversation(session));

    assert_eq!(
        runtime.wake_target(session),
        Some(TurnIdentity {
            conversation_id: "live-chat".into(),
            project_id: "live-project".into(),
            session_id: session.to_string(),
        })
    );

    {
        let mut state = runtime.state();
        let (live, _) = state.conversations.get_mut("live-chat").unwrap();
        *live = conversation(other);
    }
    assert_eq!(runtime.wake_target(session), None);
}

#[test]
fn closed_chat_intake_has_no_wake_target() {
    let runtime = ChatRuntime::default();
    let session = Uuid::from_u128(1);
    runtime.register_conversation(
        "live-chat".into(),
        LiveConversation {
            project_id: "live-project".into(),
            session_id: session.to_string(),
            last_activity: chrono::Utc::now(),
        },
    );
    assert!(runtime.wake_target(session).is_some());

    runtime.state().intake_closed.send_replace(true);
    assert_eq!(runtime.wake_target(session), None);
}

#[test]
fn connection_conversation_id_answers_every_binding_and_none_only_when_unbound() {
    let runtime = ChatRuntime::default();
    {
        let mut state = runtime.state();
        for (connection, conversation_id, project_id) in [
            (EMPTY, "", None),
            (NO_PROJECT, "chat-no-project", None),
            (WITH_PROJECT, "chat-with-project", Some("project")),
        ] {
            state.connections.insert(
                connection,
                ChatBinding {
                    conversation_id: conversation_id.to_owned(),
                    project_id: project_id.map(str::to_owned),
                    delivery: None,
                    voice_prefill: false,
                },
            );
        }
    }

    assert_eq!(
        runtime.connection_conversation_id(EMPTY),
        Some(String::new())
    );
    assert_eq!(
        runtime.connection_conversation_id(NO_PROJECT),
        Some("chat-no-project".to_owned())
    );
    assert_eq!(
        runtime.connection_conversation_id(WITH_PROJECT),
        Some("chat-with-project".to_owned())
    );
    assert_eq!(runtime.connection_conversation_id(UNBOUND), None);
    // The project-qualified accessor keeps its own contract.
    assert_eq!(runtime.connection_conversation(NO_PROJECT), None);
}
