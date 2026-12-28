//! Bounded Telegram inline keyboards and callback-query normalization, a port of
//! `src/gobby/communications/telegram_callbacks.py`. Nothing calls it yet.
//!
//! The markup [`TelegramCallbackRegistry::register_keyboard`] returns carries live tokens,
//! and a resolved [`InboundMessage`] carries the button's value: log neither.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Number, Value, json};
use tokio::time::Instant;

use crate::adapter::{InboundMessage, PlatformIdentity};
use crate::telegram_decisions::RETRY_ANSWER_ACTION;
use crate::telegram_formatting::py_strip;

const CALLBACK_PREFIX: &str = "gobby:";
/// Telegram's limit on a button's callback data.
const MAX_CALLBACK_DATA_BYTES: usize = 64;
const DEFAULT_MAX_ENTRIES: usize = 2048;
const TOKEN_ATTEMPTS: usize = 10;

/// Why a keyboard was refused. Each text is Python's; none carries a token or a button value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallbackError {
    #[error("Telegram callback max_entries must be positive")]
    MaxEntries,
    #[error("Telegram callback {0} must be a non-empty string")]
    EmptyString(&'static str),
    #[error("Telegram callback_ttl_seconds must be an integer")]
    TtlNotInteger,
    #[error("Telegram callback_ttl_seconds must be between 1 and 3600 (got {0})")]
    TtlOutOfRange(Number),
    #[error("Telegram inline_keyboard must contain at least one row")]
    NoRows,
    #[error("Telegram inline_keyboard supports at most 8 rows")]
    TooManyRows,
    #[error("Telegram inline_keyboard rows must be non-empty lists")]
    BadRow,
    #[error("Telegram inline_keyboard supports at most 8 buttons per row")]
    RowTooLong,
    #[error("Telegram inline_keyboard buttons must be objects")]
    BadButton,
    #[error("Telegram button text supports at most 64 characters")]
    TextTooLong,
    #[error("Telegram button values support at most 1024 bytes")]
    ValueTooLong,
    #[error("Telegram inline_keyboard supports at most 32 total buttons")]
    TooManyButtons,
    #[error("Telegram inline_keyboard exceeds the callback registry capacity")]
    Capacity,
    #[error("Telegram callback token exceeds the 64-byte platform limit")]
    TokenTooLong,
    #[error("Could not allocate a unique Telegram callback token")]
    TokenAllocation,
    /// The system random source failed. Python's `secrets` raises `OSError` here.
    #[error("the system random source is unavailable")]
    RandomUnavailable,
}

/// Makes one opaque token per call.
pub type TokenSource = Box<dyn FnMut() -> Result<String, CallbackError> + Send>;

/// Who a keyboard belongs to and where it is shown.
#[derive(Debug, Clone, Default)]
pub struct KeyboardScope<'a> {
    pub session_id: Option<&'a str>,
    pub chat_id: &'a str,
    pub thread_id: Option<&'a str>,
    pub action: Option<&'a str>,
    pub project_id: Option<&'a str>,
    /// Nonzero generations are carried in each token, so a click on a replaced keyboard
    /// stays recognizable after its token has left the registry.
    pub generation: u64,
    /// The stored message that owns the keyboard.
    pub source_id: Option<&'a str>,
}

/// The button a consumed token stood for. Its Debug output leaves the value out.
#[derive(Clone, PartialEq, Eq)]
pub struct CallbackSelection {
    pub session_id: Option<String>,
    pub value: String,
    pub action: Option<String>,
    pub project_id: Option<String>,
    pub source_id: Option<String>,
}

impl fmt::Debug for CallbackSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallbackSelection")
            .field("session_id", &self.session_id)
            .field("action", &self.action)
            .field("project_id", &self.project_id)
            .field("source_id", &self.source_id)
            .finish_non_exhaustive()
    }
}

/// Outcome of resolving one callback token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackResolution {
    Selected(CallbackSelection),
    Expired,
    Invalid,
}

struct CallbackEntry {
    token: String,
    selection: CallbackSelection,
    chat_id: String,
    thread_id: Option<String>,
    expires_at: Instant,
    /// The message the keyboard was delivered on; `None` until delivery is confirmed.
    message_id: Option<String>,
    native_binding: Option<Arc<()>>,
}

/// Opaque callback tokens for delivered keyboards, in memory, oldest evicted first.
pub struct TelegramCallbackRegistry {
    max_entries: usize,
    tokens: TokenSource,
    /// In registration order.
    entries: VecDeque<CallbackEntry>,
}

impl fmt::Debug for TelegramCallbackRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramCallbackRegistry")
            .field("entries", &self.entries.len())
            .field("max_entries", &self.max_entries)
            .finish_non_exhaustive()
    }
}

