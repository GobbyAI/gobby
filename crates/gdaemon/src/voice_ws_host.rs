use gobby_chat::ws_heartbeat::{ChatRuntime, caller_permits};
use gobby_core::family::websocket::WsConnection;
use gobby_voice::ws::VoiceTarget;

fn resolve_chat_target(
    chat: &ChatRuntime,
    connection: &WsConnection,
    requested: Option<&str>,
) -> Option<VoiceTarget> {
    let (conversation_id, bound_project) = chat.connection_conversation(connection.id)?;
    if requested.is_some_and(|id| id != conversation_id) {
        return None;
    }
    let conversation = chat.conversation(&conversation_id)?;
    if conversation.project_id != bound_project
        || !caller_permits(
            &connection.caller,
            Some(&conversation.project_id),
            Some(&conversation.session_id),
        )
    {
        return None;
    }
    Some(VoiceTarget {
        conversation_id,
        session_id: conversation.session_id,
        attached_session_id: None,
    })
}

#[cfg(test)]
mod tests;
