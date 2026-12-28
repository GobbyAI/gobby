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
//! Log lines carry chunk ids, the stored message's id and the kind of failure, never the
//! text, the buttons, their callback data, Telegram's reason or the token.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::telegram_adapter::{
    MessageKey, NOT_CONNECTED, PendingKeyboard, TelegramAdapter, py_str, remember_last, truthy,
};
use crate::telegram_callbacks::KeyboardScope;
use crate::telegram_decisions::{ChunkRecorder, EditError, StoredEdit};
use crate::telegram_formatting::{TELEGRAM_MAX_MESSAGE_LENGTH, labeled_chunks};
use crate::telegram_http::{TelegramHttp, TelegramHttpError};

/// What a recovery button carries (Python's `_RECOVERY_CALLBACK_DATA`). No token has it, so
/// a click on it never resolves and republishes the stored decision.
const RECOVERY_CALLBACK_DATA: &str = "gobby:recover";
const NO_ROOT: &str = "Cannot edit a stored Telegram message without its platform ID";
const RECORD_FAILED: &str = "could not record the Telegram message chunks";
const SEND_FAILED: &str = "Telegram sendMessage did not return a message";
const ATTACH_FAILED: &str = "Telegram editMessageReplyMarkup failed";
const MALFORMED_KEYBOARD: &str = "the stored Telegram keyboard cannot be shown as recovery buttons";
const UNKNOWN_REASON: &str = "unknown Telegram API error";
/// Telegram's refusal of an edit that changes nothing (#23292), matched case-insensitively.
const NOT_MODIFIED: &str = "message is not modified";
/// Telegram's refusal to delete a chunk that is already gone.
const ALREADY_GONE: &str = "message to delete not found";

impl TelegramAdapter {
    /// Rewrites every chunk of a stored message in place (Python's `edit_stored_message`).
    ///
    /// The stored `platform_message_ids` seed the chunks when their first id is the stored
    /// root, so a multi-chunk message is rewritten whole even after a restart. New buttons
    /// are issued for `edit.callback_generation` and owned by the stored message.
    pub async fn edit_stored_message(&self, edit: StoredEdit<'_>) -> Result<(), EditError> {
        let root = edit
            .source
            .platform_message_id
            .as_deref()
            .filter(|root| !root.is_empty())
            .ok_or_else(|| EditError::Other(NO_ROOT.to_owned()))?;
        let key: MessageKey = (edit.chat_id.to_owned(), root.to_owned());
        if let Some(overflow) = seeded_overflow(&edit.source.metadata_json, root) {
            let mut state = self.state();
            // Python's plain assignment: a known key keeps its place, a new one goes last.
            match state.overflow_ids.iter().position(|(held, _)| *held == key) {
                Some(at) => {
                    if let Some((_, held)) = state.overflow_ids.get_mut(at) {
                        *held = overflow;
                    }
                }
                None => remember_last(&mut state.overflow_ids, key.clone(), overflow),
            }
        }
        self.edit_message(&edit, key).await
    }

