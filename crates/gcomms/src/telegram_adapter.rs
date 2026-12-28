//! The Telegram adapter (`src/gobby/communications/adapters/telegram.py`): connect, poll or
//! read a pushed update, acknowledge it and send text. Nothing calls it yet.
//!
//! No value here has `Debug`: the state holds the bot token's client and the webhook secret.
//! No log line carries a URL, the token, the configuration or Telegram's raw reason.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::adapter::{
    AdapterCall, AdapterError, ChannelAdapter, FetchedAttachment, InboundAttachment,
    InboundDelivery, InboundMessage, OutboundAttachment, OutboundMessage, RateLimitReporter,
    RateLimitSink, SecretLookup,
};
use crate::commands::telegram_bot_commands;
use crate::model::ChannelConfig;
use crate::platform_http::MAX_RETRY_WAIT;
use crate::telegram_attachments;
use crate::telegram_callbacks::{KeyboardScope, TelegramCallbackRegistry};
use crate::telegram_decisions::{EditError, StoredEdit};
use crate::telegram_formatting::{TELEGRAM_MAX_MESSAGE_LENGTH, labeled_chunks, py_strip};
use crate::telegram_http::{TelegramHttp, TelegramHttpError};
use crate::telegram_inbound::{TelegramBot, parse_telegram_update};
use crate::telegram_link_previews::{normalize_link_preview_options, resolve_link_preview_options};
use crate::telegram_proxy::resolve_telegram_proxy_url;
use crate::webhook::verify_telegram;

mod callback_admission;
pub(crate) use callback_admission::CallbackOrigin;
pub use callback_admission::{CallbackAdmission, CallbackCandidate, CallbackGrant};

/// Where every Telegram Bot API call goes.
pub use crate::telegram_http::TELEGRAM_API_ROOT;

const ALLOWED_UPDATES: [&str; 4] = [
    "message",
    "message_reaction",
    "message_reaction_count",
    "callback_query",
];
/// How long Telegram holds a long poll open, and how long the call may take in all.
const LONG_POLL_SECONDS: u64 = 30;
const LONG_POLL_LIMIT: Duration = Duration::from_secs(35);
/// The most messages whose keyboard, overflow chunks or link preview options are
/// remembered, each (Python's `_MAX_TRACKED_EDIT_STATE`).
const MAX_TRACKED_EDIT_STATE: usize = 1_024;
const SECRET_PREFIX: &str = "$secret:";
pub(crate) const NOT_CONNECTED: &str = "Telegram adapter is not connected";

/// Stores configuration values the adapter changes, such as the poll offset (Python's
/// `_update_channel_config`).
pub trait ChannelConfigWriter: Send + Sync {
    /// Merges `values` into the stored configuration of channel `channel_id`.
    fn update<'a>(
        &'a self,
        channel_id: Uuid,
        values: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>>;
}

/// What a successful connect set up.
pub(crate) struct Session {
    pub(crate) http: Arc<TelegramHttp>,
    channel_id: Uuid,
    callback_mode: CallbackMode,
    bot_username: Option<String>,
    bot_user_id: Option<String>,
    /// The channel's webhook secret with any `$secret:` reference resolved.
    webhook_secret: Option<String>,
    pub(crate) link_preview_options: Option<Map<String, Value>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallbackMode {
    Legacy,
    Native,
}

/// The poll offset as a contiguous watermark (Python's `_advance_acknowledged_offset`).
#[derive(Default)]
struct Offsets {
    offset: i64,
    persisted: i64,
    /// The last poll's update ids, in poll order, not yet passed by the offset.
    pending: VecDeque<i64>,
    acknowledged: HashSet<i64>,
}

impl Offsets {
    fn advance(&mut self) {
        while let Some(&head) = self.pending.front() {
            if !self.acknowledged.remove(&head) {
                break;
            }
            self.offset = self.offset.max(head.saturating_add(1));
            self.pending.pop_front();
        }
    }

