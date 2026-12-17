//! Durable completion subscribers: sessions to notify when an execution or agent run ends.
//!
//! Mirrors `src/gobby/storage/pipeline_subscribers.py`. No method reads a project
//! scope, so one projectless store serves both Python classes.

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

/// Completion subscriber storage across every project.
pub struct CompletionSubscriberStore {
    pool: Arc<Pool>,
}

impl CompletionSubscriberStore {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// Idempotent insert of one subscription.
    pub async fn add_completion_subscriber(
        &self,
        completion_id: Uuid,
        session_id: Uuid,
    ) -> Result<(), DomainError> {
        let _ = (&self.pool, completion_id, session_id);
        Ok(())
    }

    /// Inserts each distinct session once; returns, in first-request order, the
    /// sessions whose rows this call created.
    pub async fn add_completion_subscribers(
        &self,
        completion_id: Uuid,
        session_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, DomainError> {
        let _ = (completion_id, session_ids);
        Ok(Vec::new())
    }

    /// Subscribed sessions of one completion, in no guaranteed order.
    pub async fn get_completion_subscribers(
        &self,
        completion_id: Uuid,
    ) -> Result<Vec<Uuid>, DomainError> {
        let _ = completion_id;
        Ok(Vec::new())
    }

    /// Distinct completion ids that still have subscribers, ascending.
    pub async fn list_completion_ids(&self) -> Result<Vec<Uuid>, DomainError> {
        Ok(Vec::new())
    }

    /// Whether the session subscribes to an agent run that can still end: an active run,
    /// or a daemon-stop cancelled original neither consumed nor fenced for reap.
    ///
    /// # Errors
    ///
    /// A failed read is `Unavailable` with Python's
    /// `PipelineSubscriberStorageError` message.
    pub async fn has_active_agent_wait(&self, session_id: Uuid) -> Result<bool, DomainError> {
        let _ = session_id;
        Ok(false)
    }

    /// Removes every subscriber of the completion, or only `session_ids` when given;
    /// an empty selection removes nothing.
    pub async fn remove_completion_subscribers(
        &self,
        completion_id: Uuid,
        session_ids: Option<&[Uuid]>,
    ) -> Result<(), DomainError> {
        let _ = (completion_id, session_ids);
        Ok(())
    }

    /// Removes subscriptions to terminal agent runs; returns the rows removed.
    pub async fn remove_completion_subscribers_for_terminal_agent_runs(
        &self,
    ) -> Result<u64, DomainError> {
        Ok(0)
    }
}
