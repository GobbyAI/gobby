//! The credential rules of channel changes: which settings are credentials, how an answer
//! masks them, and what a request may do to them.

use std::collections::HashSet;

use gobby_comms::attachments::{TELEGRAM_AGENT_TARGET_STARTS, TELEGRAM_AGENT_TARGETS};
use gobby_comms::channels::ChannelError;
use gobby_comms::model::ChannelConfig;
use gobby_runtime::secret_write::normalize_secret_name;
use serde_json::{Map, Value};

use super::providers::{SECRET, credential_keys, references};

/// What an answer shows in place of a plain credential.
const MASK: &str = "********";
const MASKED: &str = "A masked credential cannot be stored";
const REQUIRED: &str = "This credential is required for the channel";
const CLEARED_AND_SET: &str = "A credential cannot be cleared and set in one request";
const DEFAULT: &str = "This change would start using a default credential";
const REFERENCE: &str = "Give channel credentials through secrets, not as secret references";
const OWN_CREDENTIAL: &str = "This channel type needs its own credentials in secrets";
const NOT_TEXT: &str = "A secret must be a text, a number or a boolean";

fn refused<T>(text: &str) -> Result<T, ChannelError> {
    Err(ChannelError::Refused(text.to_owned()))
}

/// A secret that a request stores for one of the channel's settings.
pub(super) struct GivenSecret {
    pub(super) key: String,
    pub(super) value: String,
}

/// The request's secrets, without the falsy ones, which Python skips too.
pub(super) fn given(secrets: Option<Map<String, Value>>) -> Result<Vec<GivenSecret>, ChannelError> {
    let mut given = Vec::new();
    for (key, value) in secrets.into_iter().flatten() {
        let value = match value {
            Value::Null | Value::Bool(false) => continue,
            Value::Bool(true) => "True".to_owned(),
            Value::Number(number) if number.as_f64() == Some(0.0) => continue,
            Value::Number(number) => number.to_string(),
            Value::String(text) if text.is_empty() => continue,
            Value::String(text) if text == MASK => return refused(MASKED),
            Value::String(text) => text,
            Value::Array(_) | Value::Object(_) => return refused(NOT_TEXT),
        };
        given.push(GivenSecret { key, value });
    }
    Ok(given)
}

/// The channel's configuration with each plain credential masked. A reference stays readable.
pub(super) fn masked(channel: &ChannelConfig) -> Map<String, Value> {
    let mut config = channel.config_json.clone();
    for key in credential_keys(&channel.channel_type) {
        if let Some(value) = config.get_mut(*key)
            && !value.is_null()
            && !value.as_str().is_some_and(|text| text.starts_with(SECRET))
        {
            *value = MASK.into();
        }
    }
    config
}

/// Refuses a mask in the configuration of a new channel.
pub(super) fn refuse_mask(channel: &ChannelConfig) -> Result<(), ChannelError> {
    let mut keys = credential_keys(&channel.channel_type).iter();
    if keys.any(|key| channel.config_json.get(*key).and_then(Value::as_str) == Some(MASK)) {
        return refused(MASKED);
    }
    Ok(())
}

/// Python's `_integration_secret_name`.
pub(super) fn secret_name(channel_type: &str, key: &str, name: &str) -> String {
    let part = |text: &str| -> String {
        let kept = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
        text.chars().map(kept).collect()
    };
    format!("COMMS_{}_{}_{}", part(channel_type), part(key), part(name)).to_ascii_uppercase()
}

/// Points the channel's settings at the secrets this request stores, and answers their names
/// in the same order.
pub(super) fn refer(channel: &mut ChannelConfig, given: &[GivenSecret]) -> Vec<String> {
    given
        .iter()
        .map(|secret| {
            let name = secret_name(&channel.channel_type, &secret.key, &channel.name);
            let reference = format!("{SECRET}{name}");
            if secret.key == "webhook_secret" {
                channel.webhook_secret = Some(reference);
            } else {
                channel
                    .config_json
                    .insert(secret.key.clone(), reference.into());
            }
            name
        })
        .collect()
}

/// Every text in `value`, nested ones included.
fn any_text(value: &Value, test: &mut dyn FnMut(&str) -> bool) -> bool {
    match value {
        Value::String(text) => test(text),
        Value::Array(values) => values.iter().any(|value| any_text(value, test)),
        Value::Object(map) => map.values().any(|value| any_text(value, test)),
        _ => false,
    }
}

/// Refuses an agent's reference to any stored secret: the agent gives credentials as values.
pub(super) fn refuse_references(
    config: &Map<String, Value>,
    given: &[GivenSecret],
) -> Result<(), ChannelError> {
    let mut refers = |text: &str| text.contains(SECRET);
    if config.values().any(|value| any_text(value, &mut refers))
        || given.iter().any(|secret| secret.value.contains(SECRET))
    {
        return refused(REFERENCE);
    }
    Ok(())
}