    /// The offset to store, when it moved since the last store.
    fn unsaved(&self) -> Option<i64> {
        (self.offset != self.persisted).then_some(self.offset)
    }
}

/// A sent message's `(chat, root message)` key (Python's `message_key`).
pub(crate) type MessageKey = (String, String);

pub(crate) struct State {
    pub(crate) session: Option<Session>,
    offsets: Offsets,
    pub(crate) callbacks: TelegramCallbackRegistry,
    /// The keyboard last sent on each `(chat, root message)`, oldest first.
    keyboards: VecDeque<(MessageKey, Value)>,
    /// The chunk ids after the root of each multi-chunk `(chat, root message)`, least
    /// recently written first (Python's `_edit_overflow_ids`).
    pub(crate) overflow_ids: VecDeque<(MessageKey, Vec<String>)>,
    /// The link preview options of each `(chat, root message)` sent with options other than
    /// the channel's, least recently written first; `None` is a message sent with none
    /// (Python's `_message_link_preview_options`).
    pub(crate) link_previews: VecDeque<(MessageKey, Option<Map<String, Value>>)>,
}

impl State {
    pub(crate) fn remember_keyboard(
        &mut self,
        key: (String, String),
        markup: Value,
        message_id: &str,
    ) {
        self.callbacks.bind_keyboard(&markup, message_id);
        if let Some(at) = self.keyboards.iter().position(|(held, _)| *held == key)
            && let Some((_, previous)) = self.keyboards.remove(at)
        {
            self.callbacks.discard_keyboard(&previous);
        }
        self.keyboards.push_back((key, markup));
        if self.keyboards.len() > MAX_TRACKED_EDIT_STATE
            && let Some((_, oldest)) = self.keyboards.pop_front()
        {
            self.callbacks.discard_keyboard(&oldest);
        }
    }
}

/// One configured Telegram channel.
pub struct TelegramAdapter {
    api_root: String,
    writer: Arc<dyn ChannelConfigWriter>,
    callback_admission: Option<Arc<dyn CallbackAdmission>>,
    rate_limit: RateLimitReporter,
    state: Mutex<State>,
}

impl TelegramAdapter {
    pub fn new(writer: Arc<dyn ChannelConfigWriter>) -> Self {
        Self::with_api_root(TELEGRAM_API_ROOT, writer)
    }

    /// An adapter that calls `api_root` in place of Telegram, for tests. Channel
    /// configuration cannot choose it.
    #[doc(hidden)]
    pub fn with_api_root(api_root: &str, writer: Arc<dyn ChannelConfigWriter>) -> Self {
        Self {
            api_root: api_root.to_owned(),
            writer,
            callback_admission: None,
            rate_limit: RateLimitReporter::default(),
            state: Mutex::new(State {
                session: None,
                offsets: Offsets::default(),
                callbacks: TelegramCallbackRegistry::new(),
                keyboards: VecDeque::new(),
                overflow_ids: VecDeque::new(),
                link_previews: VecDeque::new(),
            }),
        }
    }

    /// Requires the trusted native policy before consuming a callback entry.
    pub fn with_callback_admission(mut self, admission: Arc<dyn CallbackAdmission>) -> Self {
        self.callback_admission = Some(admission);
        self
    }

    /// The state. No caller holds it across an `.await`.
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A registered keyboard not yet bound to a sent message; dropping it discards the
/// keyboard's callback entries, so a failed or cancelled send leaves none behind.
pub(crate) struct PendingKeyboard<'a> {
    pub(crate) adapter: &'a TelegramAdapter,
    pub(crate) markup: Option<Value>,
}

impl Drop for PendingKeyboard<'_> {
    fn drop(&mut self) {
        if let Some(markup) = self.markup.take() {
            self.adapter.state().callbacks.discard_keyboard(&markup);
        }
    }
}

impl TelegramAdapter {
    pub(crate) fn http(&self) -> Result<Arc<TelegramHttp>, AdapterError> {
        self.state()
            .session
            .as_ref()
            .map(|session| Arc::clone(&session.http))
            .ok_or_else(|| AdapterError::Platform(NOT_CONNECTED.to_owned()))
    }

