//! Durable settlement of Telegram decision-keyboard callbacks, a port of
//! `src/gobby/communications/telegram_decisions.py`. Nothing calls it yet.
//!
//! Callback tokens live only in the adapter's memory, so they lapse at their TTL and vanish on
//! daemon restart. The persisted outbound message stays the authority for a decision. Its
//! metadata carries `callback_state` (absent while pending, then `answered` or `superseded`)
//! and `callback_generation`, which names the keyboard Telegram should show; every token
//! carries the generation it was issued for and the stored message that owns it.
//!
//! Keyboard edits, reissues and acceptance of a decision run under one per-decision lock
//! ([`DecisionLocks`]). Each change is written to the database before it is published, so
//! Telegram can lag the stored decision but never lead it. Any click on a pending decision
//! that cannot be accepted at the stored generation republishes the stored text and keyboard
//! together, over every chunk of the message, which repairs a publish that failed or went
//! unconfirmed after its database write.
//!
//! An answered decision whose comms-session answer failed, was interrupted or was blocked
//! (the [`AnswerLedger`]) shows that status under its text. Failed and in-doubt answers also
//! get one Retry answer button, published at a new generation; its click consumes the attempt
//! atomically and routes the next one, and a stale or lost Retry button is reissued like a
//! pending decision's keyboard.
//!
//! # Seams
//!
//! [`DecisionStore`] is Python's `LocalCommunicationsStore` decision methods, [`AnswerLedger`]
//! its `DecisionAnswerStore`, [`DecisionPublisher`] the manager's live channel map and sender
//! label plus the Telegram adapter's `edit_stored_message`, and [`Responder`] the comms
//! responder. `Option<&dyn DecisionPublisher>` stands for Python's
//! `isinstance(adapter, TelegramAdapter)`: `None` is any other adapter, or none.
//!
//! # Binding and locking
//!
//! A click is bound to a decision only through the stored row: a stale click through the row
//! its channel, chat and platform message id resolve to, an ok click through the stored row
//! its registry-issued `callback_source_id` names. Every state change is a compare-and-set
//! made while the decision's lock is held, and a retried answer is handed to the [`Responder`]
//! only after that lock is released.
//!
//! Callback values, answers, chat ids and edit errors are never logged; a log line carries at
//! most a decision id.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

use crate::model::{ChannelConfig, CommsMessage, Direction};
use crate::store::StoreError;

/// The trusted callback action of a Retry answer button; its value is the attempt it retries.
/// Only the registry sets an action, so no ordinary option value can pose as one.
pub const RETRY_ANSWER_ACTION: &str = "retry_answer";

/// The answer outcomes a Retry answer button is offered for (Python's `_RETRYABLE`).
pub const RETRYABLE_OUTCOMES: [&str; 2] = ["failed", "in_doubt"];

/// The text of the single Retry answer button.
pub const RETRY_ANSWER_TEXT: &str = "Retry answer";

/// Why publishing a stored message's edit failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    /// The edit failed definitely before any existing chunk changed (Python's
    /// `TelegramEditNotApplied`), so the staged row may be restored.
    #[error("{0}")]
    NotApplied(String),
    /// No live channel has the stored message's channel id (Python's `ChannelNotFoundError`).
    #[error("Channel '{0}' not found or not active")]
    ChannelNotFound(Uuid),
    /// Any other failure; Telegram may show part of the edit.
    #[error("{0}")]
    Other(String),
}

