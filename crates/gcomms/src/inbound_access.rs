//! Who may reach a channel, and how it receives messages: the pure decisions of
//! `telegram_access.py`, `group_policy.py`, `inbound_mode.py` and `operator_routing.py` in
//! `src/gobby/communications/`. Nothing calls them yet.

use std::borrow::Cow;
use std::collections::BTreeSet;

use gobby_core::casefold::casefold;
use serde_json::{Map, Value};

use crate::adapter::{ChannelAdapter, InboundMessage};
use crate::model::ChannelConfig;
use crate::telegram_formatting::{py_isspace, py_strip};

const DIRECT_CONVERSATIONS: [&str; 4] = ["direct", "dm", "im", "private"];
const GROUP_CONVERSATIONS: [&str; 5] = ["channel", "group", "mpim", "room", "supergroup"];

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
pub fn is_telegram_dm(channel: &ChannelConfig, message: &InboundMessage) -> bool {
    channel.channel_type == "telegram"
        && message
            .metadata
            .get("conversation_type")
            .and_then(Value::as_str)
            .is_some_and(|kind| DIRECT_CONVERSATIONS.contains(&kind))
}

/// The sender of a Telegram direct message.
pub fn telegram_dm_sender<'a>(
    channel: &ChannelConfig,
    message: &'a InboundMessage,
) -> Option<&'a str> {
    if !is_telegram_dm(channel, message) {
        return None;
    }
    platform_sender(message)
        .map(py_strip)
        .filter(|sender| !sender.is_empty())
}

/// The senders that a channel's `allow_from` names. `*` stands for everyone.
pub fn allowed_senders(config: &Map<String, Value>) -> BTreeSet<String> {
    id_set(config.get("allow_from"))
}

/// Whether the text is exactly Telegram's enrollment command, `/start` or `/start@bot`.
pub fn is_deliberate_start(content: &str) -> bool {
    py_strip(content).strip_prefix('/').is_some_and(|command| {
        let name = command.split_once('@').map_or(command, |(name, _)| name);
        !command.contains(py_isspace) && casefold(name) == "start"
    })
}

/// Whether the enrolled operator sent this in a direct conversation.
pub fn is_operator_dm(channel: &ChannelConfig, message: &InboundMessage) -> bool {
    let sender = match message.metadata.get("external_user_id") {
        Some(id) => id.as_str(),
        None => platform_sender(message),
    };
    is_telegram_dm(channel, message)
        && sender.is_some_and(|sender| operator_sender(channel).as_deref() == Some(sender))
}

/// The channel's operator: its only allowed sender, when it names an operator project.
pub(crate) fn operator_sender(channel: &ChannelConfig) -> Option<String> {
    let project = channel.config_json.get("operator_project_id")?.as_str()?;
    let mut senders = allowed_senders(&channel.config_json);
    (channel.channel_type == "telegram" && !project.is_empty() && senders.len() == 1)
        .then(|| senders.pop_first())
        .flatten()
}

/// Whether the adapter polls for messages instead of receiving webhooks.
pub fn should_poll(adapter: &dyn ChannelAdapter, webhook_base_url: &str) -> bool {
    adapter.supports_polling() && (!adapter.supports_webhooks() || webhook_base_url.is_empty())
}

/// The channel as its adapter should see it: for Telegram, the daemon's webhook URL replaces
/// the one stored with the channel, and is absent when the adapter polls.
pub fn channel_for_adapter<'a>(
    channel: &'a ChannelConfig,
    adapter: &dyn ChannelAdapter,
    webhook_base_url: &str,
) -> Cow<'a, ChannelConfig> {
    if channel.channel_type != "telegram" {
        return Cow::Borrowed(channel);
    }
    let mut channel = channel.clone();
    if adapter.supports_webhooks() && !webhook_base_url.is_empty() {
        channel
            .config_json
            .insert("webhook_base_url".to_owned(), webhook_base_url.into());
    } else {
        channel.config_json.remove("webhook_base_url");
    }
    Cow::Owned(channel)
}