/// Refuses an agent's channel that would use a secret this call does not store, a default
/// one included.
pub(super) fn own_credentials_only(
    channel: &ChannelConfig,
    stored: &[String],
) -> Result<(), ChannelError> {
    let mut used = references(channel).into_iter();
    if used.all(|(_, name)| stored.iter().any(|stored| stored == name)) {
        Ok(())
    } else {
        refused(OWN_CREDENTIAL)
    }
}

/// Whether the channel refers to one of the normalized secret `names`.
pub(super) fn uses_any(channel: &ChannelConfig, names: &HashSet<String>) -> bool {
    let mut used = |text: &str| {
        text.split(SECRET).skip(1).any(|rest| {
            let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
            names.contains(&normalize_secret_name(&rest[..end.unwrap_or(rest.len())]))
        })
    };
    let config = channel.config_json.values();
    config.into_iter().any(|value| any_text(value, &mut used))
        || channel.webhook_secret.as_deref().is_some_and(used)
}

/// The credentials a channel cannot do without.
fn required(channel_type: &str, config: &Map<String, Value>) -> &'static [&'static str] {
    let oauth = config.get("auth_method").and_then(Value::as_str) == Some("oauth2");
    match (channel_type, oauth) {
        ("telegram", _) => &["bot_token"],
        ("email", false) => &["password"],
        ("email", true) => &[
            "oauth2_client_id",
            "oauth2_client_secret",
            "oauth2_refresh_token",
        ],
        _ => credential_keys(channel_type),
    }
}

/// The configuration after a `PUT`. The sent one replaces the stored one, except that a
/// credential or reference it leaves out, or answers with the mask, keeps its stored value. A
/// blank credential is removed.
pub(super) fn replaced(
    stored: &ChannelConfig,
    mut sent: Map<String, Value>,
    given: &[GivenSecret],
) -> Result<Map<String, Value>, ChannelError> {
    let credentials = credential_keys(&stored.channel_type);
    let mut cleared = Vec::new();
    for key in credentials {
        match sent.get(*key) {
            Some(Value::String(text)) if text == MASK => {
                let Some(value) = stored.config_json.get(*key) else {
                    return refused(MASKED);
                };
                sent.insert((*key).to_owned(), value.clone());
            }
            Some(value) if value.is_null() || value == "" => {
                if given.iter().any(|secret| secret.key == *key) {
                    return refused(CLEARED_AND_SET);
                }
                sent.remove(*key);
                cleared.push(*key);
            }
            _ => {}
        }
    }
    let needed = required(&stored.channel_type, &sent);
    if cleared.iter().any(|key| needed.contains(key)) {
        return refused(REQUIRED);
    }
    for (key, value) in &stored.config_json {
        let kept = credentials.contains(&key.as_str())
            || value.as_str().is_some_and(|text| text.starts_with(SECRET));
        if kept && !sent.contains_key(key) && !cleared.contains(&key.as_str()) {
            sent.insert(key.clone(), value.clone());
        }
    }
    keep_starts(&stored.config_json, &mut sent);
    Ok(sent)
}

/// Keeps the stored transcript start of each target the request leaves alone. The daemon alone
/// writes starts, so one in the request is dropped.
fn keep_starts(stored: &Map<String, Value>, sent: &mut Map<String, Value>) {
    sent.remove(TELEGRAM_AGENT_TARGET_STARTS);
    let target = |config: &Map<String, Value>, conversation: &str| {
        config
            .get(TELEGRAM_AGENT_TARGETS)?
            .get(conversation)
            .cloned()
    };
    let starts = stored.get(TELEGRAM_AGENT_TARGET_STARTS);
    let kept: Map<_, _> = starts
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(conversation, _)| {
            let before = target(stored, conversation);
            before.is_some() && before == target(sent, conversation)
        })
        .map(|(conversation, start)| (conversation.clone(), start.clone()))
        .collect();
    if !kept.is_empty() {
        sent.insert(TELEGRAM_AGENT_TARGET_STARTS.to_owned(), kept.into());
    }
}

/// Refuses an update after which a default secret applies that did not apply before.
pub(super) fn refuse_new_default(
    before: &ChannelConfig,
    after: &ChannelConfig,
) -> Result<(), ChannelError> {
    let used = references(before);
    let mut now = references(after).into_iter();
    let named = |key: &str| {
        key == "webhook_secret" || after.config_json.get(key).is_some_and(Value::is_string)
    };
    if now.any(|reference| !named(reference.0) && !used.contains(&reference)) {
        return refused(DEFAULT);
    }
    Ok(())
}
