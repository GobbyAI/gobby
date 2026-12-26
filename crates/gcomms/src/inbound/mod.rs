//! Native inbound storage and routing. Runtime wiring is separate.

mod admit;
mod conversation;
mod drain;
pub mod files;
mod identity;
mod pipeline;
mod telegram;
mod voice;

use std::collections::HashMap;
use std::hash::Hash;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use gobby_core::family::ConfigEpoch;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch};
use uuid::Uuid;

use crate::adapter::InboundMessage;
use crate::model::{ChannelConfig, CommsIdentity, CommsMessage, Direction, without_sink_metadata};
use crate::polling::{InboundSink, SinkError};
use crate::runtime::ActiveChannels;
use crate::store::StoreError;
use crate::telegram_actions::{ActionSession, OperatorConversation};
use files::{ATTACHMENT_SHA256_KEY, AttachmentRoot, StoredInboundAttachment};

pub type InboundCall<'a, T> = BoxFut<'a, Result<T, SinkError>>;

pub use drain::{
    AppliedQuestion, OperatorQuestionClaim, OperatorQuestionFeedback, OperatorSessions,
    OperatorTarget, QuestionRoute,
};
pub(crate) use drain::{OFFLINE_NOTICE_KEY, OPERATOR_QUESTION_KEY};
pub use pipeline::is_agent_control;
pub use telegram::TelegramInboundHandlers;
pub use voice::{TranscribeError, Transcriber};

/// The sender's identity belongs to another machine. No retry can change that, so the message is
/// refused and consumed; every other error keeps it for the next poll.
#[derive(Debug, thiserror::Error)]
#[error("the sender's identity belongs to another machine")]
pub struct ForeignIdentity;

#[derive(Debug, Clone, PartialEq)]
pub struct InboundIdentity {
    pub identity: CommsIdentity,
    pub metadata: Map<String, Value>,
}

/// Durable communication operations and daemon-owned session services.
pub trait InboundComms: Send + Sync {
    fn channel<'a>(&'a self, name: &'a str) -> InboundCall<'a, Option<ChannelConfig>>;
    fn bind_first_sender<'a>(&'a self, channel: Uuid, sender: &'a str) -> InboundCall<'a, ()>;
    fn message_by_key<'a>(
        &'a self,
        channel: Uuid,
        destination: &'a str,
        platform_message_id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>>;
    /// Use [`crate::store::message_by_platform_id`] with the destination and outbound direction.
    fn outbound_reply<'a>(
        &'a self,
        channel_name: &'a str,
        destination: &'a str,
        platform_message_id: &'a str,
    ) -> InboundCall<'a, Option<CommsMessage>>;
    fn identity<'a>(
        &'a self,
        channel: Uuid,
        sender: &'a str,
    ) -> InboundCall<'a, Option<InboundIdentity>>;
    /// Merge the supplied metadata patch and change the linked session only when requested.
    fn upsert_identity(
        &self,
        identity: InboundIdentity,
        link_session: bool,
    ) -> InboundCall<'_, Uuid>;
    fn session(&self, id: Uuid) -> InboundCall<'_, Option<ActionSession>>;
    /// Fails with [`ForeignIdentity`] only when another machine owns the identity.
    fn register_session<'a>(&'a self, external_id: &'a str) -> InboundCall<'a, Uuid>;
    fn attached_session<'a>(
        &'a self,
        channel: Uuid,
        conversation: &'a str,
    ) -> InboundCall<'a, Option<Uuid>>;
    fn track_thread<'a>(
        &'a self,
        channel: Uuid,
        session: Uuid,
        thread: &'a str,
    ) -> InboundCall<'a, ()>;
    /// An empty result is an insert conflict. Preserve the store's typed transaction error.
    fn insert<'a>(
        &'a self,
        message: &'a CommsMessage,
        attachments: &'a [StoredInboundAttachment],
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>>;
    /// The owner context for native Telegram decisions, when available.
    fn decision_context(&self) -> Option<&crate::telegram_decisions::DecisionContext> {
        None
    }

    fn settle_callback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, bool>;
    fn accept_callback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a mut CommsMessage,
    ) -> InboundCall<'a, Option<CommsMessage>>;
    fn handle_session_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool>;
    /// Drops whatever `settle_callback` kept for the row `id`; called once its batch ends.
    fn release_callback(&self, _id: Uuid) {}
    fn emit_message_received<'a>(&'a self, message: &'a CommsMessage) -> InboundCall<'a, ()>;
    /// The same enrolled conversation lookup used by the Telegram action controller.
    fn operator_conversation<'a>(
        &'a self,
        channel_name: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>>;
    fn reconcile_operator_target<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        conversation_id: &'a str,
    ) -> InboundCall<'a, OperatorTarget>;
    /// Claims the one offline notice of the operator conversation `conversation_id`, and
    /// reports whether this call claimed it. Only the caller that claimed it sends the notice.
    ///
    /// The claim must be a single conditional write. It merges the key `offline_notice` into
    /// the `metadata_json` of the row `message_id` only while that row is still pending and no
    /// other pending row of the same conversation carries the key. It leaves every other key
    /// as it is, `operator_pending` above all. Of two drains at once, only one gets `true`.
    fn claim_offline_notice<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        message_id: Uuid,
    ) -> InboundCall<'a, bool>;
    fn recover_operator_messages(&self, channel_id: Uuid) -> InboundCall<'_, Vec<CommsMessage>>;
    fn get_message(&self, message_id: Uuid) -> InboundCall<'_, Option<CommsMessage>>;
    fn handle_operator_action<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool>;
    fn classify_operator_question<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, QuestionRoute>;
    fn claim_operator_question<'a>(
        &'a self,
        claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, bool>;
    fn apply_operator_question<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
        claim: &'a OperatorQuestionClaim,
    ) -> InboundCall<'a, AppliedQuestion>;
    fn complete_operator_message(&self, message_id: Uuid, session_id: Uuid) -> InboundCall<'_, ()>;
    fn operator_question_feedback<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        chat_id: &'a str,
        thread_id: Option<&'a str>,
        feedback: OperatorQuestionFeedback,
    ) -> BoxFut<'a, ()>;
}

