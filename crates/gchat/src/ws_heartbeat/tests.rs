//! The hold-open lane's view of a connection's binding (B1 of the gdaemon pending interaction
//! store): the conversation whatever its project, with an empty one kept distinct from unbound.

use gobby_core::family::websocket::WsConnectionId;

use super::{ChatBinding, ChatRuntime};

const EMPTY: WsConnectionId = WsConnectionId::new(1);
const NO_PROJECT: WsConnectionId = WsConnectionId::new(2);
const WITH_PROJECT: WsConnectionId = WsConnectionId::new(3);
const UNBOUND: WsConnectionId = WsConnectionId::new(4);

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
