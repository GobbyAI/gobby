//! Exact-thread queue actions and bounded full turn history for a verified attachment.

use std::fmt;

use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{ClientError, CodexClient};

mod quiesce;

#[derive(Debug, thiserror::Error)]
pub enum CodexThreadActionError {
    #[error("Codex refused the thread action with code {code}")]
    Refused { code: i64 },
    /// A malformed result after a mutation may represent a committed action.
    /// Reconcile before retrying, just as for an unknown outcome.
    #[error("Invalid Codex thread action reply")]
    InvalidReply,
    /// Transport loss and timeouts cannot show whether Codex performed a mutation.
    #[error("Codex thread action outcome is unknown")]
    UnknownOutcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedSubmission {
    #[serde(deserialize_with = "nonempty_id")]
    pub id: String,
    #[serde(deserialize_with = "nonempty_id")]
    pub client_user_message_id: String,
    input: Vec<QueueInput>,
}

impl fmt::Debug for QueuedSubmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueuedSubmission").finish_non_exhaustive()
    }
}

impl QueuedSubmission {
    pub fn is_exact_text(&self, expected: &str) -> bool {
        matches!(
            self.input.as_slice(),
            [QueueInput::Text { text, text_elements }]
                if text == expected && text_elements.is_empty()
        )
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum QueueInput {
    Text {
        text: String,
        text_elements: Vec<Value>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueAddReply {
    queued_submission: QueuedSubmission,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuePage {
    pub data: Vec<QueuedSubmission>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub next_cursor: Option<String>,
}

impl fmt::Debug for QueuePage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueuePage").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct QueueDeleteReply {
    deleted: bool,
}

#[derive(Deserialize)]
pub struct RecentTurn {
    #[serde(deserialize_with = "nonempty_id")]
    pub id: String,
    items: Vec<HistoryItem>,
}

impl fmt::Debug for RecentTurn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecentTurn").finish_non_exhaustive()
    }
}

impl RecentTurn {
    pub fn has_client_user_message(&self, expected: &str) -> bool {
        self.items.iter().any(|item| {
            matches!(item, HistoryItem::UserMessage { client_id: Some(id) } if id == expected)
        })
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum HistoryItem {
    UserMessage {
        client_id: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct RecentTurnsReply {
    data: Vec<RecentTurn>,
}

fn nonempty_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let id = String::deserialize(deserializer)?;
    if id.is_empty() {
        return Err(serde::de::Error::custom("empty Codex identifier"));
    }
    Ok(id)
}

impl CodexClient {
    pub async fn queue_add_text(
        &self,
        thread_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<QueuedSubmission, CodexThreadActionError> {
        let reply: QueueAddReply = self
            .thread_action(
                "thread/queue/add",
                json!({
                    "threadId": thread_id,
                    "clientUserMessageId": message_id,
                    "input": [{"type": "text", "text": text, "text_elements": []}],
                }),
            )
            .await?;
        let submission = reply.queued_submission;
        if submission.client_user_message_id != message_id || !submission.is_exact_text(text) {
            return Err(CodexThreadActionError::InvalidReply);
        }
        Ok(submission)
    }

    pub async fn queue_list(
        &self,
        thread_id: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<QueuePage, CodexThreadActionError> {
        let mut params = json!({"threadId": thread_id, "limit": limit});
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        self.thread_action("thread/queue/list", params).await
    }

    pub async fn queue_delete(
        &self,
        thread_id: &str,
        submission_id: &str,
    ) -> Result<bool, CodexThreadActionError> {
        let reply: QueueDeleteReply = self
            .thread_action(
                "thread/queue/delete",
                json!({"threadId": thread_id, "queuedSubmissionId": submission_id}),
            )
            .await?;
        Ok(reply.deleted)
    }

    pub async fn recent_turns(
        &self,
        thread_id: &str,
        limit: u32,
    ) -> Result<Vec<RecentTurn>, CodexThreadActionError> {
        let reply: RecentTurnsReply = self
            .thread_action(
                "thread/turns/list",
                json!({
                    "threadId": thread_id,
                    "sortDirection": "desc",
                    "itemsView": "full",
                    "limit": limit,
                }),
            )
            .await?;
        Ok(reply.data)
    }

    async fn thread_action<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, CodexThreadActionError> {
        let reply = match self.shared.request(method, params).await {
            Ok(reply) => reply,
            // The shared decoder uses code zero when the provider sent no valid code.
            Err(ClientError::Protocol { code: 0, .. }) => {
                return Err(CodexThreadActionError::InvalidReply);
            }
            Err(ClientError::Protocol { code, .. }) => {
                return Err(CodexThreadActionError::Refused { code });
            }
            Err(_) => return Err(CodexThreadActionError::UnknownOutcome),
        };
        serde_json::from_value(reply).map_err(|_| CodexThreadActionError::InvalidReply)
    }
}