impl Default for TelegramCallbackRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TelegramCallbackRegistry {
    pub fn new() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            tokens: Box::new(random_token),
            entries: VecDeque::new(),
        }
    }

    pub fn with_limits(max_entries: usize, tokens: TokenSource) -> Result<Self, CallbackError> {
        if max_entries == 0 {
            return Err(CallbackError::MaxEntries);
        }
        Ok(Self {
            max_entries,
            tokens,
            entries: VecDeque::new(),
        })
    }

    /// Validate a keyboard and replace its button values with opaque callback tokens.
    /// Returns Telegram's `reply_markup`.
    pub fn register_keyboard(
        &mut self,
        keyboard: &Value,
        ttl_seconds: &Value,
        scope: &KeyboardScope<'_>,
    ) -> Result<Value, CallbackError> {
        let session_id = match scope.session_id {
            None if scope.action == Some("agent_target") => None,
            session_id => Some(required_string(session_id, "session_id")?),
        };
        let chat_id = required_string(Some(scope.chat_id), "chat_id")?;
        let ttl = Duration::from_secs(bounded_callback_ttl(ttl_seconds)?);
        let rows = normalized_keyboard(keyboard)?;
        if rows.iter().map(Vec::len).sum::<usize>() > self.max_entries {
            return Err(CallbackError::Capacity);
        }
        let now = Instant::now();
        self.entries.retain(|entry| entry.expires_at > now);

        let mut telegram_rows = Vec::with_capacity(rows.len());
        for row in rows {
            let mut telegram_row = Vec::with_capacity(row.len());
            for (text, value) in row {
                let token = self.new_token(scope.generation)?;
                let callback_data = format!("{CALLBACK_PREFIX}{token}");
                if callback_data.len() > MAX_CALLBACK_DATA_BYTES {
                    return Err(CallbackError::TokenTooLong);
                }
                self.entries.push_back(CallbackEntry {
                    token,
                    selection: CallbackSelection {
                        session_id: session_id.map(str::to_owned),
                        value: value.to_owned(),
                        action: scope.action.map(str::to_owned),
                        project_id: scope.project_id.map(str::to_owned),
                        source_id: scope.source_id.map(str::to_owned),
                    },
                    chat_id: chat_id.to_owned(),
                    thread_id: scope.thread_id.map(str::to_owned),
                    expires_at: now + ttl,
                    message_id: None,
                    native_binding: None,
                });
                if self.entries.len() > self.max_entries {
                    self.entries.pop_front();
                }
                telegram_row.push(json!({"text": text, "callback_data": callback_data}));
            }
            telegram_rows.push(Value::from(telegram_row));
        }
        Ok(json!({"inline_keyboard": telegram_rows}))
    }

    /// Pin a delivered keyboard's tokens to the message that carries them.
    pub fn bind_keyboard(&mut self, markup: &Value, message_id: &str) {
        let tokens: HashSet<_> = keyboard_tokens(markup).collect();
        let chats: HashSet<_> = self
            .entries
            .iter()
            .filter(|entry| tokens.contains(entry.token.as_str()))
            .map(|entry| entry.chat_id.clone())
            .collect();
        for entry in &mut self.entries {
            if tokens.contains(entry.token.as_str()) {
                entry.message_id = Some(message_id.to_owned());
                entry.native_binding = Some(Arc::new(()));
            } else if entry.message_id.as_deref() == Some(message_id)
                && chats.contains(&entry.chat_id)
            {
                entry.native_binding = None;
            }
        }
    }

    pub(crate) fn inspect_native(
        &self,
        origin: &crate::telegram_adapter::CallbackOrigin<'_>,
        channel_id: uuid::Uuid,
    ) -> Option<(crate::telegram_adapter::CallbackCandidate, Arc<()>)> {
        let token = origin.data.strip_prefix(CALLBACK_PREFIX)?;
        let message_id = origin.message_id.as_ref()?;
        let topic_id = origin.native_topic()?;
        let entry = self.entries.iter().find(|entry| {
            entry.token == token
                && entry.expires_at > Instant::now()
                && entry.chat_id == origin.chat_id
                && entry.message_id.as_ref() == Some(message_id)
                && entry.thread_id == origin.thread_id
        })?;
        let action = entry.selection.action.clone();
        let session_id = match entry.selection.session_id.as_deref() {
            Some(session) => Some(session.parse().ok()?),
            None if action.as_deref() == Some("agent_target") => None,
            None => return None,
        };
        Some((
            crate::telegram_adapter::CallbackCandidate {
                channel_id,
                sender_id: origin.user_id.clone(),
                chat_id: origin.chat_id.clone(),
                message_id: message_id.clone(),
                topic_id,
                session_id,
                action,
                source_id: Some(entry.selection.source_id.as_deref()?.parse().ok()?),
                keyboard_generation: callback_generation(origin.data),
            },
            entry.native_binding.clone()?,
        ))
    }

    /// Selects an admitted button and uses it up, except a decision's or its Retry answer's.
    /// Those keep their token until it expires, so a press whose check or storage failed, or
    /// that was refused, leaves the button working. The stored state and generation are what
    /// stop a second answer.
    pub(crate) fn select_native(&mut self, binding: &Arc<()>) -> Option<CallbackSelection> {
        let index = self.entries.iter().position(|entry| {
            entry.expires_at > Instant::now()
                && entry
                    .native_binding
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, binding))
        })?;
        let selection = &self.entries[index].selection;
        if matches!(
            selection.action.as_deref(),
            None | Some(RETRY_ANSWER_ACTION)
        ) {
            return Some(selection.clone());
        }
        self.entries.remove(index).map(|entry| entry.selection)
    }

    /// Forget a keyboard that was never delivered.
    pub fn discard_keyboard(&mut self, markup: &Value) {
        for token in keyboard_tokens(markup) {
            self.entries.retain(|entry| entry.token != token);
        }
    }

    /// Authenticate, scope and consume one callback token.
    ///
    /// Telegram lets a client send any callback data from any message, so a token only
    /// resolves from the message its keyboard was delivered on.
    pub fn resolve(
        &mut self,
        callback_data: &str,
        chat_id: &str,
        thread_id: Option<&str>,
        message_id: Option<&str>,
    ) -> CallbackResolution {
        let Some(index) = callback_data
            .strip_prefix(CALLBACK_PREFIX)
            .and_then(|token| self.entries.iter().position(|entry| entry.token == token))
        else {
            return CallbackResolution::Invalid;
        };
        let entry = &self.entries[index];
        if entry.expires_at <= Instant::now() {
            self.entries.remove(index);
            return CallbackResolution::Expired;
        }
        if entry.chat_id != chat_id
            || entry.thread_id.as_deref() != thread_id
            || entry.message_id.is_none()
            || entry.message_id.as_deref() != message_id
        {
            return CallbackResolution::Invalid;
        }
        self.entries
            .remove(index)
            .map_or(CallbackResolution::Invalid, |entry| {
                CallbackResolution::Selected(entry.selection)
            })
    }

    fn new_token(&mut self, generation: u64) -> Result<String, CallbackError> {
        for _ in 0..TOKEN_ATTEMPTS {
            let mut token = (self.tokens)()?;
            if generation != 0 {
                token = format!("{generation}.{token}");
            }
            if !token.is_empty() && self.entries.iter().all(|entry| entry.token != token) {
                return Ok(token);
            }
        }
        Err(CallbackError::TokenAllocation)
    }
}

