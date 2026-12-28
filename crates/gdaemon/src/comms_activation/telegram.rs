//! Dormant native Telegram question, decision and chat services.

pub(super) mod decision_callbacks;
pub(super) mod sender_label;

use std::sync::Arc;

use gobby_chat::{caller_turn::CallerTurn, ws_heartbeat::ChatRuntime};
use gobby_comms::adapter::AdapterError;
use gobby_comms::attachments::{BindingComms, BindingError, BindingSession, ConversationBindings};
use gobby_comms::decision_store::HubDecisionStore;
use gobby_comms::inbound::InboundCall;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::outbound::SessionFacts;
use gobby_comms::polling::SinkError;
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_decisions::{
    DecisionContext, DecisionError, DecisionLocks, DecisionPublisher, DecisionStore, EditError,
    KeyboardEdit, StoredEdit, edit_keyboard_for_source,
};
use gobby_comms::telegram_questions::QuestionComms;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsSender;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::outbound::{NativeSend, NativeSendParts, Outgoing, Unsent};

const TELEGRAM: &str = "telegram";

/// Looks up the chat authority for an admitted Telegram sender.
pub trait TelegramChatPolicy: Send + Sync {
    fn caller<'a>(
        &'a self,
        channel: Uuid,
        sender: &'a str,
        conversation: &'a str,
    ) -> InboundCall<'a, Option<Caller>>;
}

/// The trusted policy, chat runtime and response sink supplied by the owner.
pub struct TelegramChatInputs {
    pub policy: Arc<dyn TelegramChatPolicy>,
    pub runtime: Arc<ChatRuntime>,
    pub output: Arc<dyn WsSender>,
}

pub(super) struct TelegramChatAction {
    inputs: TelegramChatInputs,
    pool: Arc<Pool>,
}

impl TelegramChatAction {
    pub(super) fn new(inputs: TelegramChatInputs, pool: Arc<Pool>) -> Self {
        Self { inputs, pool }
    }

    pub(super) fn dispatch<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        Box::pin(async move {
            let Some((caller, destination)) = self.admitted(channel, message).await? else {
                return Ok(false);
            };
            let conversation_id = format!("{}:{destination}", channel.id);
            let runtime = &self.inputs.runtime;
            let result = if matches!(message.content.trim(), "/new" | "/reset") {
                runtime
                    .reset_caller_conversation(&caller, &conversation_id)
                    .await
                    .map(|_| ())
                    .map_err(|_| ())
            } else {
                let (provider, model) =
                    runtime.resolve_caller_binding(&caller, &conversation_id, None, None, None);
                runtime
                    .run_caller_turn(
                        &caller,
                        CallerTurn {
                            conversation_id,
                            request_id: message.id.to_string(),
                            content: message.content.clone(),
                            provider: Some(provider),
                            model,
                            project_id: None,
                        },
                        Arc::clone(&self.inputs.output),
                    )
                    .await
                    .map(|_| ())
                    .map_err(|_| ())
            };
            if result.is_err() {
                tracing::warn!(message_id = %message.id, "Telegram chat action refused or failed");
            }
            Ok(true)
        })
    }

    /// The chat authority and destination of a message the chat takes; `None` for any other.
    async fn admitted<'a>(
        &self,
        channel: &ChannelConfig,
        message: &'a CommsMessage,
    ) -> Result<Option<(Caller, &'a str)>, SinkError> {
        if !enabled_telegram(channel)
            || channel.id != message.channel_id
            || message.direction != Direction::Inbound
            || message.content_type != "text"
            || message
                .metadata_json
                .get("conversation_type")
                .and_then(Value::as_str)
                != Some("private")
        {
            return Ok(None);
        }
        let (Some(identity), Some(destination)) = (
            message.identity_id,
            message
                .metadata_json
                .get("platform_destination")
                .and_then(Value::as_str),
        ) else {
            return Ok(None);
        };
        let Some(sender) = self.sender(channel.id, identity).await? else {
            return Ok(None);
        };
        let caller = self
            .inputs
            .policy
            .caller(channel.id, &sender, destination)
            .await?;
        Ok(caller.map(|caller| (caller, destination)))
    }

    async fn sender(&self, channel: Uuid, identity: Uuid) -> Result<Option<String>, StoreError> {
        let client = self.pool.get().await?;
        let row = client
            .query_opt(
                "SELECT external_user_id FROM comms_identities WHERE id = $1 AND channel_id = $2",
                &[&identity, &channel],
            )
            .await?;
        Ok(row.map(|row| row.try_get("external_user_id")).transpose()?)
    }
}

