//! The daemon's own answers to the Telegram action controller: accepted messages go to session
//! mailboxes and wake their seats.

use std::sync::Arc;

use gobby_agents::messaging::operator::{OperatorDelivery, OperatorMailbox};
use gobby_agents::messaging::{Mailbox, WakeDispatcher};
use gobby_comms::adapter::AdapterError;
use gobby_comms::inbound::OperatorQuestionFeedback;
use gobby_comms::model::{ChannelConfig, CommsMessage};
use gobby_comms::polling::SinkError;
use gobby_comms::responder::CommunicationsResponder;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_actions::{
    ActionComms, ActionError, ActionSession, MailboxDelivery, MailboxReceipt, OperatorConversation,
    StoredAttachment,
};
use gobby_comms::telegram_questions::QuestionComms;
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::RuntimeView;
use super::operator_io::NativeOperator;
use super::telegram::TelegramComms;

pub(super) struct NativeActions {
    pool: Arc<Pool>,
    machine_id: Uuid,
    view: Arc<RuntimeView>,
    telegram: Arc<TelegramComms>,
    operator: Arc<NativeOperator>,
    responder: Option<Arc<CommunicationsResponder>>,
    mailbox: OperatorMailbox,
}

impl NativeActions {
    pub(super) fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        view: Arc<RuntimeView>,
        telegram: Arc<TelegramComms>,
        operator: Arc<NativeOperator>,
        responder: Option<Arc<CommunicationsResponder>>,
        wakes: Arc<dyn WakeDispatcher>,
    ) -> Self {
        let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), wakes));
        Self {
            pool,
            machine_id,
            view,
            telegram,
            operator,
            responder,
            mailbox: OperatorMailbox::new(mailbox, machine_id),
        }
    }

    /// The machine's system session, which sends every delivery.
    pub(super) fn sender(&self) -> Uuid {
        system_session_id(self.machine_id)
    }

    /// The channel's waiting messages. A delivery that committed without being settled sends
    /// the wake it still owes before it is settled, since nothing retries it afterwards.
    pub(super) async fn recover(&self, channel_id: Uuid) -> Result<Vec<CommsMessage>, SinkError> {
        let unsettled = store::unsettled_operator_deliveries(&self.pool, channel_id).await?;
        if !unsettled.is_empty() {
            self.mailbox.wake(&unsettled).await?;
        }
        Ok(store::recover_operator_messages(&self.pool, channel_id).await?)
    }

    pub(super) async fn question_feedback(
        &self,
        channel: &ChannelConfig,
        chat_id: &str,
        thread_id: Option<&str>,
        feedback: OperatorQuestionFeedback,
    ) {
        let Some(text) = feedback.text() else { return };
        let mut metadata = Map::from_iter([("platform_destination".into(), json!(chat_id))]);
        if let Some(thread) = thread_id {
            metadata.insert("thread_id".into(), json!(thread));
        }
        let sent = self
            .telegram
            .send_question_feedback(&channel.name, channel.id, text, metadata)
            .await;
        if sent.is_err() {
            tracing::warn!(channel_id = %channel.id, "could not send operator feedback");
        }
    }
}

/// Python's `is_terminal_session`: a CLI seat, not a comms, web-chat or system session.
pub(super) fn is_terminal_session(source: &str, session_type: Option<&str>) -> bool {
    session_type != Some("web_chat")
        && !matches!(source, "comms" | "web-chat" | "web_chat" | "system")
}

/// The session `id` of this machine, with the fields the action controller reads.
pub(super) async fn action_session(
    pool: &Pool,
    machine_id: Uuid,
    id: Uuid,
) -> Result<Option<ActionSession>, StoreError> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT seq_num, status, session_type, source FROM sessions \
             WHERE id = $1 AND machine_id = $2",
            &[&id, &machine_id],
        )
        .await?;
    row.map(|row| {
        Ok(ActionSession {
            id,
            seq_num: row.try_get::<_, Option<i32>>("seq_num")?.map(i64::from),
            status: row.try_get("status")?,
            terminal: is_terminal_session(row.try_get("source")?, row.try_get("session_type")?),
        })
    })
    .transpose()
}

impl ActionComms for NativeActions {
    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move { Ok(self.view.active_channel(name).map(|active| active.config)) })
    }

    fn resolve_session_reference<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        Box::pin(self.pool.transaction(None, async move |tx| {
            Ok(
                match resolve_session_ref(tx, reference, project_id).await? {
                    SessionReference::Found(session) => Some(session),
                    _ => None,
                },
            )
        }))
    }

    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<ActionSession>, StoreError>> {
        Box::pin(action_session(&self.pool, self.machine_id, session_id))
    }

    fn mailbox_send(
        &self,
        delivery: MailboxDelivery,
    ) -> BoxFut<'_, Result<MailboxReceipt, ActionError>> {
        Box::pin(async move {
            let delivered = self
                .mailbox
                .deliver(OperatorDelivery {
                    message_id: delivery.message_id.unwrap_or_else(Uuid::new_v4),
                    recipient: delivery.target_session_id,
                    content: delivery.content,
                    metadata: delivery.metadata,
                    operator_comms: delivery.replace_composer,
                })
                .await
                .map_err(|_| ActionError::Mailbox)?;
            Ok(MailboxReceipt {
                recipient: delivered.recipient,
                wake_results: delivered
                    .wakes
                    .into_iter()
                    .map(|wake| {
                        json!({
                            "session_id": wake.session_id.to_string(),
                            "delivered": wake.delivered,
                        })
                    })
                    .collect(),
            })
        })
    }

    fn wake_committed(&self, message_id: Uuid) -> BoxFut<'_, Result<(), ActionError>> {
        Box::pin(async move {
            self.mailbox
                .wake(&[message_id])
                .await
                .map(|_| ())
                .map_err(|_| ActionError::Mailbox)
        })
    }

    fn will_respond<'a>(&'a self, message: &'a CommsMessage) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match &self.responder {
                Some(responder) => responder.will_respond(message).await,
                None => false,
            }
        })
    }

    fn operator_conversation<'a>(
        &'a self,
        channel_name: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        Box::pin(self.operator.operator_conversation(channel_name))
    }

    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(store::message_by_platform_id(
            &self.pool,
            channel_name,
            platform_message_id,
            None,
            None,
        ))
    }

    fn list_attachments(
        &self,
        message_id: Uuid,
    ) -> BoxFut<'_, Result<Vec<StoredAttachment>, StoreError>> {
        Box::pin(store::message_attachments(
            &self.pool,
            self.machine_id,
            message_id,
        ))
    }

    fn complete_operator_message(
        &self,
        message_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(store::complete_operator_message(
            &self.pool, message_id, session_id,
        ))
    }

    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            QuestionComms::send_message(
                self.telegram.as_ref(),
                channel_name,
                content,
                session_id,
                metadata,
            )
            .await
            .map(|_| ())
        })
    }
}