/// Normalize a Telegram callback query into a session-routable inbound message. The
/// keyboard's session travels in `metadata.callback_session_id`.
pub fn telegram_callback_message(
    payload: &Value,
    registry: &mut TelegramCallbackRegistry,
) -> Option<InboundMessage> {
    let origin = crate::telegram_adapter::CallbackOrigin::parse(payload)?;
    let resolution = registry.resolve(
        origin.data,
        &origin.chat_id,
        origin.thread_id.as_deref(),
        origin.message_id.as_deref(),
    );
    Some(callback_message(payload, origin, resolution))
}

pub(crate) fn callback_message(
    payload: &Value,
    origin: crate::telegram_adapter::CallbackOrigin<'_>,
    resolution: CallbackResolution,
) -> InboundMessage {
    let crate::telegram_adapter::CallbackOrigin {
        callback_id,
        from_user,
        chat,
        chat_id,
        user_id,
        thread_id,
        message_id: source_message_id,
        data: callback_data,
        ..
    } = origin;
    let username = from_user.get("username");
    let external_username = username
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(&user_id)
        .to_owned();
    let (status, selection) = match resolution {
        CallbackResolution::Selected(selection) => ("ok", Some(selection)),
        CallbackResolution::Expired => ("expired", None),
        CallbackResolution::Invalid => ("invalid", None),
    };

    let mut metadata = Map::new();
    let mut set = |key: &str, value: Value| {
        metadata.insert(key.to_owned(), value);
    };
    set("chat_id", json!(chat_id));
    set("platform_channel_id", json!(chat_id));
    set(
        "conversation_type",
        json!(
            chat.get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        ),
    );
    set("mentioned", json!(true));
    set(
        "conversation_reference",
        json!({"conversation_id": chat_id}),
    );
    set("telegram_update_id", json!(payload.get("update_id")));
    set("telegram_callback_query_id", json!(callback_id));
    set("callback_status", json!(status));
    set(
        "callback_generation",
        json!(callback_generation(callback_data)),
    );
    set("user_id", json!(user_id));
    set("username", json!(username));
    set("external_username", json!(external_username));
    if let Some(thread_id) = &thread_id {
        set("message_thread_id", json!(thread_id));
        set("is_topic_message", json!(true));
    }
    let mut content = String::new();
    if let Some(selection) = selection {
        set("callback_value", json!(selection.value));
        for (key, value) in [
            ("callback_session_id", selection.session_id),
            ("callback_action", selection.action),
            ("callback_project_id", selection.project_id),
            ("callback_source_id", selection.source_id),
        ] {
            if let Some(value) = value {
                set(key, json!(value));
            }
        }
        content = selection.value;
    }
    if let Some(source_message_id) = source_message_id {
        set("callback_source_message_id", json!(source_message_id));
    }
    InboundMessage {
        content,
        content_type: "callback".to_owned(),
        platform_message_id: Some(format!("callback:{callback_id}")),
        platform_thread_id: thread_id,
        platform_destination: chat_id,
        sender: Some(PlatformIdentity {
            platform_user_id: user_id,
            display_name: Some(external_username),
        }),
        attachments: Vec::new(),
        metadata,
    }
}

