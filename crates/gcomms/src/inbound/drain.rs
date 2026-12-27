use gobby_core::route_family::BoxFut;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{HubInboundSink, STORAGE_UNAVAILABLE};
use crate::inbound_access::operator_sender;
use crate::model::{ChannelConfig, CommsMessage, Direction};
use crate::polling::SinkError;
use crate::store::StoreError;
use crate::telegram_actions::{LIVE_SESSION_STATUSES, conversation_key};
use crate::telegram_fallback::{FallbackComms, FallbackSession};
use crate::telegram_http::REQUEST_TIMEOUT;
use crate::telegram_questions::id_text;

pub(crate) const OPERATOR_QUESTION_KEY: &str = "operator_question";
/// Marks the waiting row whose offline period the operator was told about.
pub(crate) const OFFLINE_NOTICE_KEY: &str = "offline_notice";

/// Lists live sessions for one operator project in updated-at and ID descending order.
pub trait OperatorSessions: FallbackComms {
    fn live_project_sessions(
        &self,
        project_id: Uuid,
        limit: usize,
    ) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>>;
}

/// Who receives the operator's waiting messages. Only [`Self::Live`] takes them now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorTarget {
    Live(Uuid),
    /// The holder is offline and can resume, so the target and the messages are kept for it.
    Offline,
    /// No session is known to be coming back for the messages.
    Nobody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorQuestionFeedback {
    /// Never stored in a claim: the drain sends it for an [`OperatorTarget::Offline`] target.
    AgentOffline,
    AlreadyResolved,
    ChooseOther,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorQuestionClaim {
    Answer {
        message_id: Uuid,
        channel_id: Uuid,
        chat_id: String,
        thread_id: Option<String>,
        session_id: Uuid,
        interaction_id: Uuid,
        delivery_message_id: Uuid,
        question_index: usize,
        question_key: String,
    },
    Terminal {
        message_id: Uuid,
        channel_id: Uuid,
        chat_id: String,
        thread_id: Option<String>,
        session_id: Uuid,
        feedback: OperatorQuestionFeedback,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionRoute {
    NoMatch,
    Terminal(OperatorQuestionFeedback),
    Answer(OperatorQuestionClaim),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedQuestion {
    Applied,
    AlreadyApplied,
    Gone,
    Stale,
}

impl OperatorQuestionClaim {
    pub(crate) fn row_ids(&self) -> (Uuid, Uuid) {
        match self {
            Self::Answer {
                message_id,
                channel_id,
                ..
            }
            | Self::Terminal {
                message_id,
                channel_id,
                ..
            } => (*message_id, *channel_id),
        }
    }

    fn destination(&self) -> (&str, Option<&str>, Uuid) {
        match self {
            Self::Answer {
                chat_id,
                thread_id,
                session_id,
                ..
            }
            | Self::Terminal {
                chat_id,
                thread_id,
                session_id,
                ..
            } => (chat_id, thread_id.as_deref(), *session_id),
        }
    }

    fn from_stored(channel: &ChannelConfig, row: &CommsMessage, marker: &Value) -> Option<Self> {
        // A nullable thread is required even when its value is null.
        marker.get("thread_id")?;
        let claim: Self = serde_json::from_value(marker.clone()).ok()?;
        let (chat, thread, _) = claim.destination();
        (row.direction == Direction::Inbound
            && is_pending(row)
            && claim.row_ids() == (row.id, row.channel_id)
            && row.channel_id == channel.id
            && row
                .metadata_json
                .get("chat_id")
                .and_then(id_text)
                .as_deref()
                == Some(chat)
            && row
                .metadata_json
                .get("message_thread_id")
                .and_then(id_text)
                .as_deref()
                == thread)
            .then_some(claim)
    }
}

fn is_pending(row: &CommsMessage) -> bool {
    row.metadata_json
        .get("operator_pending")
        .and_then(Value::as_bool)
        == Some(true)
}

impl HubInboundSink {
    /// Drains the operator's durable messages for one channel.
    pub async fn drain_operator_messages(&self, channel_name: &str) -> Result<(), SinkError> {
        let Some(channel) = self.comms.channel(channel_name).await? else {
            return Ok(());
        };
        self.drain_channel(&channel).await
    }

    pub(super) async fn drain_channel(&self, channel: &ChannelConfig) -> Result<(), SinkError> {
        if !channel.enabled || operator_sender(channel).is_none() {
            return Ok(());
        }
        let gate = self.binding_lock(channel.id).await;
        let notice = self.drain_held(channel).await?;
        drop(gate);
        if let Some(row) = notice
            && let Some(chat) = row.metadata_json.get("chat_id").and_then(id_text)
        {
            let thread = row.metadata_json.get("message_thread_id").and_then(id_text);
            let send = self.comms.operator_question_feedback(
                channel,
                &chat,
                thread.as_deref(),
                OperatorQuestionFeedback::AgentOffline,
            );
            // A poll waits for its drain, and the client's retries can take minutes.
            if tokio::time::timeout(REQUEST_TIMEOUT, send).await.is_err() {
                tracing::warn!(channel_id = %channel.id, "communications offline notice timed out");
            }
        }
        Ok(())
    }

    /// Drains under the channel's binding lock. Returns the waiting row whose offline notice
    /// this drain claimed: the caller sends it once the lock is released.
    async fn drain_held(&self, channel: &ChannelConfig) -> Result<Option<CommsMessage>, SinkError> {
        let mut target = None;
        let mut offline_conversation = None;
        if let Some(conversation) = self.comms.operator_conversation(&channel.name).await? {
            match self
                .comms
                .reconcile_operator_target(channel, &conversation.conversation_id)
                .await?
            {
                OperatorTarget::Live(session) => target = Some(session),
                OperatorTarget::Offline => {
                    offline_conversation = Some(conversation.conversation_id);
                }
                OperatorTarget::Nobody => {}
            }
        }
        let mut oldest_waiting = None;
        for mut row in self.comms.recover_operator_messages(channel.id).await? {
            if let Some(marker) = row.metadata_json.get(OPERATOR_QUESTION_KEY) {
                self.dispatch_stored_claim(channel, &row, marker).await?;
                continue;
            }
            let reply = row
                .metadata_json
                .get("session_route")
                .and_then(Value::as_str)
                == Some("reply")
                && match row.session_id {
                    Some(session) => self.comms.session(session).await?.is_some_and(|session| {
                        session.terminal && LIVE_SESSION_STATUSES.contains(&session.status.as_str())
                    }),
                    None => false,
                };
            if !reply {
                let Some(session) = target else {
                    if oldest_waiting.is_none()
                        && offline_conversation.is_some()
                        && conversation_key(&row.metadata_json) == offline_conversation
                    {
                        oldest_waiting = Some(row);
                    }
                    continue;
                };
                row.session_id = Some(session);
                row.metadata_json["session_route"] = json!("attached");
            }
            let claim = match self.comms.classify_operator_question(channel, &row).await? {
                QuestionRoute::NoMatch => {
                    self.comms.handle_operator_action(channel, &row).await?;
                    if self
                        .comms
                        .get_message(row.id)
                        .await?
                        .as_ref()
                        .is_some_and(is_pending)
                    {
                        break;
                    }
                    continue;
                }
                QuestionRoute::Terminal(feedback) => OperatorQuestionClaim::Terminal {
                    message_id: row.id,
                    channel_id: row.channel_id,
                    chat_id: row
                        .metadata_json
                        .get("chat_id")
                        .and_then(id_text)
                        .ok_or(STORAGE_UNAVAILABLE)?,
                    thread_id: row.metadata_json.get("message_thread_id").and_then(id_text),
                    session_id: row.session_id.ok_or(STORAGE_UNAVAILABLE)?,
                    feedback,
                },
                QuestionRoute::Answer(claim) => claim,
            };
            if self.comms.claim_operator_question(&claim).await? {
                self.dispatch_claim(channel, &row, &claim).await?;
            } else if let Some(stored) = self.comms.get_message(row.id).await?.filter(is_pending)
                && let Some(marker) = stored.metadata_json.get(OPERATOR_QUESTION_KEY)
            {
                self.dispatch_stored_claim(channel, &stored, marker).await?;
            }
        }
        let (Some(row), Some(conversation)) = (oldest_waiting, offline_conversation) else {
            return Ok(None);
        };
        if row.metadata_json.get(OFFLINE_NOTICE_KEY).is_some() {
            return Ok(None);
        }
        match self
            .comms
            .claim_offline_notice(channel.id, &conversation, row.id)
            .await
        {
            Ok(claimed) => Ok(claimed.then_some(row)),
            // The messages are safe without the notice, and the next drain claims it again.
            Err(_) => {
                tracing::warn!(channel_id = %channel.id, "communications offline notice claim failed");
                Ok(None)
            }
        }
    }

    async fn dispatch_stored_claim(
        &self,
        channel: &ChannelConfig,
        row: &CommsMessage,
        marker: &Value,
    ) -> Result<(), SinkError> {
        let Some(claim) = OperatorQuestionClaim::from_stored(channel, row, marker) else {
            tracing::warn!(message_id = %row.id, error_kind = "invalid_question_claim", "communications operator claim rejected");
            return Ok(());
        };
        self.dispatch_claim(channel, row, &claim).await
    }

    async fn dispatch_claim(
        &self,
        channel: &ChannelConfig,
        row: &CommsMessage,
        claim: &OperatorQuestionClaim,
    ) -> Result<(), SinkError> {
        let (chat, thread, session) = claim.destination();
        let feedback = match claim {
            OperatorQuestionClaim::Terminal { feedback, .. } => *feedback,
            OperatorQuestionClaim::Answer { .. } => {
                match self
                    .comms
                    .apply_operator_question(channel, row, claim)
                    .await?
                {
                    AppliedQuestion::Applied | AppliedQuestion::AlreadyApplied => {
                        OperatorQuestionFeedback::None
                    }
                    AppliedQuestion::Gone | AppliedQuestion::Stale => {
                        OperatorQuestionFeedback::AlreadyResolved
                    }
                }
            }
        };
        self.comms
            .complete_operator_message(row.id, session)
            .await?;
        if feedback != OperatorQuestionFeedback::None {
            self.comms
                .operator_question_feedback(channel, chat, thread, feedback)
                .await;
        }
        Ok(())
    }
}