    /// Python's `edit_message` for the stored message at `key`.
    async fn edit_message(&self, edit: &StoredEdit<'_>, key: MessageKey) -> Result<(), EditError> {
        let chunks = labeled_chunks(edit.content, TELEGRAM_MAX_MESSAGE_LENGTH, edit.sender_label)
            .map_err(|error| EditError::Other(error.to_string()))?;
        // Everything the edit needs from the state, taken before the first await.
        let (http, existing_ids, link_preview_options) = {
            let state = self.state();
            let Some(session) = state.session.as_ref() else {
                return Err(EditError::NotApplied(NOT_CONNECTED.to_owned()));
            };
            let mut ids = vec![key.1.clone()];
            if let Some((_, overflow)) = state.overflow_ids.iter().find(|(held, _)| *held == key) {
                ids.extend(overflow.iter().cloned());
            }
            let previews = match state.link_previews.iter().find(|(held, _)| *held == key) {
                Some((_, options)) => options.clone(),
                None => session.link_preview_options.clone(),
            };
            (Arc::clone(&session.http), ids, previews)
        };

        // Until the keyboard is bound, an error or a dropped future discards it.
        let mut pending = PendingKeyboard {
            adapter: self,
            markup: None,
        };
        let mut recovery = None;
        if let Some(keyboard) = edit.inline_keyboard {
            pending.markup = Some(self.register(edit, &key.0, keyboard)?);
            if chunks.len() > existing_ids.len() {
                recovery = recovery_markup(&edit.source.metadata_json)?;
            }
        }

        let calls = Calls {
            adapter: self,
            http: &http,
            chat_id: &key.0,
            message: edit.source.id,
            link_preview_options: link_preview_options.as_ref(),
        };
        let plan = Plan {
            chunks: &chunks,
            existing_ids: &existing_ids,
            reply_markup: pending.markup.as_ref(),
            recovery: recovery.as_ref(),
            recorder: edit.record_chunk_ids,
        };
        let mut target_ids = existing_ids.clone();
        let mut changed = false;
        if let Err(failure) = calls.publish(&plan, &mut target_ids, &mut changed).await {
            return Err(failure.into_edit_error(changed));
        }

        // Python's `finally`: the published keyboard is bound to the final chunk before any
        // cleanup awaits, so a future dropped during cleanup keeps it.
        let last = chunks
            .len()
            .checked_sub(1)
            .and_then(|index| target_ids.get(index))
            .cloned();
        if let Some(last) = last
            && let Some(markup) = pending.markup.take()
        {
            self.state().remember_keyboard(key.clone(), markup, &last);
        }
        drop(pending);

        if recovery.is_some()
            && let Some(old_last) = existing_ids.last()
            && let Err(failure) = calls.set_chunk_markup(old_last, None).await
        {
            tracing::warn!(
                chunk_id = %old_last,
                stored_message = %edit.source.id,
                kind = failure.kind(),
                "Could not clear Telegram recovery buttons"
            );
        }
        let surplus = target_ids.split_off(chunks.len().min(target_ids.len()));
        for chunk_id in surplus {
            // A chunk Telegram will not delete stays tracked: it may still carry buttons.
            if !calls.delete_chunk(&chunk_id).await {
                target_ids.push(chunk_id);
            }
        }
        if target_ids.len() < existing_ids.len()
            && edit
                .record_chunk_ids
                .record(target_ids.clone())
                .await
                .is_err()
        {
            tracing::warn!(
                stored_message = %edit.source.id,
                kind = "store",
                "Could not record the Telegram chunks of a shrunk message"
            );
        }

        let overflow = target_ids
            .get(1..)
            .map(<[String]>::to_vec)
            .unwrap_or_default();
        let mut state = self.state();
        if overflow.is_empty() {
            state.overflow_ids.retain(|(held, _)| *held != key);
        } else {
            remember_last(&mut state.overflow_ids, key, overflow);
        }
        Ok(())
    }

    /// Registers the new keyboard for the stored message at `edit.callback_generation`.
    fn register(
        &self,
        edit: &StoredEdit<'_>,
        chat_id: &str,
        keyboard: &Value,
    ) -> Result<Value, EditError> {
        let source = edit.source;
        let metadata = &source.metadata_json;
        let session_id = source.session_id.map(|id| id.to_string());
        let source_id = source.id.to_string();
        let ttl = metadata
            .get("callback_ttl_seconds")
            .cloned()
            .unwrap_or_else(|| json!(300));
        let scope = KeyboardScope {
            session_id: session_id.as_deref(),
            chat_id,
            thread_id: source.platform_thread_id.as_deref(),
            action: metadata.get("callback_action").and_then(Value::as_str),
            project_id: metadata.get("callback_project_id").and_then(Value::as_str),
            generation: edit.callback_generation,
            source_id: Some(&source_id),
        };
        self.state()
            .callbacks
            .register_keyboard(keyboard, &ttl, &scope)
            .map_err(|error| EditError::Other(error.to_string()))
    }
}

/// The stored chunk ids after the root, when the stored ids start at `root` and go past it
/// (Python's seeding in `edit_stored_message`). Integer ids read as Python's `str` writes them.
fn seeded_overflow(metadata: &Value, root: &str) -> Option<Vec<String>> {
    let (first, rest) = metadata
        .get("platform_message_ids")?
        .as_array()?
        .split_first()?;
    if py_str(first) != root || rest.is_empty() {
        return None;
    }
    Some(rest.iter().map(py_str).collect())
}