/// The keyboard generation a callback token was issued for (0 when untagged). A tag that
/// is not plain ASCII digits, or exceeds `u64`, counts as untagged.
pub fn callback_generation(callback_data: &str) -> u64 {
    callback_data
        .strip_prefix(CALLBACK_PREFIX)
        .and_then(|token| token.split_once('.'))
        .filter(|(tag, _)| tag.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|(tag, _)| tag.parse().ok())
        .unwrap_or(0)
}

/// Check a keyboard's lifetime in seconds.
pub fn bounded_callback_ttl(value: &Value) -> Result<u64, CallbackError> {
    let number = value
        .as_number()
        .filter(|number| number.is_i64() || number.is_u64())
        .ok_or(CallbackError::TtlNotInteger)?;
    number
        .as_u64()
        .filter(|seconds| (1..=3600).contains(seconds))
        .ok_or_else(|| CallbackError::TtlOutOfRange(number.clone()))
}

/// 18 random bytes as URL-safe text, as Python's `secrets.token_urlsafe(18)` makes.
fn random_token() -> Result<String, CallbackError> {
    let mut bytes = [0_u8; 18];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| CallbackError::RandomUnavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn normalized_keyboard(keyboard: &Value) -> Result<Vec<Vec<(&str, &str)>>, CallbackError> {
    let rows = keyboard
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or(CallbackError::NoRows)?;
    if rows.len() > 8 {
        return Err(CallbackError::TooManyRows);
    }
    let mut normalized = Vec::with_capacity(rows.len());
    for row in rows {
        let buttons = row
            .as_array()
            .filter(|buttons| !buttons.is_empty())
            .ok_or(CallbackError::BadRow)?;
        if buttons.len() > 8 {
            return Err(CallbackError::RowTooLong);
        }
        normalized.push(
            buttons
                .iter()
                .map(normalized_button)
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    if normalized.iter().map(Vec::len).sum::<usize>() > 32 {
        return Err(CallbackError::TooManyButtons);
    }
    Ok(normalized)
}

fn normalized_button(button: &Value) -> Result<(&str, &str), CallbackError> {
    let button = button.as_object().ok_or(CallbackError::BadButton)?;
    let field = |key| button.get(key).and_then(Value::as_str);
    let text = required_string(field("text"), "button text")?;
    let value = required_string(field("value"), "button value")?;
    if text.chars().count() > 64 {
        return Err(CallbackError::TextTooLong);
    }
    if value.len() > 1024 {
        return Err(CallbackError::ValueTooLong);
    }
    Ok((text, value))
}

/// The registry tokens a `reply_markup` carries.
fn keyboard_tokens(markup: &Value) -> impl Iterator<Item = &str> {
    markup
        .get("inline_keyboard")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|button| button.get("callback_data")?.as_str())
        .filter_map(|data| data.strip_prefix(CALLBACK_PREFIX))
}

fn required_string<'a>(
    value: Option<&'a str>,
    name: &'static str,
) -> Result<&'a str, CallbackError> {
    value
        .map(py_strip)
        .filter(|value| !value.is_empty())
        .ok_or(CallbackError::EmptyString(name))
}

/// A string or integer platform ID as text; anything else is refused.
pub(crate) fn platform_identifier(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(py_strip(text).to_owned()).filter(|text| !text.is_empty()),
        Value::Number(number) if number.is_i64() || number.is_u64() => Some(number.to_string()),
        _ => None,
    }
}