/// Why a decision operation did not complete.
#[derive(Debug, thiserror::Error)]
pub enum DecisionError {
    /// A store or ledger call failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Publishing to Telegram failed.
    #[error(transparent)]
    Edit(#[from] EditError),
    /// The keyboard message to edit is not stored (Python's `ValueError`).
    #[error("Cannot edit a Telegram keyboard without its stored message")]
    MissingMessage,
    /// New buttons were asked for on a closed decision (Python's `ValueError`).
    #[error("Decision {message_id} is {state}; send a new decision instead of new buttons")]
    Closed { message_id: Uuid, state: String },
    /// The staged edit lost its compare-and-set while the lock was held (Python's
    /// `RuntimeError`).
    #[error("Decision {0} changed during a locked edit")]
    Changed(Uuid),
    /// A click being accepted lacks a usable `callback_decision_id` (missing, not a string or
    /// not a UUID); the refusal writes nothing. A missing `chat_id` never raises this:
    /// settlement and status publishing return early, and a republish answers `retry` after
    /// its claim, as Python's `try` does.
    #[error("callback metadata has no usable {0}")]
    MissingMetadata(&'static str),
}

/// Per-decision locks, released once no caller holds or waits on them (Python's
/// `WeakValueDictionary` of `asyncio.Lock`).
#[derive(Default)]
pub struct DecisionLocks {
    locks: Mutex<HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>>,
}

impl fmt::Debug for DecisionLocks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let live = self
            .locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|lock| lock.strong_count() > 0)
            .count();
        f.debug_struct("DecisionLocks")
            .field("live", &live)
            .finish()
    }
}

impl DecisionLocks {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lock of one decision. Every caller holding the returned lock, or waiting on it,
    /// shares it; once none does, the next call makes a new one.
    pub fn for_decision(&self, decision_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&decision_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(decision_id, Arc::downgrade(&lock));
        lock
    }
}

/// The decision methods of the communications store. Every write is one compare-and-set.
pub trait DecisionStore: Send + Sync {
    /// The stored message with this id (Python's `get_message`).
    fn get_message(&self, message_id: Uuid)
    -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>>;

    /// The stored message on the named channel whose platform id, or one of whose recorded
    /// chunk ids (`platform_message_ids`), is `platform_message_id`, in the chat
    /// `platform_destination` (Python's `get_message_by_platform_id`).
    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
        platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>>;

    /// Answers a decision still pending at `generation`: marks it `answered`, persists the
    /// callback as its answer stamped with who consumes it, records `callback_answer_id` and
    /// the asker's mailbox row, atomically. `None`, persisting nothing, when the decision is
    /// closed or at another generation; a failure rolls the answer back.
    fn accept_callback_decision<'a>(
        &'a self,
        decision_id: Uuid,
        generation: u64,
        callback: &'a CommsMessage,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>>;

    /// Advances a pending decision's generation if it is still `generation`.
    fn claim_callback_reissue(
        &self,
        message_id: Uuid,
        generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>>;

    /// Records an edit as `generation + 1` before it is published; `false` when stale. New
    /// buttons replace a pending decision's only; an edit without buttons supersedes a
    /// pending decision and keeps a closed one's state.
    fn stage_callback_edit<'a>(
        &'a self,
        message_id: Uuid,
        generation: u64,
        content: &'a str,
        keyboard: Option<&'a Value>,
    ) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Records the chunk ids a published edit left the message on.
    fn record_platform_message_ids(
        &self,
        message_id: Uuid,
        platform_message_ids: Vec<String>,
    ) -> BoxFut<'_, Result<(), StoreError>>;

    /// Undoes a staged edit Telegram refused: restores `previous`'s content, keyboard, state
    /// and generation if the row is still at `staged_generation`.
    fn restore_callback_edit<'a>(
        &'a self,
        previous: &'a CommsMessage,
        staged_generation: u64,
    ) -> BoxFut<'a, Result<bool, StoreError>>;
}

/// The delivery ledger of decision answers owed to comms sessions (Python's
/// `DecisionAnswerStore`). Transitions are compare-and-set on outcome and attempt.
pub trait AnswerLedger: Send + Sync {
    /// The stored answer with this id.
    fn get_answer(&self, answer_id: Uuid) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>>;

    /// Turns one Retry answer click into the next pending attempt: a `failed` or `in_doubt`
    /// answer at `attempt` becomes `pending` at `attempt + 1`, recording `clicked_by`. Later
    /// clicks lose and get `None`.
    fn consume_retry<'a>(
        &'a self,
        answer_id: Uuid,
        attempt: i64,
        clicked_by: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>>;

