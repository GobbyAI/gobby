use std::sync::Arc;

use chrono::Utc;
use gobby_core::postgres_pool::TransactionError;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::conversation::conversation_key;
use super::files::{ATTACHMENT_SHA256_KEY, AttachmentError, CapturedAttachments};
use super::{ForeignIdentity, HubInboundSink, InboundComms, STORAGE_UNAVAILABLE};
use crate::adapter::InboundMessage;
use crate::attachment_send::ATTACHMENT_CAP_KEY;
use crate::email::take_receipt;
use crate::inbound_access::is_operator_dm;
use crate::model::{ChannelConfig, CommsMessage, Direction, strip_sink_metadata};
use crate::polling::SinkError;
use crate::store::StoreError;

enum Outcome {
    Stored(CommsMessage),
    Duplicate(CommsMessage),
    Refused,
}

/// The callbacks a batch settled, each released when the batch ends however it ends: by its
/// commit in `dispatch_stored`, by an abandoned insert, or by the batch being dropped.
struct Settled<'a> {
    comms: &'a dyn InboundComms,
    rows: Vec<Uuid>,
}

impl Drop for Settled<'_> {
    fn drop(&mut self) {
        for id in self.rows.drain(..) {
            self.comms.release_callback(id);
        }
    }
}

impl HubInboundSink {
    pub(super) async fn handle_batch(
        &self,
        channel_name: &str,
        verified_channel_id: Option<Uuid>,
        messages: Vec<InboundMessage>,
    ) -> Result<Vec<InboundMessage>, SinkError> {
        let mut channel = self
            .comms
            .channel(channel_name)
            .await
            .map_err(|_| STORAGE_UNAVAILABLE)?
            .filter(|channel| {
                channel.enabled && verified_channel_id.is_none_or(|id| channel.id == id)
            })
            .ok_or(STORAGE_UNAVAILABLE)?;
        let mut handled = Vec::with_capacity(messages.len());
        let mut stored = Vec::new();
        let mut failed = false;
        let mut settled = Settled {
            comms: self.comms.as_ref(),
            rows: Vec::new(),
        };
        for mut message in messages {
            // Restored only once the row is stored, so refused mail is never marked read.
            let mut receipt = take_receipt(&mut message.metadata);
            if channel.channel_type != "email" {
                receipt.clear();
            }
            let outcome = self
                .process(&mut channel, &mut message, &mut settled.rows)
                .await;
            let outcome = match outcome {
                Err(error) if error.is::<ForeignIdentity>() => Ok(Outcome::Refused),
                outcome => outcome,
            };
            match outcome {
                Ok(Outcome::Stored(row)) => {
                    apply_stored(&mut message, &row, receipt);
                    stored.push(row);
                }
                Ok(Outcome::Duplicate(row)) => apply_stored(&mut message, &row, receipt),
                Ok(Outcome::Refused) => {
                    tracing::warn!(channel_id = %channel.id, delivery = ?message.platform_message_id, "communications inbound refused");
                }
                Err(_) => {
                    failed = true;
                    tracing::warn!(channel_id = %channel.id, delivery = ?message.platform_message_id, "communications inbound storage failed");
                    continue;
                }
            }
            handled.push(message);
        }
        self.dispatch_stored(&channel, stored).await;
        self.drain_channel(&channel).await?;
        if failed {
            return Err(STORAGE_UNAVAILABLE.into());
        }
        Ok(handled)
    }

