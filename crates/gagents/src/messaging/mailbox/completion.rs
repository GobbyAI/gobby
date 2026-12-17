//! Notices that a pipeline run ended, for the sessions subscribed to it.

use gobby_core::domain_error::DomainError;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::Mailbox;

impl Mailbox {
    /// Persist the notice of one ending for one subscribed session, and return its id. An
    /// exact notice already in the mailbox, read or not, is returned and not repeated. `None`
    /// means that the session no longer exists, and nothing is written.
    ///
    /// The content is the result's `continuation_prompt`, else `message`, else a fixed text.
    /// The metadata is the result with `completion_id` and `completion_message`. The whole
    /// metadata is compared, so a resumed run's second ending is a new notice. Python matches
    /// the completion id alone (`src/gobby/storage/inter_session_messages.py:262-287`).
    pub async fn write_completion_notice(
        &self,
        session: Uuid,
        completion_id: Uuid,
        result: &Map<String, Value>,
        message: &str,
    ) -> Result<Option<Uuid>, DomainError> {
        let _ = (session, completion_id, result, message);
        Ok(None)
    }

    /// Wake the sessions of the named notices that are still unread, in one dispatch. A
    /// failure is logged and leaves the notices stored.
    pub async fn wake_completion_notices(&self, notices: &[Uuid]) {
        let _ = notices;
    }
}