    /// Records the status key the decision message now shows (`answer_status_shown`).
    fn mark_status_shown<'a>(
        &'a self,
        answer_id: Uuid,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), StoreError>>;

    /// Advances an answered decision's generation if it is still `generation`.
    fn advance_answered_generation(
        &self,
        decision_id: Uuid,
        generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>>;
}

/// Records the chunk ids an edit left a stored message on, before any keyboard is attached
/// (Python's `record_chunk_ids` callback).
pub trait ChunkRecorder: Send + Sync {
    fn record(&self, chunk_ids: Vec<String>) -> BoxFut<'_, Result<(), StoreError>>;
}

/// One rewrite of every chunk of a stored message (Python's `edit_stored_message` arguments).
pub struct StoredEdit<'a> {
    /// The stored message; its `platform_message_ids` seed the chunks to rewrite, and its
    /// `callback_action` is the action new buttons carry.
    pub source: &'a CommsMessage,
    pub content: &'a str,
    pub chat_id: &'a str,
    pub sender_label: Option<&'a str>,
    /// `None` publishes no buttons.
    pub inline_keyboard: Option<&'a Value>,
    /// The generation new tokens are issued for.
    pub callback_generation: u64,
    pub record_chunk_ids: &'a dyn ChunkRecorder,
}

/// Leaves out the content and the buttons.
impl fmt::Debug for StoredEdit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredEdit")
            .field("source", &self.source.id)
            .field("callback_generation", &self.callback_generation)
            .finish_non_exhaustive()
    }
}

/// Where a decision is published: the manager's live channels and sender label, and the
/// Telegram adapter's in-place edit.
pub trait DecisionPublisher: Send + Sync {
    /// The live channel with this id (Python's scan of `manager._channel_by_name`).
    fn live_channel(&self, channel_id: Uuid) -> BoxFut<'_, Option<ChannelConfig>>;

    /// The trusted origin heading of a Telegram send (Python's `telegram_sender_label`).
    fn sender_label<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<String>, StoreError>>;

    /// Rewrites every chunk of a stored message in place. A failure to record chunk ids
    /// answers [`EditError::NotApplied`] when no existing chunk changed.
    fn edit_stored_message<'a>(&'a self, edit: StoredEdit<'a>)
    -> BoxFut<'a, Result<(), EditError>>;
}

/// The comms responder's entry point (Python's `CommunicationsResponder.handle_message`).
pub trait Responder: Send + Sync {
    /// Applies current delivery policy to one message and routes it.
    fn handle_message(&self, message: CommsMessage) -> BoxFut<'_, ()>;
}

/// The manager parts every decision operation uses.
#[derive(Clone)]
pub struct DecisionContext {
    pub store: Arc<dyn DecisionStore>,
    pub answers: Arc<dyn AnswerLedger>,
    pub responder: Arc<dyn Responder>,
    /// Shared by every operation on the same manager.
    pub locks: Arc<DecisionLocks>,
}

impl fmt::Debug for DecisionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecisionContext")
            .field("locks", &self.locks)
            .finish_non_exhaustive()
    }
}

