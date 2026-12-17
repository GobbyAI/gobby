//! The responder's slash commands (`src/gobby/communications/commands.py`).

use serde_json::Value;

/// A fresh Telegram `BotCommand` list for `setMyCommands`.
pub fn telegram_bot_commands() -> Value {
    Value::Array(Vec::new())
}