    async fn open(
        &self,
        channel: &ChannelConfig,
        secrets: &dyn SecretLookup,
        callback_mode: CallbackMode,
    ) -> Result<(), AdapterError> {
        let webhook_secret = resolve_webhook_setting(channel.webhook_secret.as_deref(), secrets)?;
        let config = &channel.config_json;
        let token = match config.get("bot_token") {
            Some(Value::String(reference)) if !reference.is_empty() => {
                resolve_reference(reference, secrets)
            }
            Some(value) if truthy(value) => {
                return Err(config_error("Telegram bot_token must be a string"));
            }
            _ => {
                return Err(config_error(
                    "Telegram bot_token not found in channel config",
                ));
            }
        }
        .filter(|token| !token.is_empty())
        .ok_or_else(|| config_error("Could not resolve Telegram bot token"))?;

        let poll_offset = match config.get("poll_offset") {
            None => 0,
            Some(Value::Number(number)) => number
                .as_i64()
                .filter(|offset| *offset >= 0)
                .ok_or_else(poll_offset_error)?,
            Some(_) => return Err(poll_offset_error()),
        };
        let link_preview_options = normalize_link_preview_options(
            config.get("link_preview_options").unwrap_or(&Value::Null),
            "Telegram channel link_preview_options",
        )
        .map_err(|error| AdapterError::Config(error.to_string()))?;
        let proxy = resolve_telegram_proxy_url(config.get("proxy_url"), secrets)
            .map_err(|error| AdapterError::Config(error.to_string()))?;
        let http = Arc::new(
            TelegramHttp::new(&self.api_root, &token, proxy.as_deref()).map_err(http_error)?,
        );

        let me = http.call_once("getMe", None).await.map_err(http_error)?;
        let (bot_username, bot_user_id) = bot_identity(me.get("result"));

        let commands = json!({"commands": telegram_bot_commands()});
        match http.call_once("setMyCommands", Some(&commands)).await {
            Ok(answer) if answer.get("ok") == Some(&Value::Bool(true)) => {
                tracing::info!("Synchronized Telegram bot commands");
            }
            Ok(answer) => {
                let description = match answer.get("description") {
                    Some(description) => http.clean_description(&py_str(description)),
                    None => "unknown Telegram API error".to_owned(),
                };
                tracing::warn!(%description, "Failed to synchronize Telegram bot commands");
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to synchronize Telegram bot commands");
            }
        }

        match config.get("webhook_base_url") {
            Some(Value::String(base)) if !base.is_empty() => {
                let mut payload = json!({
                    "url": format!(
                        "{}/api/comms/webhooks/{}",
                        base.trim_end_matches('/'),
                        channel.name
                    ),
                    "allowed_updates": ALLOWED_UPDATES,
                });
                if let Some(secret) = &webhook_secret {
                    payload["secret_token"] = json!(secret);
                }
                // Telegram's reason could echo the secret just sent: forward the status only.
                http.call_once("setWebhook", Some(&payload))
                    .await
                    .map_err(|error| http_error(without_description(error)))?;
                tracing::info!("Successfully registered Telegram webhook");
            }
            _ => {
                http.call_once("deleteWebhook", None)
                    .await
                    .map_err(http_error)?;
                tracing::info!("Cleared Telegram webhook for polling mode");
            }
        }

        let mut state = self.state();
        state.offsets.offset = poll_offset;
        state.offsets.persisted = poll_offset;
        state.session = Some(Session {
            http,
            channel_id: channel.id,
            callback_mode,
            bot_username,
            bot_user_id,
            webhook_secret,
            link_preview_options,
        });
        Ok(())
    }

