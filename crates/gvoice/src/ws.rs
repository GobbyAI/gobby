//! The dormant Voice WebSocket port.

use gobby_core::family::websocket::{WsClaim, WsClaimPort, WsConnection, WsHandlerError};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

/// The session and conversation resolved by the connection's admission owner.
pub struct VoiceTarget {
    /// The canonical conversation ID.
    pub conversation_id: String,
    /// The session whose speech state Voice may access.
    pub session_id: String,
}

/// The connection owner and the Voice operations available in this composition.
pub trait VoiceWsHost: Send + Sync {
    /// Resolve a conversation using the verified connection's ownership.
    fn resolve(&self, connection: &WsConnection, conversation: Option<&str>)
    -> Option<VoiceTarget>;

    /// Read current Voice status for the requested intent without warming up.
    fn status(
        &self,
        want_stt: Option<bool>,
        want_tts: Option<bool>,
    ) -> serde_json::Map<String, Value>;

    /// Request idempotent warmup for the selected capabilities.
    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>);

    /// Submit transcribed text through the connection owner's admitted ingress.
    fn submit_transcript<'a>(
        &'a self,
        connection: &'a WsConnection,
        target: &'a VoiceTarget,
        request_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>>;
}

/// Builds a dormant claim port. The front door does not register it here.
pub struct VoiceWs;

impl VoiceWs {
    /// Construct Voice's WebSocket handler with a trusted host and optional STT service.
    pub fn new(
        _host: std::sync::Arc<dyn VoiceWsHost>,
        _attached: std::sync::Arc<crate::attached::AttachedSpeech>,
        _service: Option<crate::VoiceService>,
    ) -> Self {
        Self
    }
}

impl WsClaimPort for VoiceWs {
    fn claims(&self) -> &'static [WsClaim] {
        &[]
    }

    fn handle<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _message_type: &'static str,
        _frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async { Ok(()) })
    }
}