const STORAGE_UNAVAILABLE: &str = "inbound storage unavailable";

#[derive(Default)]
struct KeyLocks<K>(Mutex<HashMap<K, Weak<AsyncMutex<()>>>>);

impl<K: Eq + Hash> KeyLocks<K> {
    fn get(&self, key: K) -> Arc<AsyncMutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }
}

pub struct HubInboundSink {
    comms: Arc<dyn InboundComms>,
    channels: Arc<dyn ActiveChannels>,
    config: watch::Receiver<ConfigEpoch>,
    transcriber: Option<Arc<dyn Transcriber>>,
    transcription_timeout: std::time::Duration,
    attachments: Arc<AttachmentRoot>,
    deliveries: KeyLocks<(Uuid, String, String)>,
    bindings: KeyLocks<Uuid>,
}

/// Insert the parent and all admitted attachments in the caller's transaction.
pub async fn insert_with_attachments(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    machine_id: Uuid,
    message: &CommsMessage,
    attachments: &[StoredInboundAttachment],
) -> Result<Option<CommsMessage>, StoreError> {
    if message.direction != Direction::Inbound {
        return Err(StoreError::Insert);
    }
    let mut metadata = without_sink_metadata(&message.metadata_json).into_owned();
    if !attachments.is_empty() {
        let digests: Map<String, Value> = attachments
            .iter()
            .map(|attachment| {
                (
                    attachment.id.to_string(),
                    Value::String(attachment.sha256.clone()),
                )
            })
            .collect();
        metadata
            .as_object_mut()
            .ok_or(StoreError::Insert)?
            .insert(ATTACHMENT_SHA256_KEY.to_owned(), Value::Object(digests));
    }
    let (stored, inserted) =
        crate::store::insert_message_with_metadata_in(tx, message, &metadata).await?;
    if !inserted {
        return Ok(None);
    }
    for attachment in attachments {
        let size_bytes = i32::try_from(attachment.size_bytes).map_err(|_| StoreError::Insert)?;
        tx.execute(
            "INSERT INTO comms_attachments (id, machine_id, message_id, filename, content_type, local_path, size_bytes) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[&attachment.id, &machine_id, &stored.id, &attachment.filename, &attachment.content_type, &attachment.local_path, &size_bytes],
        ).await?;
    }
    Ok(Some(stored))
}

impl HubInboundSink {
    pub fn new(
        comms: Arc<dyn InboundComms>,
        channels: Arc<dyn ActiveChannels>,
        config: watch::Receiver<ConfigEpoch>,
        files_home: &Path,
    ) -> Result<Self, SinkError> {
        let transcription_timeout = voice::transcription_timeout(&config.borrow())
            .ok_or("voice transcription timeout is unavailable")?;
        Ok(Self {
            comms,
            channels,
            config,
            transcriber: None,
            transcription_timeout,
            attachments: Arc::new(AttachmentRoot::open(files_home)?),
            deliveries: KeyLocks::default(),
            bindings: KeyLocks::default(),
        })
    }

    /// Shared with the operator drain so a first contact cannot race its enrollment check.
    pub async fn binding_lock(&self, channel: Uuid) -> OwnedMutexGuard<()> {
        self.bindings.get(channel).lock_owned().await
    }

    /// Installs the voice transcriber before the sink is shared.
    pub fn with_transcriber(mut self, transcriber: Arc<dyn Transcriber>) -> Self {
        self.transcriber = Some(transcriber);
        self
    }
}

impl InboundSink for HubInboundSink {
    fn handle_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> InboundCall<'a, Vec<InboundMessage>> {
        Box::pin(self.handle_batch(channel_name, None, messages))
    }

    fn handle_verified_inbound<'a>(
        &'a self,
        channel_name: &'a str,
        channel_id: Uuid,
        messages: Vec<InboundMessage>,
    ) -> InboundCall<'a, Vec<InboundMessage>> {
        Box::pin(self.handle_batch(channel_name, Some(channel_id), messages))
    }

    fn idle<'a>(&'a self, channel_name: &'a str) -> InboundCall<'a, ()> {
        Box::pin(self.drain_operator_messages(channel_name))
    }

    fn idle_verified<'a>(&'a self, channel_name: &'a str, channel_id: Uuid) -> InboundCall<'a, ()> {
        Box::pin(async move {
            let channel = self
                .comms
                .channel(channel_name)
                .await
                .map_err(|_| STORAGE_UNAVAILABLE)?
                .filter(|channel| channel.enabled && channel.id == channel_id)
                .ok_or(STORAGE_UNAVAILABLE)?;
            self.drain_channel(&channel).await
        })
    }
}