    async fn poll(&self) -> Result<Vec<InboundMessage>, AdapterError> {
        let (http, offset) = {
            let state = self.state();
            let session = state
                .session
                .as_ref()
                .ok_or_else(|| AdapterError::Platform(NOT_CONNECTED.to_owned()))?;
            (Arc::clone(&session.http), state.offsets.offset)
        };
        let request = json!({
            "offset": offset,
            "timeout": LONG_POLL_SECONDS,
            "allowed_updates": ALLOWED_UPDATES,
        });
        let answer = http
            .call_within("getUpdates", Some(&request), LONG_POLL_LIMIT)
            .await
            .map_err(http_error)?;
        if !answer.get("ok").is_some_and(truthy) {
            return Ok(Vec::new());
        }
        let updates: &[Value] = match answer.get("result") {
            None => &[],
            Some(Value::Array(updates)) if updates.iter().all(Value::is_object) => updates,
            Some(_) => {
                return Err(AdapterError::Platform(
                    "Telegram getUpdates returned a result that is not a list of updates"
                        .to_owned(),
                ));
            }
        };

        let mut decoded = Vec::with_capacity(updates.len());
        for update in updates {
            match self.decode_update(update, &http).await.transpose() {
                Ok(message) => {
                    decoded.push((update.get("update_id").and_then(py_int), message));
                }
                Err(error) if decoded.is_empty() => return Err(error),
                // What came before is handled now. This update and the rest are asked again.
                Err(error) => {
                    tracing::warn!(%error, "a Telegram update could not be decoded yet");
                    break;
                }
            }
        }
        let (messages, unsaved) = {
            let mut state = self.state();
            if !state
                .session
                .as_ref()
                .is_some_and(|session| Arc::ptr_eq(&session.http, &http))
            {
                return Ok(Vec::new());
            }
            state.offsets.pending.clear();
            state.offsets.acknowledged.clear();
            let mut messages = Vec::new();
            for (update_id, message) in decoded {
                if let Some(id) = update_id {
                    state.offsets.pending.push_back(id);
                }
                match message {
                    Some(message) => messages.push(message),
                    None => {
                        if let Some(id) = update_id {
                            tracing::warn!(
                                update_id = id,
                                "Telegram update parsed to no message; acknowledged"
                            );
                            state.offsets.acknowledged.insert(id);
                        }
                    }
                }
            }
            state.offsets.advance();
            (messages, state.offsets.unsaved())
        };
        self.persist(unsaved).await?;
        Ok(messages)
    }

    async fn pushed(
        &self,
        payload: &[u8],
        headers: &[(String, String)],
    ) -> Result<Vec<InboundMessage>, AdapterError> {
        let connection = {
            let state = self.state();
            let session = state
                .session
                .as_ref()
                .ok_or_else(|| config_error(NOT_CONNECTED))?;
            let secret = session
                .webhook_secret
                .as_deref()
                .ok_or_else(|| config_error("Telegram webhook secret is not configured"))?;
            if !verify_telegram(headers, secret) {
                return Err(config_error("Telegram webhook signature did not verify"));
            }
            Arc::clone(&session.http)
        };
        let Ok(update) = serde_json::from_slice(payload) else {
            return Ok(Vec::new());
        };
        self.decode_update(&update, &connection)
            .await
            .into_iter()
            .collect()
    }

    /// Stores a moved offset; a refused store fails the caller, as Python's raising
    /// callback does.
    async fn persist(&self, unsaved: Option<i64>) -> Result<(), AdapterError> {
        let Some(offset) = unsaved else {
            return Ok(());
        };
        let Some(channel_id) = self.state().session.as_ref().map(|s| s.channel_id) else {
            return Err(AdapterError::Platform(NOT_CONNECTED.to_owned()));
        };
        let mut values = Map::new();
        values.insert("poll_offset".to_owned(), json!(offset));
        self.writer.update(channel_id, values).await?;
        self.state().offsets.persisted = offset;
        Ok(())
    }