    async fn process(
        &self,
        channel: &mut ChannelConfig,
        message: &mut InboundMessage,
        settled: &mut Vec<Uuid>,
    ) -> Result<Outcome, SinkError> {
        canonicalize(channel, message);
        let lock = match &message.platform_message_id {
            Some(id) => Some(
                self.deliveries
                    .get((channel.id, message.platform_destination.clone(), id.clone()))
                    .lock_owned()
                    .await,
            ),
            None => None,
        };
        if !self.admit(channel, message).await? {
            return Ok(Outcome::Refused);
        }
        if let Some(outcome) = self.incumbent(channel.id, message).await? {
            return Ok(outcome);
        }

        let mut row = CommsMessage {
            id: Uuid::new_v4(),
            channel_id: channel.id,
            direction: Direction::Inbound,
            content: message.content.clone(),
            content_type: message.content_type.clone(),
            created_at: Utc::now(),
            identity_id: None,
            platform_message_id: message.platform_message_id.clone(),
            platform_thread_id: message.platform_thread_id.clone(),
            session_id: None,
            status: "received".into(),
            error: None,
            metadata_json: Value::Object(message.metadata.clone()),
        };
        let callback = row.content_type == "callback";
        if callback {
            // Recorded first, so a settle cut off midway is released too.
            settled.push(row.id);
            if !self.comms.settle_callback(channel, &mut row).await? {
                return Ok(Outcome::Refused);
            }
        }
        let operator_dm = is_operator_dm(channel, message);
        let conversation = match conversation_key(&row.metadata_json) {
            Ok(key) => key,
            Err(_) => return Ok(Outcome::Refused),
        };
        (row.identity_id, row.session_id) = self
            .resolve_identity(channel, message, conversation.as_deref(), operator_dm)
            .await?;
        self.route(
            channel,
            &mut row,
            &message.platform_destination,
            conversation.as_deref(),
        )
        .await?;
        if operator_dm
            && !matches!(row.content_type.as_str(), "callback" | "reaction")
            && !is_agent_control(&row.content)
        {
            row.metadata_json["operator_pending"] = Value::Bool(true);
            if !matches!(
                row.metadata_json
                    .get("session_route")
                    .and_then(Value::as_str),
                Some("reply" | "attached")
            ) {
                row.session_id = None;
            }
        }
        if let (Some(session), Some(thread)) = (row.session_id, row.platform_thread_id.as_deref()) {
            self.comms.track_thread(channel.id, session, thread).await?;
        }

        if message.attachments.is_empty()
            && callback
            && row.metadata_json.get("callback_decision_id").is_some()
        {
            return Ok(self
                .comms
                .accept_callback(channel, &mut row)
                .await?
                .map_or(Outcome::Refused, Outcome::Stored));
        }
        let mut captured = match self.capture_attachments(channel, message).await {
            Ok(captured) => captured,
            Err(AttachmentError::Refused) => return Ok(Outcome::Refused),
            Err(error) => return Err(error.into()),
        };
        let voice = captured.as_mut().and_then(|captured| captured.voice.take());
        self.transcribe_voice(&mut row, voice).await;
        let stored = if let Some(captured) = captured {
            let digests: serde_json::Map<String, Value> = captured
                .files
                .iter()
                .map(|file| (file.id.to_string(), json!(file.sha256)))
                .collect();
            row.metadata_json[ATTACHMENT_SHA256_KEY] = Value::Object(digests);
            let comms = Arc::clone(&self.comms);
            // Keep custody until the transaction has returned even if a poll or request ends.
            let (stored, guard) = tokio::spawn(async move {
                let stored = comms.insert(&row, &captured.files).await;
                match &stored {
                    Ok(Some(_)) => captured.keep(),
                    Err(StoreError::Transaction(TransactionError::IndeterminateCommit(_))) => {
                        // A committed row may already reference these snapshots.
                        captured.keep();
                        tracing::warn!(
                            channel_id = %row.channel_id,
                            message_id = %row.id,
                            error_kind = "indeterminate_commit",
                            "communications inbound insert outcome unknown"
                        );
                    }
                    _ => {}
                }
                (stored, lock)
            })
            .await?;
            let _guard = guard;
            return self.after_insert(channel.id, message, stored?).await;
        } else {
            self.comms.insert(&row, &[]).await?
        };
        let _guard = lock;
        self.after_insert(channel.id, message, stored).await
    }

    async fn after_insert(
        &self,
        channel: Uuid,
        message: &InboundMessage,
        stored: Option<CommsMessage>,
    ) -> Result<Outcome, SinkError> {
        match stored {
            Some(row) => Ok(Outcome::Stored(row)),
            None => self
                .incumbent(channel, message)
                .await?
                .ok_or_else(|| STORAGE_UNAVAILABLE.into()),
        }
    }

