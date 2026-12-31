//! The channel side of the chat responder: replies, typing, reactions and decision statuses over
//! the daemon's own channels. Dormant until the daemon runs the responder.

use std::sync::Arc;

use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::responder::{PlatformError, ResponderComms, ResponderContext};
use gobby_comms::runtime::{ActiveChannel, ActiveChannels};
use gobby_comms::store::{self, MessageQuery, StoreError};
use gobby_comms::telegram_decisions::{DecisionContext, DecisionError, publish_answer_status};
use gobby_comms::telegram_questions::QuestionComms;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::RuntimeView;
use super::chat_backend::ChatComms;
use super::chat_transport::reply_metadata;
use super::outbound::{NativeSend, NewFile, Outgoing};
use super::telegram::TelegramComms;

#[cfg(test)]
mod telegram_reply_tests;

/// Speech was available but did not produce a voice note.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Telegram reply speech failed")]
pub struct TelegramReplySpeechError;

/// Supplies Telegram-ready Ogg Opus audio for the current speech provider.
pub trait TelegramReplySpeech: Send + Sync {
    /// Returns `Ok(None)` when the current configuration has no provider.
    fn synthesize_ogg<'a>(
        &'a self,
        text: &'a str,
    ) -> BoxFut<'a, Result<Option<Vec<u8>>, TelegramReplySpeechError>>;
}

/// The attachment and attribution for one completed Telegram chat reply.
pub struct TelegramVoiceNote<'a> {
    pub caption: &'a str,
    pub session: Option<Uuid>,
    pub filename: &'static str,
    pub content_type: &'static str,
    pub metadata: Map<String, Value>,
    pub bytes: Vec<u8>,
}

/// Sends a voice note through the channel that admitted the turn.
pub trait TelegramVoiceDelivery: Send + Sync {
    /// Succeeds when the recorded attachment message has status `sent`.
    fn send_voice_note<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        note: TelegramVoiceNote<'a>,
    ) -> BoxFut<'a, Result<(), PlatformError>>;
}

pub(super) struct TelegramReplyVoice {
    speech: Arc<dyn TelegramReplySpeech>,
    delivery: Arc<dyn TelegramVoiceDelivery>,
}

impl TelegramReplyVoice {
    pub(super) fn new(
        speech: Arc<dyn TelegramReplySpeech>,
        delivery: Arc<dyn TelegramVoiceDelivery>,
    ) -> Self {
        Self { speech, delivery }
    }

    pub(super) async fn try_send(
        &self,
        context: &ResponderContext,
        caption: &str,
        session: Option<Uuid>,
    ) -> bool {
        let bytes = match self.speech.synthesize_ogg(caption).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(%error, "could not synthesize a Telegram voice note; falling back to text");
                return false;
            }
        };
        let note = TelegramVoiceNote {
            caption,
            session,
            filename: "reply.ogg",
            content_type: "audio/ogg",
            metadata: Map::from_iter([
                (
                    "platform_destination".into(),
                    Value::String(context.conversation_id.clone()),
                ),
                (
                    "thread_id".into(),
                    context
                        .message
                        .platform_thread_id
                        .clone()
                        .map_or(Value::Null, Value::String),
                ),
                ("voice_note".into(), Value::Bool(true)),
            ]),
            bytes,
        };
        if self
            .delivery
            .send_voice_note(&context.channel, note)
            .await
            .is_err()
        {
            tracing::warn!("could not send a Telegram voice note; falling back to text");
            return false;
        }
        true
    }
}

pub(super) struct NativeChatComms {
    pub(super) pool: Arc<Pool>,
    pub(super) view: Arc<RuntimeView>,
    pub(super) sender: NativeSend,
    pub(super) telegram: TelegramComms,
    /// Reads and shows decisions. Nothing answers one through it.
    pub(super) decisions: DecisionContext,
}

impl NativeChatComms {
    fn active(&self, name: &str) -> Result<ActiveChannel, PlatformError> {
        self.view
            .active_channel(name)
            .filter(|channel| channel.config.enabled)
            .ok_or(PlatformError)
    }