    async fn answer_callbacks(&self, messages: &[InboundMessage]) -> Result<(), AdapterError> {
        for message in messages {
            let Some(Value::String(callback_id)) =
                message.metadata.get("telegram_callback_query_id")
            else {
                continue;
            };
            if callback_id.is_empty() {
                continue;
            }
            let status = message
                .metadata
                .get("callback_status")
                .and_then(Value::as_str);
            let mut payload =
                json!({"callback_query_id": callback_id, "text": callback_text(status)});
            if status != Some("ok") {
                payload["show_alert"] = json!(true);
            }
            let http = self.http()?;
            match http
                .post_json("answerCallbackQuery", &payload, None, &|wait| {
                    self.rate_limited(wait);
                })
                .await
            {
                Ok(_) => {}
                Err(TelegramHttpError::Status { status: 400, .. }) => {
                    tracing::info!(
                        "Telegram rejected a callback answer; advancing the handled update"
                    );
                }
                Err(error) => return Err(http_error(error)),
            }
        }
        Ok(())
    }

    async fn send(&self, message: &OutboundMessage) -> Result<Option<String>, AdapterError> {
        let (http, default_previews) = {
            let state = self.state();
            let session = state
                .session
                .as_ref()
                .ok_or_else(|| AdapterError::Platform(NOT_CONNECTED.to_owned()))?;
            (
                Arc::clone(&session.http),
                session.link_preview_options.clone(),
            )
        };
        let metadata = &message.metadata;
        let chat_id = message.platform_destination.as_str();
        if chat_id.is_empty() {
            return Err(platform_error(
                "No platform_destination provided in message metadata for telegram",
            ));
        }
        let chunks = labeled_chunks(
            &message.content,
            TELEGRAM_MAX_MESSAGE_LENGTH,
            metadata
                .get("telegram_sender_label")
                .and_then(Value::as_str),
        )
        .map_err(|error| AdapterError::Platform(error.to_string()))?;
        let link_preview_options =
            resolve_link_preview_options(default_previews.as_ref(), metadata)
                .map_err(|error| AdapterError::Platform(error.to_string()))?;
        let thread_id = match message.platform_thread_id.as_deref() {
            Some(thread) if !thread.is_empty() => Some(outbound_thread_id(thread)?),
            _ => None,
        };
        let reply_markup = match metadata.get("inline_keyboard") {
            None | Some(Value::Null) => None,
            Some(keyboard) => {
                let ttl = metadata
                    .get("callback_ttl_seconds")
                    .cloned()
                    .unwrap_or_else(|| json!(300));
                let scope = KeyboardScope {
                    session_id: message.session_id.as_deref(),
                    chat_id,
                    thread_id: message.platform_thread_id.as_deref(),
                    action: metadata.get("callback_action").and_then(Value::as_str),
                    project_id: metadata.get("callback_project_id").and_then(Value::as_str),
                    generation: 0,
                    source_id: message.id.as_deref().filter(|id| !id.is_empty()),
                };
                let markup = self
                    .state()
                    .callbacks
                    .register_keyboard(keyboard, &ttl, &scope)
                    .map_err(|error| AdapterError::Platform(error.to_string()))?;
                Some(markup)
            }
        };

        // Until the keyboard is bound, an error, an empty send or a dropped future discards it.
        let mut pending = PendingKeyboard {
            adapter: self,
            markup: reply_markup,
        };
        let message_ids = self
            .send_chunks(
                &http,
                message,
                &chunks,
                link_preview_options.as_ref(),
                pending.markup.as_ref(),
                thread_id,
            )
            .await?;
        let (Some(root), Some(last)) = (message_ids.first(), message_ids.last()) else {
            return Ok(None);
        };
        let key = (chat_id.to_owned(), root.clone());
        let mut state = self.state();
        if let Some(markup) = pending.markup.take() {
            state.remember_keyboard(key.clone(), markup, last);
        }
        // What an in-place edit of this message reuses (the tail of Python's send_message).
        if link_preview_options != default_previews {
            remember_last(&mut state.link_previews, key.clone(), link_preview_options);
        }
        if let Some(overflow) = message_ids.get(1..).filter(|ids| !ids.is_empty()) {
            remember_last(&mut state.overflow_ids, key, overflow.to_vec());
        }
        // Released before `pending` drops, since its drop takes the same lock.
        drop(state);
        Ok(Some(root.clone()))
    }