/// Whether a group message is allowed, and whether the responder should answer it.
pub fn evaluate_group_message(
    config: &Map<String, Value>,
    message: &InboundMessage,
) -> GroupDecision {
    let conversation_id = conversation_id(&message.metadata);
    let decide = |group_config, authorized, should_respond, reason: &str| GroupDecision {
        sender_id: sender_id(message),
        conversation_id: conversation_id.clone(),
        is_group: true,
        group_config,
        authorized,
        should_respond,
        reason: reason.to_owned(),
    };
    if !is_group(&message.metadata) {
        return GroupDecision {
            is_group: false,
            ..decide(Map::new(), true, true, "not_group")
        };
    }

    let groups = config.get("groups").and_then(Value::as_object);
    let settings = |id: &str| groups.and_then(|groups| groups.get(id));
    let own = conversation_id.as_deref().and_then(settings);
    let configured = own.is_some() || settings("*").is_some();
    let mut group_config = Map::new();
    for layer in [settings("*"), own].into_iter().flatten() {
        group_config.extend(layer.as_object().cloned().unwrap_or_default());
    }
    // A setting of the group wins even when its value is unusable.
    let setting = |name| group_config.get(name).or_else(|| config.get(name));

    let policy = match setting("group_policy") {
        None => "allowlist".to_owned(),
        Some(policy) => policy.as_str().map_or("disabled".to_owned(), casefold),
    };
    let allow_listed = policy == "allowlist";
    let denial = if !allow_listed && policy != "open" {
        Some(format!("group_policy_{policy}"))
    } else if !configured && groups.is_some_and(|groups| !groups.is_empty()) {
        Some("group_not_configured".to_owned())
    } else if !configured && allow_listed {
        Some("group_not_allowlisted".to_owned())
    } else if allow_listed && {
        let allowed = id_set(setting("allow_from"));
        !sender_id(message).is_some_and(|sender| allowed.contains(&sender) || allowed.contains("*"))
    } {
        Some("sender_not_allowlisted".to_owned())
    } else {
        None
    };
    if let Some(reason) = denial {
        return decide(group_config, false, false, &reason);
    }

    let require_mention = setting("require_mention")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let should_respond = !require_mention || is_mentioned(&message.metadata);
    let reason = if should_respond {
        "wake"
    } else {
        "mention_required"
    };
    decide(group_config, true, should_respond, reason)
}

fn platform_sender(message: &InboundMessage) -> Option<&str> {
    message
        .sender
        .as_ref()
        .map(|sender| sender.platform_user_id.as_str())
}

fn sender_id(message: &InboundMessage) -> Option<String> {
    match message.metadata.get("external_user_id") {
        Some(id) => id_text(id),
        None => platform_sender(message).map(str::to_owned),
    }
}

fn conversation_id(metadata: &Map<String, Value>) -> Option<String> {
    [
        metadata.get("platform_channel_id"),
        metadata.get("chat_id"),
        metadata
            .get("conversation_reference")
            .and_then(|reference| reference.get("conversation_id")),
    ]
    .into_iter()
    .flatten()
    .filter_map(id_text)
    .find(|id| !id.is_empty())
}

fn is_group(metadata: &Map<String, Value>) -> bool {
    if let Some(is_group) = metadata.get("is_group").and_then(Value::as_bool) {
        return is_group;
    }
    ["conversation_type", "chat_type", "channel_type"]
        .into_iter()
        .filter_map(|key| metadata.get(key)?.as_str())
        .map(casefold)
        .find_map(|kind| {
            let kind = kind.as_str();
            let group = GROUP_CONVERSATIONS.contains(&kind);
            (group || DIRECT_CONVERSATIONS.contains(&kind)).then_some(group)
        })
        .unwrap_or(false)
}

fn is_mentioned(metadata: &Map<String, Value>) -> bool {
    ["mentioned", "is_mentioned"]
        .into_iter()
        .find_map(|key| metadata.get(key)?.as_bool())
        .unwrap_or(false)
}

/// Text or a whole number, as Python's `str()` writes it.
fn id_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) if !number.is_f64() => Some(number.to_string()),
        _ => None,
    }
}

fn id_set(value: Option<&Value>) -> BTreeSet<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(id_text)
        .collect()
}