/// Classifies a callback against durable decision state; `true` when it should be routed.
///
/// An ok click names its decision through its token, and is only tagged with
/// `callback_decision_id` here; [`accept_decision_callback`] accepts it when it is persisted.
/// Any other click on a decision is answered through `callback_status`: `invalid` unless it
/// came from a persisted decision in its chat, else the decision's state, `reissued` once the
/// stored decision is republished at a new generation, or `retry` when that failed.
///
/// Without a Telegram publisher, or when the click has no `chat_id` or an empty one, it only
/// returns whether the click is ok, and reads and writes nothing.
pub async fn settle_decision_callback(
    ctx: &DecisionContext,
    channel: &ChannelConfig,
    telegram: Option<&dyn DecisionPublisher>,
    message: &mut CommsMessage,
) -> Result<bool, DecisionError> {
    let metadata = &message.metadata_json;
    let ok = metadata.get("callback_status").and_then(Value::as_str) == Some("ok");
    let chat_id = metadata.get("chat_id").filter(|chat| truthy(Some(*chat)));
    // A click whose metadata is not an object has no chat id either; this keeps every write
    // below from touching anything but an object.
    let (Some(telegram), Some(chat_id), true) = (telegram, chat_id, metadata.is_object()) else {
        return Ok(ok);
    };
    let chat_id = py_str(chat_id);
    if ok {
        let source_id = metadata.get("callback_source_id").cloned();
        let action = metadata.get("callback_action").cloned();
        let foreign_action = truthy(action.as_ref())
            && action.as_ref().and_then(Value::as_str) != Some(RETRY_ANSWER_ACTION);
        if !truthy(source_id.as_ref()) || foreign_action {
            return Ok(true);
        }
        // A non-UUID source id names no stored message, so the click routes as before.
        let Some(source_id) = source_id.as_ref().and_then(parse_uuid) else {
            return Ok(true);
        };
        let source = ctx.store.get_message(source_id).await?;
        // An unstored keyboard message (its outbound write failed) routes as before.
        if let Some(source) = source.filter(is_decision) {
            write_metadata(
                message,
                "callback_decision_id",
                Value::String(source.id.to_string()),
            );
        }
        return Ok(true);
    }

    let clicked_id = metadata
        .get("callback_source_message_id")
        .filter(|clicked| truthy(Some(*clicked)))
        .map(py_str);
    let source = match clicked_id {
        Some(clicked_id) => {
            ctx.store
                .message_by_platform_id(&channel.name, &clicked_id, &chat_id)
                .await?
        }
        None => None,
    };
    let Some(source) = source.filter(is_decision) else {
        // Only a persisted decision in this chat can be reissued; any other stale click is
        // refused as invalid, even when the registry still recognized its token.
        set_status(message, "invalid");
        return Ok(false);
    };
    let lock = ctx.locks.for_decision(source.id);
    let _guard = lock.lock().await;
    let current = ctx.store.get_message(source.id).await?;
    republish_decision(ctx, telegram, current.as_ref(), message).await?;
    Ok(false)
}

/// Persists an ok decision click as its answer, or `None` when the decision cannot take it
/// (the click's `callback_status` then says why, as for a settled click).
///
/// A Retry answer click is never persisted; it starts its answer's next attempt
/// (`callback_status` `retrying`) and hands that attempt to the [`Responder`] once the
/// decision lock is released.
pub async fn accept_decision_callback(
    ctx: &DecisionContext,
    telegram: Option<&dyn DecisionPublisher>,
    message: &mut CommsMessage,
) -> Result<Option<CommsMessage>, DecisionError> {
    // Settlement tagged this id from the stored row its token named; nothing else binds it.
    let decision_id = message
        .metadata_json
        .get("callback_decision_id")
        .and_then(parse_uuid)
        .ok_or(DecisionError::MissingMetadata("callback_decision_id"))?;
    let action = message.metadata_json.get("callback_action");
    if action.and_then(Value::as_str) == Some(RETRY_ANSWER_ACTION) {
        match (retried_attempt(message), telegram) {
            (Some(attempt), Some(telegram)) => {
                retry_answer(ctx, telegram, decision_id, attempt, message).await?;
            }
            _ => set_status(message, "invalid"),
        }
        return Ok(None);
    }
    let lock = ctx.locks.for_decision(decision_id);
    let _guard = lock.lock().await;
    let accepted = ctx
        .store
        .accept_callback_decision(decision_id, generation(&message.metadata_json), message)
        .await?;
    if accepted.is_none() {
        let current = ctx.store.get_message(decision_id).await?;
        match telegram {
            Some(telegram) => {
                republish_decision(ctx, telegram, current.as_ref(), message).await?;
            }
            None => set_status(message, "invalid"),
        }
    }
    Ok(accepted)
}