    async fn send_chunks(
        &self,
        http: &TelegramHttp,
        message: &OutboundMessage,
        chunks: &[String],
        link_preview_options: Option<&Map<String, Value>>,
        reply_markup: Option<&Value>,
        thread_id: Option<i64>,
    ) -> Result<Vec<String>, AdapterError> {
        let mut message_ids = Vec::with_capacity(chunks.len());
        for (index, chunk) in chunks.iter().enumerate() {
            let mut payload = json!({
                "chat_id": message.platform_destination,
                "text": chunk,
                "parse_mode": "HTML",
            });
            if let Some(options) = link_preview_options {
                payload["link_preview_options"] = Value::Object(options.clone());
            }
            if let Some(markup) = reply_markup.filter(|_| index + 1 == chunks.len()) {
                payload["reply_markup"] = markup.clone();
            }
            if let Some(thread_id) = thread_id {
                payload["message_thread_id"] = json!(thread_id);
            }
            let answer = http
                .post_json("sendMessage", &payload, message.id.as_deref(), &|wait| {
                    self.rate_limited(wait)
                })
                .await
                .map_err(http_error)?;
            if !answer.get("ok").is_some_and(truthy) {
                let description = answer
                    .get("description")
                    .map_or_else(|| "unknown Telegram API error".to_owned(), py_str);
                return Err(AdapterError::Platform(format!(
                    "Telegram sendMessage failed: {}",
                    http.clean_description(&description)
                )));
            }
            let message_id = answer
                .get("result")
                .and_then(|result| result.get("message_id"))
                .filter(|id| !id.is_null())
                .ok_or_else(|| platform_error("Telegram sendMessage returned no message_id"))?;
            message_ids.push(py_str(message_id));
        }
        Ok(message_ids)
    }

    /// Report a Telegram rate limit, including the native transcript sender's one-shot reply.
    pub fn rate_limited(&self, wait: Duration) {
        tracing::warn!(
            wait_seconds = wait.as_secs_f64(),
            "Telegram rate limited a call"
        );
        self.rate_limit.report(wait.min(MAX_RETRY_WAIT));
    }
}

impl ChannelAdapter for TelegramAdapter {
    fn bind_rate_limit(&self, sink: RateLimitSink) {
        self.rate_limit.bind(sink);
    }

    fn supports_webhooks(&self) -> bool {
        true
    }

    fn supports_polling(&self) -> bool {
        true
    }