    /// Sends and stores a text for the conversation, and the thread, that `metadata` names.
    async fn deliver(
        &self,
        original: &ChannelConfig,
        content: &str,
        session: Option<Uuid>,
        mut metadata: Map<String, Value>,
    ) -> Result<(), PlatformError> {
        let channel = self.active(&original.name)?;
        if channel.config.id != original.id || channel.config.channel_type != original.channel_type
        {
            return Err(PlatformError);
        }
        let label = self
            .telegram
            .publisher()
            .sender_label(&channel.config, session)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "could not read a reply's sender label");
                PlatformError
            })?;
        if let Some(label) = label {
            metadata.insert("telegram_sender_label".into(), Value::String(label));
        }
        let outgoing = Outgoing::text(content, session, metadata, None);
        match self.sender.deliver(channel, outgoing).await {
            Ok(message) if message.status == "sent" => Ok(()),
            // The sender logged why.
            _ => Err(PlatformError),
        }
    }
}

impl TelegramVoiceDelivery for NativeChatComms {
    fn send_voice_note<'a>(
        &'a self,
        original: &'a ChannelConfig,
        note: TelegramVoiceNote<'a>,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let channel = self.active(&original.name)?;
            if channel.config.id != original.id || channel.config.channel_type != "telegram" {
                return Err(PlatformError);
            }
            let session = note.session.map(|session| session.to_string());
            let file = NewFile {
                filename: note.filename.into(),
                content_type: note.content_type.into(),
                bytes: note.bytes,
            };
            match self
                .sender
                .send_file(
                    channel,
                    session.as_deref(),
                    note.caption,
                    note.metadata,
                    file,
                )
                .await
            {
                Ok((message, _)) if message.status == "sent" => Ok(()),
                _ => Err(PlatformError),
            }
        })
    }
}

impl ChatComms for NativeChatComms {
    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>> {
        self.telegram.attached_destination(channel_id, session_id)
    }

    fn send_reply<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(self.deliver(channel, content, session_id, metadata))
    }

    fn send_typing<'a>(
        &'a self,
        context: &'a ResponderContext,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let channel = self.active(&context.channel.name)?;
            let thread = context.message.platform_thread_id.as_deref();
            let shown = channel
                .adapter
                .send_typing(&context.conversation_id, thread);
            shown.await.map_err(|error| {
                tracing::debug!(%error, "could not show the typing state");
                PlatformError
            })
        })
    }

    fn list_messages(
        &self,
        query: MessageQuery,
    ) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move { store::list_messages(&self.pool, &query).await })
    }
}

impl ResponderComms for NativeChatComms {
    fn channel(&self, id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            let channels = self.view.active_channels();
            let mut configured = channels.into_iter().map(|channel| channel.config);
            Ok(configured.find(|channel| channel.id == id && channel.enabled))
        })
    }

    fn send<'a>(
        &'a self,
        context: &'a ResponderContext,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let session_id = context.message.session_id;
            let tracked;
            let thread = if context.channel.channel_type == "telegram" {
                tracked = session_id
                    .and_then(|session| self.sender.tracked_thread(context.channel.id, session));
                tracked.as_deref()
            } else {
                context.message.platform_thread_id.as_deref()
            };
            let metadata = reply_metadata(context, thread);
            self.deliver(&context.channel, content, session_id, metadata)
                .await
        })
    }

    fn set_reaction<'a>(
        &'a self,
        channel: &'a str,
        conversation_id: &'a str,
        platform_message_id: &'a str,
        reaction: Option<&'a str>,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let channel = self.active(channel)?;
            let set = channel
                .adapter
                .set_reaction(conversation_id, platform_message_id, reaction);
            set.await.map_err(|error| {
                tracing::debug!(%error, "could not set a reaction");
                PlatformError
            })
        })
    }

    fn show_status<'a>(
        &'a self,
        answer: &'a CommsMessage,
    ) -> BoxFut<'a, Result<(), DecisionError>> {
        Box::pin(publish_answer_status(
            &self.decisions,
            self.telegram.publisher(),
            answer,
        ))
    }
}