    async fn incumbent(
        &self,
        channel: Uuid,
        message: &InboundMessage,
    ) -> Result<Option<Outcome>, SinkError> {
        let Some(id) = &message.platform_message_id else {
            return Ok(None);
        };
        Ok(self
            .comms
            .message_by_key(channel, &message.platform_destination, id)
            .await?
            .map(|row| match row.direction {
                Direction::Inbound => Outcome::Duplicate(row),
                Direction::Outbound => Outcome::Refused,
            }))
    }

    async fn capture_attachments(
        &self,
        channel: &ChannelConfig,
        message: &InboundMessage,
    ) -> Result<Option<CapturedAttachments>, AttachmentError> {
        if message.attachments.is_empty() {
            return Ok(None);
        }
        let active = self
            .channels
            .active_channel(&channel.name)
            .filter(|active| active.config.id == channel.id)
            .ok_or(AttachmentError::Failed(None))?;
        let cap = self
            .config
            .borrow()
            .active_values
            .get(ATTACHMENT_CAP_KEY)
            .and_then(Value::as_u64)
            .ok_or(AttachmentError::Failed(None))?;
        self.attachments
            .capture(
                active.adapter.as_ref(),
                &message.attachments,
                cap,
                message.metadata.get("voice_note").and_then(Value::as_bool) == Some(true),
            )
            .await
            .map(Some)
    }

    async fn dispatch_stored(&self, channel: &ChannelConfig, stored: Vec<CommsMessage>) {
        let mut events = Vec::with_capacity(stored.len());
        for row in stored {
            if row
                .metadata_json
                .get("operator_pending")
                .and_then(Value::as_bool)
                == Some(true)
            {
                continue;
            }
            match self.comms.handle_session_action(channel, &row).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => {
                    tracing::warn!(message_id = %row.id, "communications inbound action failed")
                }
            }
            events.push(row);
        }
        for row in events {
            if self.comms.emit_message_received(&row).await.is_err() {
                tracing::warn!(message_id = %row.id, "communications inbound event failed");
            }
        }
    }
}

fn canonicalize(channel: &ChannelConfig, message: &mut InboundMessage) {
    for key in [
        "channel_id",
        "chat_id",
        "external_user_id",
        "passive_context",
        "session_route",
        "operator_pending",
        "telegram_first_contact_bound",
        "callback_decision_id",
        "callback_answer_id",
    ] {
        message.metadata.remove(key);
    }
    strip_sink_metadata(&mut message.metadata);
    message.metadata.insert(
        "platform_channel_id".into(),
        json!(message.platform_destination),
    );
    message.metadata.insert(
        "platform_destination".into(),
        json!(message.platform_destination),
    );
    if channel.channel_type == "telegram" && !message.platform_destination.is_empty() {
        message
            .metadata
            .insert("chat_id".into(), json!(message.platform_destination));
    }
    if let Some(sender) = &message.sender {
        message
            .metadata
            .insert("external_user_id".into(), json!(sender.platform_user_id));
    }
}

/// Projects the stored row onto the message, with `receipt` in place of any the row holds.
fn apply_stored(message: &mut InboundMessage, row: &CommsMessage, receipt: Map<String, Value>) {
    // The source update id belongs to this delivery, including collisions with a prior row.
    let update_id = message.metadata.remove("telegram_update_id");
    message.content.clone_from(&row.content);
    message.content_type.clone_from(&row.content_type);
    message
        .platform_thread_id
        .clone_from(&row.platform_thread_id);
    message.metadata = row.metadata_json.as_object().cloned().unwrap_or_default();
    strip_sink_metadata(&mut message.metadata);
    take_receipt(&mut message.metadata);
    message.metadata.extend(receipt);
    if let Some(update_id) = update_id {
        message
            .metadata
            .insert("telegram_update_id".into(), update_id);
    }
}

/// Whether `content` is the `/agent` command, which never waits for the operator's agent.
pub fn is_agent_control(content: &str) -> bool {
    content
        .split_whitespace()
        .next()
        .and_then(|word| word.split('@').next())
        .is_some_and(|command| command.eq_ignore_ascii_case("/agent"))
}
