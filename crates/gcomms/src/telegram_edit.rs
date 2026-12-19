//! In-place edit of a stored Telegram message, a port of `TelegramAdapter.edit_message` and
//! `edit_stored_message` in `src/gobby/communications/adapters/telegram.py`. Nothing calls it
//! yet.
//!
//! The steps run in an order that keeps a clickable button on a recorded chunk throughout.
//! Added chunks go out without buttons, and the recorder stores every chunk id before any
//! existing chunk changes. The chunk texts are then edited in order, so the new keyboard is
//! published last, on the final chunk, next to the full new text. When the new keyboard moves
//! to an added chunk, the chunk that held the old one shows recovery buttons until then; a
//! recovery button never answers, so a click on it republishes the stored decision. The
//! recovery buttons are cleared and surplus chunks are deleted only after that. A chunk that
//! Telegram will not delete stays tracked, because it may still carry buttons.
//!
//! # Errors
//!
//! [`EditError::NotApplied`] means the edit definitely failed before any existing chunk
//! changed: Telegram refused a call with a status or `ok: false`, or the recorder failed.
//! The same refusal after a chunk changed is [`EditError::Other`]. A transport failure is
//! always [`EditError::Other`], because Telegram may have applied a call it never
//! acknowledged. Telegram's "message is not modified" refusal counts as success only for a
//! chunk edited without buttons. No error text holds the Bot API URL or the bot token, and
//! a recorder failure is a fixed text, never the store's.
//!
//! Log lines carry chunk ids and the kind of failure, never the text, the buttons, their
//! callback data or the token.

use crate::telegram_adapter::TelegramAdapter;
use crate::telegram_decisions::{EditError, StoredEdit};

/// What the edit answers until it is ported.
const NOT_PORTED: &str = "the Telegram in-place edit is not ported yet";

impl TelegramAdapter {
    /// Rewrites every chunk of a stored message in place (Python's `edit_stored_message`).
    ///
    /// The stored `platform_message_ids` seed the chunks when their first id is the stored
    /// root, so a multi-chunk message is rewritten whole even after a restart. New buttons
    /// are issued for `edit.callback_generation` and owned by the stored message.
    pub async fn edit_stored_message(&self, edit: StoredEdit<'_>) -> Result<(), EditError> {
        let _ = edit;
        Err(EditError::Other(NOT_PORTED.to_owned()))
    }
}
