use gobby_chat::ws_heartbeat::{ChatRuntime, caller_permits};
use gobby_core::family::websocket::{WsClaimPort, WsConnection, WsHandlerError};
use gobby_voice::ws::{VoiceDestination, VoiceTarget};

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

async fn forward_transcript(
    _ingress: &dyn WsClaimPort,
    _connection: &WsConnection,
    _target: &VoiceTarget,
    _destination: VoiceDestination<'_>,
    _request_id: &str,
    _text: &str,
) -> Result<(), WsHandlerError> {
    Ok(())
}

#[cfg(test)]
mod tests;