/// Shows a comms-session answer's current delivery status on its decision message.
///
/// Under the decision lock, advances the answered decision's generation first, which refuses
/// every older button, then publishes the decision text with [`status_text`] under it, and a
/// Retry answer button for a retryable outcome, then marks the status shown. An answer
/// without `callback_decision_id`, whose status needs no showing, or whose stored answer has no
/// `chat_id` or an empty one, publishes nothing, advances no generation and marks nothing
/// shown.
pub async fn publish_answer_status(
    ctx: &DecisionContext,
    telegram: &dyn DecisionPublisher,
    answer: &CommsMessage,
) -> Result<(), DecisionError> {
    // Python's `isinstance(decision_id, str)`; a string that is not a UUID names no decision.
    let Some(decision_id) = answer
        .metadata_json
        .get("callback_decision_id")
        .filter(|id| id.is_string())
        .and_then(parse_uuid)
    else {
        return Ok(());
    };
    let lock = ctx.locks.for_decision(decision_id);
    let _guard = lock.lock().await;
    show_answer_status(ctx, telegram, decision_id, answer.id).await?;
    Ok(())
}

/// Edits a stored keyboard message, staging its new generation before publishing.
///
/// The staged row is restored only when the edit definitely changed no existing chunk
/// ([`EditError::NotApplied`] or [`EditError::ChannelNotFound`]). Any other failure leaves it
/// staged, because Telegram may show part of the edit; old buttons are refused at the staged
/// generation, and the next click republishes the staged text and keyboard together.
pub async fn edit_keyboard_message(
    ctx: &DecisionContext,
    telegram: &dyn DecisionPublisher,
    message_id: Uuid,
    content: &str,
    conversation_id: &str,
    inline_keyboard: Option<&Value>,
) -> Result<(), DecisionError> {
    edit_keyboard_for_source(
        ctx.store.as_ref(),
        &ctx.locks,
        telegram,
        KeyboardEdit {
            message_id,
            content,
            conversation_id,
            inline_keyboard,
        },
        |_| Ok(()),
    )
    .await
}

/// A rewrite request for a stored keyboard message.
pub struct KeyboardEdit<'a> {
    pub message_id: Uuid,
    pub content: &'a str,
    pub conversation_id: &'a str,
    pub inline_keyboard: Option<&'a Value>,
}

/// Rewrites under the decision lock after the caller verifies the loaded source.
pub async fn edit_keyboard_for_source(
    store: &dyn DecisionStore,
    locks: &DecisionLocks,
    telegram: &dyn DecisionPublisher,
    edit: KeyboardEdit<'_>,
    verify_source: impl FnOnce(&CommsMessage) -> Result<(), EditError>,
) -> Result<(), DecisionError> {
    let KeyboardEdit {
        message_id,
        content,
        conversation_id,
        inline_keyboard,
    } = edit;
    let lock = locks.for_decision(message_id);
    let _guard = lock.lock().await;
    let current = store
        .get_message(message_id)
        .await?
        .ok_or(DecisionError::MissingMessage)?;
    verify_source(&current)?;
    if let (Some(_), Some(state)) = (inline_keyboard, callback_state(&current)) {
        return Err(DecisionError::Closed {
            message_id,
            state: py_str(state),
        });
    }
    let generation = generation(&current.metadata_json);
    let staged = store
        .stage_callback_edit(message_id, generation, content, inline_keyboard)
        .await?;
    if !staged {
        return Err(DecisionError::Changed(message_id));
    }
    let published = publish(
        store,
        telegram,
        &current,
        content,
        conversation_id,
        inline_keyboard,
        generation + 1,
    )
    .await;
    match published {
        Ok(()) => Ok(()),
        // Only an edit that definitely changed no existing chunk is rolled back.
        Err(error @ (EditError::NotApplied(_) | EditError::ChannelNotFound(_))) => {
            let restored = store
                .restore_callback_edit(&current, generation + 1)
                .await?;
            if !restored {
                tracing::error!(
                    decision = %message_id,
                    "could not restore a decision after a refused edit"
                );
            }
            Err(error.into())
        }
        Err(error) => Err(error.into()),
    }
}