pub(super) struct TelegramComms {
    publisher: Arc<TelegramPublisher>,
    decisions: Arc<dyn DecisionStore>,
    locks: Arc<DecisionLocks>,
    context: Option<DecisionContext>,
    chat: Option<TelegramChatAction>,
    sender: NativeSend,
}

/// What a Telegram send's metadata takes from the daemon: the sender label, and the
/// conversation `session` is attached to. Nothing for another channel type.
pub(super) async fn session_facts(
    parts: &NativeSendParts,
    channel: &ChannelConfig,
    session: Option<Uuid>,
) -> Result<SessionFacts, StoreError> {
    if channel.channel_type != TELEGRAM {
        return Ok(SessionFacts::default());
    }
    let publisher = Arc::new(TelegramPublisher {
        pool: Arc::clone(&parts.pool),
        machine_id: parts.machine_id,
        view: Arc::clone(&parts.channels),
        pinned: None,
    });
    let attached = match session {
        Some(session) => binding_result(
            bindings(&publisher, channel.id)
                .await?
                .attached_destination(channel.id, session)
                .await,
        )?,
        None => None,
    };
    Ok(SessionFacts {
        attached,
        reference: None,
        sender_label: publisher.sender_label(channel, session).await?,
    })
}

async fn bindings(
    publisher: &Arc<TelegramPublisher>,
    channel_id: Uuid,
) -> Result<ConversationBindings, StoreError> {
    let bindings = ConversationBindings::new(publisher.clone());
    if let Some(channel) = publisher
        .channel(channel_id)
        .await?
        .filter(enabled_telegram)
    {
        bindings.restore_telegram_targets(&channel).await;
    }
    Ok(bindings)
}

impl TelegramComms {
    pub(super) fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        view: Arc<dyn ActiveChannels>,
        sender: NativeSend,
        chat: Option<TelegramChatInputs>,
        context: Option<DecisionContext>,
        locks: Arc<DecisionLocks>,
    ) -> Self {
        let decisions = context
            .as_ref()
            .map(|context| Arc::clone(&context.store))
            .unwrap_or_else(|| Arc::new(HubDecisionStore::new(Arc::clone(&pool), Uuid::nil())));
        let chat = chat.map(|chat| TelegramChatAction::new(chat, Arc::clone(&pool)));
        Self {
            decisions,
            publisher: Arc::new(TelegramPublisher {
                pool,
                machine_id,
                view,
                pinned: None,
            }),
            locks,
            context,
            chat,
            sender,
        }
    }

    pub(super) fn publisher(&self) -> &dyn DecisionPublisher {
        self.publisher.as_ref()
    }

    pub(super) fn dispatch_chat<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        message: &'a CommsMessage,
    ) -> InboundCall<'a, bool> {
        match &self.chat {
            Some(chat) => chat.dispatch(channel, message),
            None => Box::pin(async { Ok(false) }),
        }
    }

    /// Whether [`Self::dispatch_chat`] would take the message. A failed check is `false`, so
    /// the sender is told that nobody has it.
    pub(super) async fn will_chat(&self, message: &CommsMessage) -> bool {
        let (Some(chat), Some(active)) = (&self.chat, self.publisher.select(message.channel_id))
        else {
            return false;
        };
        matches!(chat.admitted(&active.config, message).await, Ok(Some(_)))
    }

    async fn bindings(&self, channel_id: Uuid) -> Result<ConversationBindings, StoreError> {
        bindings(&self.publisher, channel_id).await
    }

    async fn send(
        &self,
        active: ActiveChannel,
        content: &str,
        session_id: Option<Uuid>,
        mut metadata: Map<String, Value>,
    ) -> Result<CommsMessage, AdapterError> {
        metadata
            .get("platform_destination")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| platform("Telegram destination is unavailable"))?;
        if let Some(label) = self
            .publisher
            .sender_label(&active.config, session_id)
            .await
            .map_err(|_| platform("could not read the Telegram sender label"))?
        {
            metadata.insert("telegram_sender_label".into(), Value::String(label));
        }
        let outgoing = Outgoing::text(content, session_id, metadata, None);
        match self.sender.deliver(active, outgoing).await {
            // A question needs the platform's message id to be answered or edited.
            Ok(message) if message.platform_message_id.is_some() => Ok(message),
            Err(Unsent::NotRecorded) => Err(platform("could not store the Telegram message")),
            Ok(_) | Err(_) => Err(platform("Telegram message could not be sent")),
        }
    }

    fn named_channel(&self, name: &str) -> Result<ActiveChannel, AdapterError> {
        let active = self
            .publisher
            .view
            .active_channel(name)
            .ok_or_else(|| platform("Telegram channel is unavailable"))?;
        if active.config.channel_type != TELEGRAM {
            return Err(AdapterError::Unsupported);
        }
        if !active.config.enabled {
            return Err(platform("Telegram channel is unavailable"));
        }
        Ok(active)
    }
}

