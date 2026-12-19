//! The provider-error resume a seat queues to itself after a retryable provider failure, as
//! Python's `_resume_provider_failure` persists it through `persist_completion_notification`
//! (wake_notifications.py:70) before its live wake.

use gobby_core::domain_error::DomainError;
use uuid::Uuid;

use super::Mailbox;

/// One provider-error resume: the failed turn's generation, the attempt it retries, the
/// provider error type and the exact resume prompt.
#[derive(Clone, Copy, Debug)]
pub struct ProviderErrorResume<'a> {
    pub session_id: Uuid,
    pub generation: i64,
    pub attempts: u64,
    pub error_type: &'a str,
    pub prompt: &'a str,
}

impl Mailbox {
    /// Queues the resume prompt as a self-origin `provider_error_resume` row, once per
    /// (session, generation, attempts). Returns the new row's id, the existing row's id on a
    /// replay, or `None` when the session does not exist. It dispatches no wake.
    pub async fn write_provider_error_resume(
        &self,
        _resume: ProviderErrorResume<'_>,
    ) -> Result<Option<Uuid>, DomainError> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anyhow::Result;
    use serde_json::json;
    use uuid::Uuid;

    use super::ProviderErrorResume;
    use crate::messaging::mailbox::Mailbox;
    use crate::messaging::mailbox_support::{Fixture, RecordingWake};

    const PROMPT: &str = "The previous turn stopped because of a temporary provider API error. \
                          Continue the interrupted work.";

    fn resume(session_id: Uuid, attempts: u64) -> ProviderErrorResume<'static> {
        ProviderErrorResume {
            session_id,
            generation: 7,
            attempts,
            error_type: "overloaded_error",
            prompt: PROMPT,
        }
    }

    /// The row carries Python's fields: self-origin, the prompt as content, normal priority,
    /// and metadata {message_type, completion_id, error_type, completion_message}.
    #[tokio::test]
    async fn a_resume_queues_one_self_origin_row_with_python_fields() -> Result<()> {
        let fixture = Fixture::open().await?;
        let session = fixture.message().await?.to_session;
        let pool = Arc::new(fixture.pool);
        let wake = RecordingWake::new(pool.clone(), vec![], false);
        let mailbox = Mailbox::new(pool, wake.clone());

        let id = mailbox
            .write_provider_error_resume(resume(session, 2))
            .await?;
        let Some(id) = id else {
            anyhow::bail!("a resume for a live session returns its row id");
        };
        let Some(row) = mailbox.get(id).await? else {
            anyhow::bail!("the resume row commits before return");
        };
        assert_eq!(row.from_session, session);
        assert_eq!(row.to_session, session);
        assert_eq!(row.content, PROMPT);
        assert_eq!(row.message_type, "provider_error_resume");
        assert_eq!(row.priority, "normal");
        assert_eq!(row.delivered_at, None);
        assert_eq!(
            row.metadata,
            Some(json!({
                "message_type": "provider_error_resume",
                "completion_id": "provider-error:7:2",
                "error_type": "overloaded_error",
                "completion_message": PROMPT,
            }))
        );
        assert_eq!(mailbox.pending_count(session).await?, 1);
        assert!(
            wake.seen.lock().unwrap().is_empty(),
            "the writer wakes no one"
        );
        Ok(())
    }

    /// A replay of the same generation and attempt queues no second row and returns the
    /// existing id; the next attempt queues its own row (`_notification_exists`).
    #[tokio::test]
    async fn a_replayed_resume_returns_the_existing_row() -> Result<()> {
        let fixture = Fixture::open().await?;
        let session = fixture.message().await?.to_session;
        let pool = Arc::new(fixture.pool);
        let wake = RecordingWake::new(pool.clone(), vec![], false);
        let mailbox = Mailbox::new(pool, wake);

        let first = mailbox
            .write_provider_error_resume(resume(session, 1))
            .await?;
        let replay = mailbox
            .write_provider_error_resume(resume(session, 1))
            .await?;
        assert!(first.is_some(), "the first resume queues a row");
        assert_eq!(replay, first);
        assert_eq!(mailbox.pending_count(session).await?, 1);

        let next = mailbox
            .write_provider_error_resume(resume(session, 2))
            .await?;
        assert!(next.is_some() && next != first, "{next:?} {first:?}");
        assert_eq!(mailbox.pending_count(session).await?, 2);
        Ok(())
    }

    /// A missing session writes nothing and answers `None`, as Python's wake() refuses with
    /// session_not_found before it persists.
    #[tokio::test]
    async fn a_resume_for_a_missing_session_writes_nothing() -> Result<()> {
        let fixture = Fixture::open().await?;
        let pool = Arc::new(fixture.pool);
        let wake = RecordingWake::new(pool.clone(), vec![], false);
        let mailbox = Mailbox::new(pool, wake);
        let missing = Uuid::new_v4();

        let written = mailbox
            .write_provider_error_resume(resume(missing, 1))
            .await?;
        assert_eq!(written, None);
        assert_eq!(mailbox.pending_count(missing).await?, 0);
        Ok(())
    }
}
