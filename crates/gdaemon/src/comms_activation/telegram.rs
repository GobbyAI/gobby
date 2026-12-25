//! Dormant native Telegram question, decision and chat services.

mod decision_callbacks;
mod sender_label;

use std::sync::Arc;

use chrono::Utc;
use gobby_chat::{caller_turn::CallerTurn, ws_heartbeat::ChatRuntime};
use gobby_comms::adapter::{AdapterError, OutboundMessage};
use gobby_comms::attachments::{BindingComms, BindingError, BindingSession, ConversationBindings};
use gobby_comms::decision_store::HubDecisionStore;
use gobby_comms::inbound::InboundCall;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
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

use super::RuntimeView;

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
            if channel.channel_type != "telegram"
                || !channel.enabled
                || channel.id != message.channel_id
                || message.direction != Direction::Inbound
                || message.content_type != "text"
                || message
                    .metadata_json
                    .get("conversation_type")
                    .and_then(Value::as_str)
                    != Some("private")
            {
                return Ok(false);
            }
            let (Some(identity), Some(destination)) = (
                message.identity_id,
                message
                    .metadata_json
                    .get("platform_destination")
                    .and_then(Value::as_str),
            ) else {
                return Ok(false);
            };
            let Some(sender) = self.sender(channel.id, identity).await? else {
                return Ok(false);
            };
            let Some(caller) = self
                .inputs
                .policy
                .caller(channel.id, &sender, destination)
                .await?
            else {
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
}

impl TelegramComms {
    pub(super) fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        view: Arc<RuntimeView>,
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

    async fn bindings(&self, channel_id: Uuid) -> Result<ConversationBindings, StoreError> {
        let bindings = ConversationBindings::new(self.publisher.clone());
        if let Some(channel) = self
            .publisher
            .channel(channel_id)
            .await?
            .filter(enabled_telegram)
        {
            bindings.restore_telegram_targets(&channel).await;
        }
        Ok(bindings)
    }

    async fn send(
        &self,
        active: ActiveChannel,
        content: &str,
        session_id: Option<Uuid>,
        mut metadata: Map<String, Value>,
    ) -> Result<CommsMessage, AdapterError> {
        let destination = metadata
            .get("platform_destination")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| platform("Telegram destination is unavailable"))?
            .to_owned();
        let thread = metadata
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = Uuid::new_v4();
        if let Some(label) = self
            .publisher
            .sender_label(&active.config, session_id)
            .await
            .map_err(|_| platform("could not read the Telegram sender label"))?
        {
            metadata.insert("telegram_sender_label".into(), Value::String(label));
        }
        let outbound = OutboundMessage {
            platform_destination: destination,
            platform_thread_id: thread.clone(),
            content: content.to_owned(),
            content_type: "text".into(),
            id: Some(id.to_string()),
            session_id: session_id.map(|id| id.to_string()),
            metadata,
        };
        if !self.publisher.current(&active) {
            return Err(platform("Telegram channel is unavailable"));
        }
        let platform_message_id = active
            .adapter
            .outbound(&outbound)
            .await
            .map_err(|_| platform("Telegram message could not be sent"))?
            .filter(|id| !id.is_empty())
            .ok_or_else(|| platform("Telegram message could not be sent"))?;
        let message = CommsMessage {
            id,
            channel_id: active.config.id,
            direction: Direction::Outbound,
            content: outbound.content,
            created_at: Utc::now(),
            identity_id: None,
            content_type: outbound.content_type,
            platform_message_id: Some(platform_message_id),
            platform_thread_id: thread,
            session_id,
            status: "sent".into(),
            error: None,
            metadata_json: Value::Object(outbound.metadata),
        };
        self.publisher
            .pool
            .transaction(None, async |tx| {
                store::insert_message_in(tx, &message)
                    .await
                    .map(|(stored, _)| stored)
            })
            .await
            .map_err(|_: StoreError| platform("could not store the Telegram message"))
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
    view: Arc<RuntimeView>,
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

fn binding_result<T>(result: Result<Option<T>, BindingError>) -> Result<Option<T>, StoreError> {
    match result {
        Ok(value) => Ok(value),
        Err(BindingError::Store(error)) => Err(error),
        Err(BindingError::Refused(_) | BindingError::Unsupported) => Ok(None),
    }
}
