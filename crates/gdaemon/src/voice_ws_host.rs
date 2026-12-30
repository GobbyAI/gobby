use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::family::websocket::WsConnection;
use gobby_voice::ws::VoiceTarget;

fn resolve_chat_target(
    _chat: &ChatRuntime,
    _connection: &WsConnection,
    _requested: Option<&str>,
) -> Option<VoiceTarget> {
    None
}

#[cfg(test)]
mod tests;
