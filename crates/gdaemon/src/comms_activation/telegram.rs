//! Dependencies for the dormant native Telegram chat action.

use std::sync::Arc;

use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::inbound::InboundCall;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsSender;
use uuid::Uuid;

/// Looks up the chat authority for an admitted Telegram sender.
pub trait TelegramChatPolicy: Send + Sync {
    fn caller<'a>(
        &'a self,
        channel: Uuid,
        sender: &'a str,
        conversation: &'a str,
    ) -> InboundCall<'a, Option<Caller>>;
}

/// The trusted policy, chat runtime and response sink supplied by the owner.
pub struct TelegramChatInputs {
    pub policy: Arc<dyn TelegramChatPolicy>,
    pub runtime: Arc<ChatRuntime>,
    pub output: Arc<dyn WsSender>,
}