/// Rewrites every chunk of a stored message; the adapter records new chunk ids before it
/// attaches any keyboard (Python's `_publish`).
async fn publish(
    store: &dyn DecisionStore,
    telegram: &dyn DecisionPublisher,
    source: &CommsMessage,
    content: &str,
    chat_id: &str,
    inline_keyboard: Option<&Value>,
    generation: u64,
) -> Result<(), EditError> {
    let channel = telegram
        .live_channel(source.channel_id)
        .await
        .ok_or(EditError::ChannelNotFound(source.channel_id))?;
    // A label failure leaves an edit's row staged, as Python's narrow `except` does; its text
    // is not carried, so no store detail reaches an error message.
    let label = telegram
        .sender_label(&channel, source.session_id)
        .await
        .map_err(|_| EditError::Other("could not read the Telegram sender label".to_owned()))?;
    let recorder = StoredChunks {
        store,
        message_id: source.id,
    };
    telegram
        .edit_stored_message(StoredEdit {
            source,
            content,
            chat_id,
            sender_label: label.as_deref(),
            inline_keyboard,
            callback_generation: generation,
            record_chunk_ids: &recorder,
        })
        .await
}

/// The store-backed [`ChunkRecorder`] of one stored message.
struct StoredChunks<'a> {
    store: &'a dyn DecisionStore,
    message_id: Uuid,
}

impl ChunkRecorder for StoredChunks<'_> {
    fn record(&self, chunk_ids: Vec<String>) -> BoxFut<'_, Result<(), StoreError>> {
        let store = self.store;
        let message_id = self.message_id;
        Box::pin(async move {
            store
                .record_platform_message_ids(message_id, chunk_ids)
                .await
        })
    }
}

/// Under the decision lock, answers a click that cannot be accepted (Python's
/// `_republish_decision`). A closed decision reports its state. A pending one advances its
/// stored generation and then republishes the stored text and keyboard with tokens for it; if
/// the publish fails, the next click finds the generation mismatch and retries.
async fn republish_decision(
    ctx: &DecisionContext,
    telegram: &dyn DecisionPublisher,
    current: Option<&CommsMessage>,
    message: &mut CommsMessage,
) -> Result<(), DecisionError> {
    let Some(current) = current else {
        set_status(message, "invalid");
        return Ok(());
    };
    let state = callback_state(current);
    if state.and_then(Value::as_str) == Some("answered")
        && reissue_answer_retry(ctx, telegram, current).await?
    {
        set_status(message, "reissued");
        return Ok(());
    }
    if let Some(state) = state {
        set_status(message, &py_str(state));
        return Ok(());
    }
    let generation = generation(&current.metadata_json);
    if !ctx
        .store
        .claim_callback_reissue(current.id, generation)
        .await?
    {
        set_status(message, "retry");
        return Ok(());
    }
    // Python reads the click's `chat_id` and the stored `inline_keyboard` after the claim,
    // inside its `try`: a missing key raises there and answers `retry`. A stored null keyboard
    // publishes no buttons.
    let chat_id = message.metadata_json.get("chat_id").map(py_str);
    let published = match (chat_id, current.metadata_json.get("inline_keyboard")) {
        (Some(chat_id), Some(keyboard)) => {
            let keyboard = (!keyboard.is_null()).then_some(keyboard);
            let content = current.content.as_str();
            publish(
                ctx.store.as_ref(),
                telegram,
                current,
                content,
                &chat_id,
                keyboard,
                generation + 1,
            )
            .await
            .is_ok()
        }
        _ => false,
    };
    if published {
        set_status(message, "reissued");
    } else {
        tracing::warn!(decision = %current.id, "failed to republish a Telegram decision");
        set_status(message, "retry");
    }
    Ok(())
}

