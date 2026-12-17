//! The responder's slash commands (`src/gobby/communications/commands.py`).

use serde_json::{Value, json};

/// Each command the responder answers, with its description, in menu order.
pub const RESPONDER_COMMANDS: [(&str, &str); 6] = [
    ("new", "Start a new conversation"),
    ("reset", "Reset the current conversation"),
    ("stop", "Stop the active response"),
    ("status", "Show responder provider and model"),
    ("agent", "Choose the active agent"),
    ("help", "Show available commands"),
];

/// A fresh Telegram `BotCommand` list for `setMyCommands`.
pub fn telegram_bot_commands() -> Value {
    RESPONDER_COMMANDS
        .iter()
        .map(|(command, description)| json!({"command": command, "description": description}))
        .collect()
}