/// The stored keyboard's labels on buttons that can never answer it (Python's
/// `_recovery_markup`); `None` without a stored keyboard.
fn recovery_markup(metadata: &Value) -> Result<Option<Value>, EditError> {
    let Some(rows) = metadata
        .get("inline_keyboard")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
    else {
        return Ok(None);
    };
    let malformed = || EditError::Other(MALFORMED_KEYBOARD.to_owned());
    let mut shown = Vec::with_capacity(rows.len());
    for row in rows {
        let mut buttons = Vec::new();
        for button in row.as_array().ok_or_else(malformed)? {
            let button = button.as_object().ok_or_else(malformed)?;
            let text = button.get("text").map(py_str).unwrap_or_default();
            buttons.push(json!({"text": text, "callback_data": RECOVERY_CALLBACK_DATA}));
        }
        shown.push(Value::Array(buttons));
    }
    Ok(Some(json!({"inline_keyboard": shown})))
}

/// Why a step of the edit failed.
enum Failure {
    Http(TelegramHttpError),
    /// Telegram answered `ok: false`, or the recorder failed; the text is fixed or cleaned.
    Declined(String),
}

impl Failure {
    /// The kind of failure, for logs; never Telegram's reason.
    fn kind(&self) -> &'static str {
        match self {
            Self::Http(TelegramHttpError::Status { .. }) => "refused",
            Self::Http(
                TelegramHttpError::Unsent
                | TelegramHttpError::ReadFailed
                | TelegramHttpError::TimedOut
                | TelegramHttpError::Failed,
            ) => "transport",
            Self::Http(TelegramHttpError::NotJson(_) | TelegramHttpError::NotAnObject(_)) => {
                "unreadable"
            }
            Self::Http(TelegramHttpError::Proxy | TelegramHttpError::Client) => "client",
            Self::Declined(_) => "declined",
        }
    }

    /// A definite refusal is `NotApplied` until an existing chunk changed. A transport
    /// failure or an unreadable 2xx answer may have been applied, so it is always `Other`.
    fn into_edit_error(self, changed: bool) -> EditError {
        let definite = |text: String| {
            if changed {
                EditError::Other(text)
            } else {
                EditError::NotApplied(text)
            }
        };
        match self {
            Self::Declined(text) => definite(text),
            Self::Http(error) => {
                let text = error.to_string();
                match error {
                    TelegramHttpError::Status { .. }
                    | TelegramHttpError::Proxy
                    | TelegramHttpError::Client => definite(text),
                    TelegramHttpError::Unsent
                    | TelegramHttpError::ReadFailed
                    | TelegramHttpError::TimedOut
                    | TelegramHttpError::Failed
                    | TelegramHttpError::NotJson(_)
                    | TelegramHttpError::NotAnObject(_) => EditError::Other(text),
                }
            }
        }
    }
}

/// The chunks to publish and what goes on them.
struct Plan<'a> {
    chunks: &'a [String],
    existing_ids: &'a [String],
    reply_markup: Option<&'a Value>,
    recovery: Option<&'a Value>,
    recorder: &'a dyn ChunkRecorder,
}

/// The Bot API calls of one edit, all in one chat.
struct Calls<'a> {
    adapter: &'a TelegramAdapter,
    http: &'a TelegramHttp,
    chat_id: &'a str,
    /// The stored message, named in logs.
    message: Uuid,
    link_preview_options: Option<&'a Map<String, Value>>,
}

