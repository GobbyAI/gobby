use gobby_chat::ws_heartbeat::{ChatRuntime, caller_permits};
use gobby_core::family::websocket::{WsClaimPort, WsConnection, WsHandlerError};
use gobby_voice::ws::{VoiceDestination, VoiceTarget};
use serde_json::json;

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
    ingress: &dyn WsClaimPort,
    connection: &WsConnection,
    target: &VoiceTarget,
    destination: VoiceDestination<'_>,
    request_id: &str,
    text: &str,
) -> Result<(), WsHandlerError> {
    let (message_type, frame) = match destination {
        VoiceDestination::Conversation { project_id } => {
            let mut frame = json!({
                "type": "chat_message",
                "conversation_id": target.conversation_id,
                "session_id": target.session_id,
                "request_id": request_id,
                "content": text,
            });
            if let Some(project_id) = project_id {
                frame["project_id"] = json!(project_id);
            }
            ("chat_message", frame)
        }
        VoiceDestination::AttachedSession { session_id } => (
            "send_to_cli_session",
            json!({
                "type": "send_to_cli_session",
                "session_id": session_id,
                "client_message_id": request_id,
                "content": text,
            }),
        ),
    };
    ingress.handle(connection, message_type, frame).await
}

#[cfg(test)]
mod tests;