    fn connect<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        let mode = if self.callback_admission.is_some() {
            CallbackMode::Native
        } else {
            CallbackMode::Legacy
        };
        Box::pin(self.open(channel, secrets, mode))
    }

    fn connect_native<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        secrets: &'a dyn SecretLookup,
    ) -> AdapterCall<'a, ()> {
        Box::pin(self.open(channel, secrets, CallbackMode::Native))
    }

    fn disconnect(&self) -> AdapterCall<'_, ()> {
        Box::pin(async move {
            let mut state = self.state();
            state.session = None;
            state.keyboards.clear();
            Ok(())
        })
    }

    fn inbound<'a>(
        &'a self,
        delivery: InboundDelivery<'a>,
    ) -> AdapterCall<'a, Vec<InboundMessage>> {
        Box::pin(async move {
            match delivery {
                InboundDelivery::Poll => self.poll().await,
                InboundDelivery::Pushed { payload, headers } => self.pushed(payload, headers).await,
            }
        })
    }

    fn acknowledge<'a>(&'a self, stored: &'a [InboundMessage]) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            self.answer_callbacks(stored).await?;
            let unsaved = {
                let mut state = self.state();
                let offsets = &mut state.offsets;
                for message in stored {
                    if let Some(id) = message.metadata.get("telegram_update_id").and_then(py_int)
                        && offsets.pending.contains(&id)
                    {
                        offsets.acknowledged.insert(id);
                    }
                }
                offsets.advance();
                offsets.unsaved()
            };
            self.persist(unsaved).await
        })
    }

    fn outbound<'a>(&'a self, message: &'a OutboundMessage) -> AdapterCall<'a, Option<String>> {
        Box::pin(self.send(message))
    }

    /// Called once without a retry: after a wait the typing state can be out of date.
    fn send_typing<'a>(
        &'a self,
        conversation: &'a str,
        thread: Option<&'a str>,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            let mut payload = json!({"chat_id": conversation, "action": "typing"});
            if let Some(thread) = thread {
                payload["message_thread_id"] = json!(outbound_thread_id(thread)?);
            }
            confirmed(self.http()?.as_ref(), "sendChatAction", &payload).await
        })
    }

    /// Called once without a retry, like the typing state.
    fn set_reaction<'a>(
        &'a self,
        conversation: &'a str,
        platform_message_id: &'a str,
        reaction: Option<&'a str>,
    ) -> AdapterCall<'a, ()> {
        Box::pin(async move {
            let message_id: i64 = platform_message_id.parse().map_err(|_| {
                AdapterError::Platform("Telegram reaction message ID must be an integer".to_owned())
            })?;
            let shown: Vec<_> = reaction
                .map(|emoji| json!({"type": "emoji", "emoji": emoji}))
                .into_iter()
                .collect();
            let payload =
                json!({"chat_id": conversation, "message_id": message_id, "reaction": shown});
            confirmed(self.http()?.as_ref(), "setMessageReaction", &payload).await
        })
    }

    fn edit_stored<'a>(&'a self, edit: StoredEdit<'a>) -> BoxFut<'a, Result<(), EditError>> {
        Box::pin(self.edit_stored_message(edit))
    }

    fn send_attachment<'a>(
        &'a self,
        message: &'a OutboundMessage,
        attachment: &'a OutboundAttachment,
        bytes: &'a [u8],
    ) -> AdapterCall<'a, Option<String>> {
        Box::pin(async move {
            let http = self.http()?;
            telegram_attachments::send_attachment(self, &http, message, attachment, bytes).await
        })
    }

    fn fetch_attachment<'a>(
        &'a self,
        attachment: &'a InboundAttachment,
        into: &'a Path,
        max_bytes: u64,
    ) -> AdapterCall<'a, FetchedAttachment> {
        Box::pin(async move {
            let http = self.http()?;
            telegram_attachments::fetch_attachment(self, &http, attachment, into, max_bytes).await
        })
    }
}

/// A `$secret:` reference resolved as Python's `replace("$secret:", "")` reads it; any other
/// text is the value itself.
pub(crate) fn resolve_reference(value: &str, secrets: &dyn SecretLookup) -> Option<String> {
    if value.starts_with(SECRET_PREFIX) {
        secrets.resolve(&value.replace(SECRET_PREFIX, ""))
    } else {
        Some(value.to_owned())
    }
}

fn resolve_webhook_setting(
    configured: Option<&str>,
    secrets: &dyn SecretLookup,
) -> Result<Option<String>, AdapterError> {
    let Some(configured) = configured else {
        return Ok(None);
    };
    let name = configured
        .strip_prefix(SECRET_PREFIX)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| config_error("Telegram webhook secret must be a secret-store reference"))?;
    let secret = secrets
        .resolve(name)
        .filter(|secret| !secret.is_empty())
        .ok_or_else(|| config_error("Could not resolve Telegram webhook secret"))?;
    Ok(Some(secret))
}

/// The bot's username and user id from `getMe`'s result.
fn bot_identity(result: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(Value::Object(result)) = result else {
        return (None, None);
    };
    let username = result
        .get("username")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let user_id = match result.get("id") {
        Some(id @ (Value::String(_) | Value::Bool(_))) => Some(py_str(id)),
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            Some(number.to_string())
        }
        _ => None,
    };
    (username, user_id)
}