/// Under the decision lock, publishes the answer's status at a new generation (Python's
/// `_publish_answer_status`). Advancing the generation first refuses every older button,
/// including a Retry answer for an attempt that already ran. `true` when it was published.
async fn show_answer_status(
    ctx: &DecisionContext,
    telegram: &dyn DecisionPublisher,
    decision_id: Uuid,
    answer_id: Uuid,
) -> Result<bool, DecisionError> {
    let decision = ctx.store.get_message(decision_id).await?;
    let answer = ctx.answers.get_answer(answer_id).await?;
    let (Some(decision), Some(answer)) = (decision, answer) else {
        return Ok(false);
    };
    let key = answer.answer_status_key();
    let chat_id = answer
        .metadata_json
        .get("chat_id")
        .filter(|chat| truthy(Some(*chat)));
    let (Some(key), Some(chat_id)) = (key, chat_id) else {
        return Ok(false);
    };
    let chat_id = py_str(chat_id);
    let generation = generation(&decision.metadata_json);
    if !ctx
        .answers
        .advance_answered_generation(decision_id, generation)
        .await?
    {
        return Ok(false);
    }
    let keyboard = answer
        .answer_outcome()
        .is_some_and(|outcome| RETRYABLE_OUTCOMES.contains(&outcome))
        .then(|| {
            let attempt = answer.answer_attempt().to_string();
            serde_json::json!([[{"text": RETRY_ANSWER_TEXT, "value": attempt}]])
        });
    // The published copy carries the Retry answer action; the stored decision does not.
    let mut retry_source = decision.clone();
    let mut metadata = decision
        .metadata_json
        .as_object()
        .cloned()
        .unwrap_or_default();
    metadata.insert(
        "callback_action".to_owned(),
        Value::String(RETRY_ANSWER_ACTION.to_owned()),
    );
    retry_source.metadata_json = Value::Object(metadata);
    let content = format!("{}\n\n{}", decision.content, status_text(&answer));
    publish(
        ctx.store.as_ref(),
        telegram,
        &retry_source,
        &content,
        &chat_id,
        keyboard.as_ref(),
        generation + 1,
    )
    .await?;
    ctx.answers.mark_status_shown(answer.id, &key).await?;
    Ok(true)
}

/// Republishes a lapsed or stale Retry answer button while its answer can still retry
/// (Python's `_reissue_answer_retry`). Runs under the decision lock.
async fn reissue_answer_retry(
    ctx: &DecisionContext,
    telegram: &dyn DecisionPublisher,
    decision: &CommsMessage,
) -> Result<bool, DecisionError> {
    let Some(answer_id) = decision
        .metadata_json
        .get("callback_answer_id")
        .filter(|id| id.is_string())
        .and_then(parse_uuid)
    else {
        return Ok(false);
    };
    let answer = ctx.answers.get_answer(answer_id).await?;
    let retryable = answer
        .as_ref()
        .and_then(CommsMessage::answer_outcome)
        .is_some_and(|outcome| RETRYABLE_OUTCOMES.contains(&outcome));
    if !retryable {
        return Ok(false);
    }
    match show_answer_status(ctx, telegram, decision.id, answer_id).await {
        Ok(shown) => Ok(shown),
        Err(_) => {
            tracing::warn!(decision = %decision.id, "failed to reissue a Retry answer button");
            Ok(false)
        }
    }
}

/// Starts the next attempt of a failed or in-doubt answer for one Retry answer click (Python's
/// `_retry_answer`). A second click, or a click on a replaced button, loses the atomic consume
/// and is answered like any stale click. The attempt is handed to the responder only after the
/// decision lock is released.
async fn retry_answer(
    ctx: &DecisionContext,
    telegram: &dyn DecisionPublisher,
    decision_id: Uuid,
    attempt: i64,
    message: &mut CommsMessage,
) -> Result<(), DecisionError> {
    let consumed = {
        let lock = ctx.locks.for_decision(decision_id);
        let _guard = lock.lock().await;
        let decision = ctx.store.get_message(decision_id).await?;
        let answer_id = decision
            .as_ref()
            .and_then(|decision| decision.metadata_json.get("callback_answer_id"))
            .filter(|id| id.is_string())
            .and_then(parse_uuid);
        let mut consumed = None;
        if let (Some(decision), Some(answer_id)) = (decision.as_ref(), answer_id)
            && generation(&message.metadata_json) == generation(&decision.metadata_json)
        {
            let clicked_by = clicked_by(message);
            consumed = ctx
                .answers
                .consume_retry(answer_id, attempt, &clicked_by)
                .await?;
        }
        let Some(consumed) = consumed else {
            republish_decision(ctx, telegram, decision.as_ref(), message).await?;
            return Ok(());
        };
        set_status(message, "retrying");
        if show_answer_status(ctx, telegram, decision_id, consumed.id)
            .await
            .is_err()
        {
            tracing::warn!(decision = %decision_id, "failed to show the retry of a decision");
        }
        consumed
    };
    ctx.responder.handle_message(consumed).await;
    Ok(())
}