impl QuestionComms for TelegramComms {
    fn list_channels(&self) -> BoxFut<'_, Result<Vec<ChannelConfig>, StoreError>> {
        Box::pin(store::list_channels(&self.publisher.pool, false))
    }

    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(store::channel_by_name(&self.publisher.pool, name))
    }

    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>> {
        Box::pin(async move {
            binding_result(
                self.bindings(channel_id)
                    .await?
                    .attached_destination(channel_id, session_id)
                    .await,
            )
        })
    }

    fn attached_session<'a>(
        &'a self,
        channel_id: Uuid,
        destination: &'a str,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        Box::pin(async move {
            binding_result(
                self.bindings(channel_id)
                    .await?
                    .attached_session(channel_id, destination)
                    .await,
            )
        })
    }

    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
        platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(store::message_by_platform_id(
            &self.publisher.pool,
            channel_name,
            platform_message_id,
            Some(platform_destination),
            Some(Direction::Outbound),
        ))
    }

    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<CommsMessage, AdapterError>> {
        Box::pin(async move {
            self.send(
                self.named_channel(channel_name)?,
                content,
                session_id,
                metadata,
            )
            .await
        })
    }

    fn send_question_feedback<'a>(
        &'a self,
        channel_name: &'a str,
        expected_channel_id: Uuid,
        content: &'a str,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            let active = self.named_channel(channel_name)?;
            if active.config.id != expected_channel_id {
                return Err(platform("Telegram channel is unavailable"));
            }
            self.send(active, content, None, metadata).await.map(|_| ())
        })
    }

    fn edit_keyboard_message<'a>(
        &'a self,
        channel_name: &'a str,
        message_id: Uuid,
        content: &'a str,
        conversation_id: &'a str,
        inline_keyboard: Option<Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            let active = self.named_channel(channel_name)?;
            let id = active.config.id;
            let publisher = TelegramPublisher {
                pinned: Some(active),
                ..self.publisher.as_ref().clone()
            };
            edit_keyboard_for_source(
                self.decisions.as_ref(),
                &self.locks,
                &publisher,
                KeyboardEdit {
                    message_id,
                    content,
                    conversation_id,
                    inline_keyboard: inline_keyboard.as_ref(),
                },
                |source| verify_source(source, id, conversation_id),
            )
            .await
            .map_err(|error| match error {
                DecisionError::Edit(EditError::NotApplied(reason)) => {
                    AdapterError::Platform(reason)
                }
                _ => platform("Telegram keyboard edit failed"),
            })
        })
    }
}

#[derive(Clone)]
struct TelegramPublisher {
    pool: Arc<Pool>,
    machine_id: Uuid,
    view: Arc<dyn ActiveChannels>,
    pinned: Option<ActiveChannel>,
}

impl TelegramPublisher {
    fn select(&self, id: Uuid) -> Option<ActiveChannel> {
        let matches =
            |active: &ActiveChannel| active.config.id == id && enabled_telegram(&active.config);
        match &self.pinned {
            Some(active) => (matches(active) && self.current(active)).then(|| active.clone()),
            None => self.view.active_channels().into_iter().find(matches),
        }
    }

