//! Bounded Telegram inline keyboards and callback-query normalization, a port of
//! `src/gobby/communications/telegram_callbacks.py`. Behavior lands with the GREEN order.

use serde_json::{Number, Value};

use crate::adapter::InboundMessage;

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

/// The button a consumed token stood for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackSelection {
    pub session_id: Option<String>,
    pub value: String,
    pub action: Option<String>,
    pub project_id: Option<String>,
    pub source_id: Option<String>,
}

/// Outcome of resolving one callback token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackResolution {
    Selected(CallbackSelection),
    Expired,
    Invalid,
}

/// Opaque callback tokens for delivered keyboards, in memory, oldest evicted first.
#[derive(Debug, Default)]
pub struct TelegramCallbackRegistry;

impl TelegramCallbackRegistry {
    pub fn new() -> Self {
        Self
    }

    pub fn with_limits(_max_entries: usize, _tokens: TokenSource) -> Result<Self, CallbackError> {
        Ok(Self)
    }

    pub fn register_keyboard(
        &mut self,
        _keyboard: &Value,
        _ttl_seconds: &Value,
        _scope: &KeyboardScope<'_>,
    ) -> Result<Value, CallbackError> {
        Ok(Value::Null)
    }

    pub fn bind_keyboard(&mut self, _markup: &Value, _message_id: &str) {}

    pub fn discard_keyboard(&mut self, _markup: &Value) {}

    pub fn resolve(
        &mut self,
        _callback_data: &str,
        _chat_id: &str,
        _thread_id: Option<&str>,
        _message_id: Option<&str>,
    ) -> CallbackResolution {
        CallbackResolution::Invalid
    }
}

/// Normalize a Telegram callback query into a session-routable inbound message.
pub fn telegram_callback_message(
    _payload: &Value,
    _registry: &mut TelegramCallbackRegistry,
) -> Option<InboundMessage> {
    None
}

/// The keyboard generation a callback token was issued for (0 when untagged).
pub fn callback_generation(_callback_data: &str) -> u64 {
    0
}

/// Check a keyboard's lifetime in seconds.
pub fn bounded_callback_ttl(_value: &Value) -> Result<u64, CallbackError> {
    Ok(0)
}