/// Who pressed a Retry answer button: Python's `external_user_id or identity_id`, else empty.
fn clicked_by(message: &CommsMessage) -> String {
    match message.metadata_json.get("external_user_id") {
        Some(user) if truthy(Some(user)) => py_str(user),
        _ => message
            .identity_id
            .map(|identity| identity.to_string())
            .unwrap_or_default(),
    }
}

/// A decision's `callback_state`; JSON null reads as pending, as Python's `None` does.
fn callback_state(decision: &CommsMessage) -> Option<&Value> {
    decision
        .metadata_json
        .get("callback_state")
        .filter(|state| !state.is_null())
}

/// Sets the click's `callback_status`.
fn set_status(message: &mut CommsMessage, status: &str) {
    write_metadata(message, "callback_status", Value::String(status.to_owned()));
}

/// Writes one key into the click's metadata. Metadata that is not a JSON object is left
/// unwritten: index-assigning would turn a null into an object and panic on anything else.
/// Inbound always builds an object, and every caller has already refused a click without
/// one (settlement returns early, acceptance answers [`DecisionError::MissingMetadata`]).
fn write_metadata(message: &mut CommsMessage, key: &str, value: Value) {
    if let Some(metadata) = message.metadata_json.as_object_mut() {
        metadata.insert(key.to_owned(), value);
    }
}

/// A metadata id as a UUID: a string that parses as one.
fn parse_uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|id| Uuid::parse_str(id).ok())
}

/// Python's `str()` of a metadata value: a string as itself, anything else as JSON.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The keyboard generation stored in `metadata`, 0 when absent or not an integer. A JSON
/// boolean reads as Python's `True`/`False` ints do; a negative integer reads as 0.
pub fn generation(metadata: &Value) -> u64 {
    match metadata.get("callback_generation") {
        Some(Value::Bool(flag)) => u64::from(*flag),
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
        _ => 0,
    }
}

/// Whether a stored message is a reissuable decision: an outbound keyboard message owned by
/// a session. Action keyboards (command menus) are re-opened by command, not reissued.
pub fn is_decision(source: &CommsMessage) -> bool {
    source.direction == Direction::Outbound
        && source.session_id.is_some()
        && truthy(source.metadata_json.get("inline_keyboard"))
        && !truthy(source.metadata_json.get("callback_action"))
}

/// The attempt a Retry answer click retries: its `callback_value` when that is a string of
/// ASCII decimal digits that fits an `i64`.
pub fn retried_attempt(message: &CommsMessage) -> Option<i64> {
    let value = message.metadata_json.get("callback_value")?.as_str()?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// The status line an answered decision shows for its answer's outcome.
pub fn status_text(answer: &CommsMessage) -> String {
    let value = &answer.content;
    let attempt = answer.answer_attempt();
    let rerun = "Retry answer runs it once more and may repeat actions that already happened.";
    match answer.answer_outcome() {
        Some("failed") => format!(
            "Answer \u{201c}{value}\u{201d} was recorded, but its turn failed and may have partly \
             acted. {rerun}"
        ),
        Some("in_doubt") => format!(
            "Answer \u{201c}{value}\u{201d} was recorded, but its turn was interrupted before it \
             finished and may have partly acted. {rerun}"
        ),
        Some("blocked") => format!(
            "Answer \u{201c}{value}\u{201d} was recorded but not delivered: this chat's access \
             changed."
        ),
        Some("pending") => {
            format!("Retrying answer \u{201c}{value}\u{201d} (attempt {attempt}).")
        }
        _ => format!("Answer \u{201c}{value}\u{201d} delivered on retry (attempt {attempt})."),
    }
}

/// Python's truthiness of an optional JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n.abs() > 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}