    fn current(&self, selected: &ActiveChannel) -> bool {
        self.view.active_channels().into_iter().any(|active| {
            active.config.id == selected.config.id
                && enabled_telegram(&active.config)
                && Arc::ptr_eq(&active.adapter, &selected.adapter)
        })
    }
}

impl DecisionPublisher for TelegramPublisher {
    fn live_channel(&self, channel_id: Uuid) -> BoxFut<'_, Option<ChannelConfig>> {
        Box::pin(async move { self.select(channel_id).map(|active| active.config) })
    }

    fn sender_label<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<String>, StoreError>> {
        Box::pin(sender_label::resolve(
            &self.pool,
            self.machine_id,
            channel,
            session_id,
        ))
    }

    fn edit_stored_message<'a>(
        &'a self,
        edit: StoredEdit<'a>,
    ) -> BoxFut<'a, Result<(), EditError>> {
        Box::pin(async move {
            let id = edit.source.channel_id;
            let active = self.select(id).ok_or(EditError::ChannelNotFound(id))?;
            verify_source(edit.source, active.config.id, edit.chat_id)?;
            if !self.current(&active) {
                return Err(EditError::ChannelNotFound(id));
            }
            active.adapter.edit_stored(edit).await
        })
    }
}

impl BindingComms for TelegramPublisher {
    fn active_channel<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move { Ok(self.view.active_channel(name).map(|active| active.config)) })
    }

    fn stored_channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(store::channel_by_name(&self.pool, name))
    }

    fn channel(&self, channel_id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            Ok(store::list_channels(&self.pool, false)
                .await?
                .into_iter()
                .find(|channel| channel.id == channel_id))
        })
    }

    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<BindingSession>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await?;
            let Some(row) = client.query_opt(
                "SELECT status, source, session_type, project_id, transcript_path FROM sessions \
                 WHERE id = $1 AND machine_id = $2", &[&session_id, &self.machine_id],
            ).await? else { return Ok(None); };
            Ok(Some(BindingSession {
                id: session_id,
                status: row.try_get("status")?,
                source: row.try_get("source")?,
                session_type: row.try_get("session_type")?,
                project_id: row.try_get("project_id")?,
                transcript_path: row.try_get("transcript_path")?,
            }))
        })
    }

    fn set_telegram_agent_target<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(store::set_telegram_agent_target(
            &self.pool,
            channel_id,
            conversation_id,
            session_id,
        ))
    }

    fn cancel_transcript_messages(&self, _: Uuid) -> BoxFut<'_, Result<(), StoreError>> {
        // The read-only question binding view never mutates a transcript queue.
        Box::pin(async { Ok(()) })
    }

    fn transcript_offset<'a>(&'a self, path: &'a str) -> BoxFut<'a, u64> {
        Box::pin(async move {
            tokio::fs::metadata(path)
                .await
                .map_or(0, |metadata| metadata.len())
        })
    }
}

fn enabled_telegram(channel: &ChannelConfig) -> bool {
    channel.enabled && channel.channel_type == TELEGRAM
}

fn verify_source(source: &CommsMessage, channel: Uuid, destination: &str) -> Result<(), EditError> {
    if source.channel_id == channel
        && source.direction == Direction::Outbound
        && source
            .platform_message_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        && !destination.is_empty()
        && source
            .metadata_json
            .get("platform_destination")
            .and_then(Value::as_str)
            == Some(destination)
    {
        Ok(())
    } else {
        Err(EditError::NotApplied(
            "stored Telegram message does not match the edit target".into(),
        ))
    }
}

fn platform(reason: &str) -> AdapterError {
    AdapterError::Platform(reason.into())
}

pub(super) fn binding_result<T>(
    result: Result<Option<T>, BindingError>,
) -> Result<Option<T>, StoreError> {
    match result {
        Ok(value) => Ok(value),
        Err(BindingError::Store(error)) => Err(error),
        Err(BindingError::Refused(_) | BindingError::Unsupported) => Ok(None),
    }
}
