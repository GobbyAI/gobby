use serde::Deserialize;
use serde_json::json;

use super::{ClientError, CodexClient};

/// State of the exact stored root thread returned by a passive connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexThreadMetadata {
    Idle,
    Active {
        waiting_on_approval: bool,
        waiting_on_user_input: bool,
    },
    NotLoaded,
    SystemError,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Status {
    Idle,
    Active {
        #[serde(rename = "activeFlags")]
        flags: Vec<ActiveFlag>,
    },
    NotLoaded,
    SystemError,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum ActiveFlag {
    WaitingOnApproval,
    WaitingOnUserInput,
}

impl CodexClient {
    /// Read thread metadata without loading, resuming, or subscribing to a thread.
    pub async fn passive_thread_metadata(
        &self,
        thread_id: &str,
    ) -> Result<CodexThreadMetadata, ClientError> {
        if !self.shared.is_passive() || thread_id.is_empty() {
            return Err(ClientError::Refused(
                "Codex metadata requires a passive connection and an exact thread ID".into(),
            ));
        }
        let mut response = self
            .shared
            .request(
                "thread/read",
                json!({"threadId": thread_id, "includeTurns": false}),
            )
            .await
            .map_err(|_| ClientError::Refused("Codex passive metadata read failed".into()))?;
        let malformed = || {
            ClientError::Refused("Codex metadata did not establish the exact stored thread".into())
        };
        let thread = response.get_mut("thread").ok_or_else(malformed)?;
        if thread["id"].as_str() != Some(thread_id)
            || thread["ephemeral"].as_bool() != Some(false)
            || !thread["parentThreadId"].is_null()
            || !thread["turns"].as_array().is_some_and(Vec::is_empty)
        {
            return Err(malformed());
        }
        let status = thread.get_mut("status").ok_or_else(malformed)?;
        let status = serde_json::from_value(status.take()).map_err(|_| malformed())?;
        Ok(match status {
            Status::Idle => CodexThreadMetadata::Idle,
            Status::Active { flags } => CodexThreadMetadata::Active {
                waiting_on_approval: flags.contains(&ActiveFlag::WaitingOnApproval),
                waiting_on_user_input: flags.contains(&ActiveFlag::WaitingOnUserInput),
            },
            Status::NotLoaded => CodexThreadMetadata::NotLoaded,
            Status::SystemError => CodexThreadMetadata::SystemError,
        })
    }
}