fn callback_text(status: Option<&str>) -> &'static str {
    match status {
        Some("ok") => "Selection received.",
        Some("reissued") => {
            "These buttons were out of date. Current buttons are attached; tap again."
        }
        Some("retrying") => "Retrying your answer.",
        Some("answered") => "This decision was already answered.",
        Some("superseded") => "This decision was withdrawn.",
        Some("retry") => "These buttons could not be refreshed. Tap again in a moment.",
        Some("expired") => "This action has expired.",
        _ => "This action is no longer available.",
    }
}

/// Python's `int(value)` for a thread id, which must be positive.
pub(crate) fn outbound_thread_id(value: &str) -> Result<i64, AdapterError> {
    let text = py_strip(value);
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let parsed = (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.trim_start_matches('+').parse::<i64>().ok())
        .flatten();
    parsed
        .filter(|thread_id| *thread_id > 0)
        .ok_or_else(|| platform_error("Telegram message_thread_id must be a positive integer"))
}

/// Python's `isinstance(value, int)`, which a boolean passes.
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

/// Writes `value` for `key` as the most recent entry and drops the least recent past
/// [`MAX_TRACKED_EDIT_STATE`] (Python's `OrderedDict` assignment, `move_to_end` and
/// `popitem(last=False)`).
pub(crate) fn remember_last<V>(
    held: &mut VecDeque<((String, String), V)>,
    key: (String, String),
    value: V,
) {
    if let Some(at) = held.iter().position(|(known, _)| *known == key) {
        held.remove(at);
    }
    held.push_back((key, value));
    if held.len() > MAX_TRACKED_EDIT_STATE {
        held.pop_front();
    }
}

/// Python's `str(value)` for a JSON scalar.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

/// Python's truth test of a JSON value.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

fn config_error(text: &str) -> AdapterError {
    AdapterError::Config(text.to_owned())
}

pub(crate) fn platform_error(text: &str) -> AdapterError {
    AdapterError::Platform(text.to_owned())
}

fn poll_offset_error() -> AdapterError {
    config_error("Telegram poll_offset must be a non-negative integer")
}

/// `error` with Telegram's description dropped, for calls whose payload holds a secret.
fn without_description(error: TelegramHttpError) -> TelegramHttpError {
    match error {
        TelegramHttpError::Status {
            method,
            status,
            retry_after,
            ..
        } => TelegramHttpError::Status {
            method,
            status,
            description: String::new(),
            retry_after,
        },
        other => other,
    }
}

/// Makes one call whose answer says only whether it worked.
async fn confirmed(
    http: &TelegramHttp,
    method: &'static str,
    payload: &Value,
) -> Result<(), AdapterError> {
    let answer = http.call_once(method, Some(payload)).await;
    let answer = answer.map_err(http_error)?;
    if answer.get("ok").is_some_and(truthy) {
        return Ok(());
    }
    let description = answer
        .get("description")
        .map_or_else(|| "unknown Telegram API error".to_owned(), py_str);
    Err(AdapterError::Platform(format!(
        "Telegram {method} failed: {}",
        http.clean_description(&description)
    )))
}

/// The adapter failure a call's failure stands for; no text carries the token or a URL.
pub(crate) fn http_error(error: TelegramHttpError) -> AdapterError {
    let text = error.to_string();
    match error {
        TelegramHttpError::Proxy | TelegramHttpError::Client => AdapterError::Config(text),
        TelegramHttpError::Unsent
        | TelegramHttpError::ReadFailed
        | TelegramHttpError::TimedOut
        | TelegramHttpError::Failed => AdapterError::Transient(text),
        TelegramHttpError::Status { status, .. } if status == 429 || status >= 500 => {
            AdapterError::Transient(text)
        }
        TelegramHttpError::Status { .. }
        | TelegramHttpError::NotJson(_)
        | TelegramHttpError::NotAnObject(_) => AdapterError::Platform(text),
    }
}
