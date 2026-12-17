//! Who may reach a channel, and how it receives messages: the pure decisions of
//! `telegram_access.py`, `group_policy.py`, `inbound_mode.py` and `operator_routing.py` in
//! `src/gobby/communications/`. Nothing calls them yet, and the rules themselves are not
//! written: every function refuses.

use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::adapter::{ChannelAdapter, InboundMessage};
use crate::model::ChannelConfig;

/// Whether a message may reach its channel, and whether the responder should answer it.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupDecision {
    pub sender_id: Option<String>,
    /// `None` where Python falls back to the stored message's session or own ID, which an
    /// inbound message does not have yet.
    pub conversation_id: Option<String>,
    pub is_group: bool,
    /// The settings for every group (`*`), overridden by those for this one.
    pub group_config: Map<String, Value>,
    pub authorized: bool,
    pub should_respond: bool,
    pub reason: String,
}

/// Whether the message belongs to a Telegram direct conversation.
pub fn is_telegram_dm(_channel: &ChannelConfig, _message: &InboundMessage) -> bool {
    false
}

/// The sender of a Telegram direct message.
pub fn telegram_dm_sender<'a>(
    _channel: &ChannelConfig,
    _message: &'a InboundMessage,
) -> Option<&'a str> {
    None
}

/// The senders that a channel's `allow_from` names. `*` stands for everyone.
pub fn allowed_senders(_config: &Map<String, Value>) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Whether the text is exactly Telegram's enrollment command, `/start` or `/start@bot`.
pub fn is_deliberate_start(_content: &str) -> bool {
    false
}

/// Whether the enrolled operator sent this in a direct conversation.
pub fn is_operator_dm(_channel: &ChannelConfig, _message: &InboundMessage) -> bool {
    false
}

/// Whether the adapter polls for messages instead of receiving webhooks.
pub fn should_poll(_adapter: &dyn ChannelAdapter, _webhook_base_url: &str) -> bool {
    false
}

/// The channel as its adapter should see it: for Telegram, the daemon's webhook URL replaces
/// the one stored with the channel, and is absent when the adapter polls.
pub fn channel_for_adapter<'a>(
    channel: &'a ChannelConfig,
    _adapter: &dyn ChannelAdapter,
    _webhook_base_url: &str,
) -> Cow<'a, ChannelConfig> {
    Cow::Borrowed(channel)
}

/// Whether a group message is allowed, and whether the responder should answer it.
pub fn evaluate_group_message(
    _config: &Map<String, Value>,
    _message: &InboundMessage,
) -> GroupDecision {
    GroupDecision {
        sender_id: None,
        conversation_id: None,
        is_group: false,
        group_config: Map::new(),
        authorized: false,
        should_respond: false,
        reason: "not_implemented".to_owned(),
    }
}
