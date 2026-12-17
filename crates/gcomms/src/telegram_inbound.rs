//! Inbound Telegram update normalization, a port of
//! `src/gobby/communications/adapters/telegram_inbound.py`. Behavior lands with the GREEN
//! order.

use serde_json::Value;

use crate::adapter::InboundMessage;
use crate::telegram_callbacks::TelegramCallbackRegistry;

/// The bot's own account, for spotting messages addressed to it.
#[derive(Debug, Clone, Copy, Default)]
pub struct TelegramBot<'a> {
    pub username: Option<&'a str>,
    pub user_id: Option<&'a str>,
}

/// Normalize one Telegram update. An update holds at most one message.
pub fn parse_telegram_update(
    _payload: &Value,
    _bot: TelegramBot<'_>,
    _callbacks: &mut TelegramCallbackRegistry,
) -> Option<InboundMessage> {
    None
}

/// Normalize the body of a Telegram webhook; a body that is not JSON holds no message.
pub fn parse_telegram_webhook(
    _body: &[u8],
    _bot: TelegramBot<'_>,
    _callbacks: &mut TelegramCallbackRegistry,
) -> Option<InboundMessage> {
    None
}