impl Calls<'_> {
    /// Sends the added chunks bare, records the chunk ids if they changed, then edits every
    /// chunk in order with the new keyboard last. `changed` turns true once an existing
    /// chunk's edit returned.
    async fn publish(
        &self,
        plan: &Plan<'_>,
        target_ids: &mut Vec<String>,
        changed: &mut bool,
    ) -> Result<(), Failure> {
        for chunk in plan.chunks.iter().skip(plan.existing_ids.len()) {
            let chunk_id = self.send_chunk(chunk).await?;
            target_ids.push(chunk_id);
        }
        if target_ids.as_slice() != plan.existing_ids {
            plan.recorder
                .record(target_ids.clone())
                .await
                .map_err(|_| Failure::Declined(RECORD_FAILED.to_owned()))?;
        }
        let last = plan.chunks.len().checked_sub(1);
        for (index, (chunk, chunk_id)) in plan.chunks.iter().zip(target_ids.iter()).enumerate() {
            let markup = if Some(index) == last {
                plan.reply_markup
            } else if index + 1 == plan.existing_ids.len() {
                plan.recovery
            } else {
                None
            };
            if index < plan.existing_ids.len() {
                self.edit_chunk(chunk_id, chunk, markup).await?;
                *changed = true;
            } else if let Some(markup) = markup {
                self.set_chunk_markup(chunk_id, Some(markup)).await?;
            }
        }
        Ok(())
    }

    /// Every edit call names no message id, so a reset connection is not retried.
    async fn post(
        &self,
        method: &str,
        payload: &Value,
    ) -> Result<Map<String, Value>, TelegramHttpError> {
        self.http
            .post_json(method, payload, None, &|wait| {
                self.adapter.rate_limited(wait)
            })
            .await
    }

    /// Sends an added chunk without buttons; answers its message id.
    async fn send_chunk(&self, text: &str) -> Result<String, Failure> {
        let mut payload = json!({"chat_id": self.chat_id, "text": text, "parse_mode": "HTML"});
        if let Some(options) = self.link_preview_options {
            payload["link_preview_options"] = Value::Object(options.clone());
        }
        let answer = self
            .post("sendMessage", &payload)
            .await
            .map_err(Failure::Http)?;
        if !answer.get("ok").is_some_and(truthy) {
            return Err(Failure::Declined(SEND_FAILED.to_owned()));
        }
        answer
            .get("result")
            .and_then(|result| result.get("message_id"))
            .filter(|id| !id.is_null())
            .map(py_str)
            .ok_or_else(|| Failure::Declined(SEND_FAILED.to_owned()))
    }

    /// Python's `_edit_chunk`.
    async fn edit_chunk(
        &self,
        message_id: &str,
        text: &str,
        markup: Option<&Value>,
    ) -> Result<(), Failure> {
        let mut payload = json!({
            "chat_id": self.chat_id,
            "message_id": message_id,
            "text": text,
            "parse_mode": "HTML",
        });
        if let Some(options) = self.link_preview_options {
            payload["link_preview_options"] = Value::Object(options.clone());
        }
        if let Some(markup) = markup {
            payload["reply_markup"] = markup.clone();
        }
        let answer = match self.post("editMessageText", &payload).await {
            Ok(answer) => answer,
            Err(TelegramHttpError::Status { description, .. })
                if markup.is_none() && mentions(&description, NOT_MODIFIED) =>
            {
                return Ok(());
            }
            Err(error) => return Err(Failure::Http(error)),
        };
        if !answer.get("ok").is_some_and(truthy) {
            let description = answer
                .get("description")
                .map_or_else(|| UNKNOWN_REASON.to_owned(), py_str);
            return Err(Failure::Declined(format!(
                "Telegram editMessageText failed: {}",
                self.http.clean_description(&description)
            )));
        }
        Ok(())
    }

    /// Python's `_set_chunk_markup`; `None` clears the chunk's buttons.
    async fn set_chunk_markup(
        &self,
        message_id: &str,
        markup: Option<&Value>,
    ) -> Result<(), Failure> {
        let mut payload = json!({"chat_id": self.chat_id, "message_id": message_id});
        if let Some(markup) = markup {
            payload["reply_markup"] = markup.clone();
        }
        let answer = self
            .post("editMessageReplyMarkup", &payload)
            .await
            .map_err(Failure::Http)?;
        if !answer.get("ok").is_some_and(truthy) {
            return Err(Failure::Declined(ATTACH_FAILED.to_owned()));
        }
        Ok(())
    }

    /// Python's `_delete_chunk`: whether the chunk is gone. A chunk Telegram reports as
    /// already gone counts as deleted, with a refusal status too.
    async fn delete_chunk(&self, message_id: &str) -> bool {
        let payload = json!({"chat_id": self.chat_id, "message_id": message_id});
        let failure = match self.post("deleteMessage", &payload).await {
            Ok(answer) => {
                let description = answer.get("description").map(py_str).unwrap_or_default();
                if answer.get("ok").is_some_and(truthy) || mentions(&description, ALREADY_GONE) {
                    return true;
                }
                Failure::Declined(String::new())
            }
            Err(TelegramHttpError::Status { description, .. })
                if mentions(&description, ALREADY_GONE) =>
            {
                return true;
            }
            Err(error) => Failure::Http(error),
        };
        tracing::warn!(
            chunk_id = %message_id,
            stored_message = %self.message,
            kind = failure.kind(),
            "Could not delete a Telegram chunk"
        );
        false
    }
}

/// Whether Telegram's `description` holds `phrase`, ignoring case (Python's `casefold`).
fn mentions(description: &str, phrase: &str) -> bool {
    description.to_lowercase().contains(phrase)
}
