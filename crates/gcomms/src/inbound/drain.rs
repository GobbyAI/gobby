use gobby_core::route_family::BoxFut;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::HubInboundSink;
use crate::polling::SinkError;
use crate::store::StoreError;
use crate::telegram_fallback::{FallbackComms, FallbackSession};

/// Lists live sessions for one operator project in updated-at and ID descending order.
pub trait OperatorSessions: FallbackComms {
    fn live_project_sessions(
        &self,
        project_id: Uuid,
        limit: usize,
    ) -> BoxFut<'_, Result<Vec<FallbackSession>, StoreError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorQuestionFeedback {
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

impl HubInboundSink {
    /// Drains the operator's durable messages for one channel.
    pub async fn drain_operator_messages(&self, _channel_name: &str) -> Result<(), SinkError> {
        Ok(())
    }
}
